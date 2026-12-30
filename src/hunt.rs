//! The bug hunt: run many simulations with random faults until a promise
//! breaks, then shrink the fault list to the few that matter.

use crate::rng::Rng;
use crate::scenario::{FaultKind, Scenario};
use crate::sim::{LogEntry, Mutation, Sim, Violation};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Everything needed to reproduce a failure, including the code that failed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Repro {
    pub seed: u64,
    pub violation: Violation,
    /// History fingerprint at the moment of failure.
    pub hash: String,
    pub faults: Vec<LogEntry>,
    pub scenario: Scenario,
}

/// Live counters, shared with whoever is watching.
#[derive(Default)]
pub struct Progress {
    pub trials: AtomicU64,
    pub events: AtomicU64,
    pub simulated_us: AtomicU64,
    /// Shrinking: faults in the best reproduction so far. 0 while searching.
    pub shrinking: AtomicU64,
    pub cancel: AtomicBool,
}

pub struct Found {
    pub trial: u64,
    pub faults_before: usize,
    pub repro: Repro,
}

/// A fault and its recovery. They are kept or removed together.
type Fault = Vec<LogEntry>;

fn random_faults(s: &Scenario, allowed: &[FaultKind], max: u64, rng: &mut Rng) -> Vec<Fault> {
    let horizon = s.horizon_ms * 1000;
    if allowed.is_empty() || s.links.is_empty() {
        return vec![];
    }
    // Swarm testing: each trial uses only some kinds of fault, but leans on
    // them. An even mix of everything hides bugs that need a lot of one thing.
    let mut kinds: Vec<FaultKind> = allowed.iter().copied().filter(|_| rng.f64() < 0.5).collect();
    if kinds.is_empty() {
        kinds.push(*rng.pick(allowed));
    }
    let count = (max as f64).powf(rng.f64()).ceil() as u64; // mostly few
    // Trouble rarely comes alone. Some trials spread faults over the whole run,
    // some bunch them together, and some bunch them around startup.
    let latest = (horizon * 9 / 10).max(1);
    let (from, to) = match rng.range(0, 3) {
        0 => (0, latest),
        1 => {
            let at = rng.range(0, latest);
            (at, at + 1_000_000)
        }
        _ => (0, 1_000_000),
    };
    (0..count)
        .map(|_| {
            let start = rng.range(from, to);
            // Spread over 1 ms to 3 s, favouring the short ones that catch
            // programs in the middle of something.
            let length = (1000.0 * 3000f64.powf(rng.f64())) as u64;
            let link_spec = rng.pick(&s.links);
            let [a, b] = &link_spec.between;
            let link = if a < b { format!("{a}~{b}") } else { format!("{b}~{a}") };
            let props = s.props(link_spec).unwrap_or_default();
            let set = |key: &str, v: f64| Mutation::SetLink {
                link: link.clone(),
                props: json!({ key: v }).as_object().unwrap().clone(),
            };
            let (begin, end) = match rng.pick(&kinds) {
                FaultKind::Crash => {
                    let node = rng.pick(&s.nodes).id.clone();
                    (Mutation::Kill { node: node.clone() }, Mutation::Restart { node })
                }
                FaultKind::Cut => (Mutation::Cut { link: link.clone() }, Mutation::Heal { link: link.clone() }),
                FaultKind::Partition => {
                    let mut side: Vec<String> =
                        s.nodes.iter().filter(|_| rng.f64() < 0.5).map(|n| n.id.clone()).collect();
                    if side.is_empty() {
                        side.push(s.nodes[0].id.clone());
                    }
                    (Mutation::Partition { side }, Mutation::HealAll)
                }
                FaultKind::Loss => (set("loss", 0.2 + 0.5 * rng.f64()), set("loss", props.loss)),
                FaultKind::Latency => (
                    set("latency_ms", props.latency_ms * (2.0 + 8.0 * rng.f64())),
                    set("latency_ms", props.latency_ms),
                ),
            };
            let entry = |at_us, mutation| LogEntry { at_us, step: None, mutation };
            vec![entry(start, begin), entry(start + length, end)]
        })
        .collect()
}

fn schedule(faults: &[Fault]) -> Vec<LogEntry> {
    let mut log: Vec<LogEntry> = faults.iter().flatten().cloned().collect();
    log.sort_by_key(|e| e.at_us);
    log
}

fn trial(s: &Scenario, seed: u64, faults: &[Fault], p: &Progress) -> Result<Option<(Violation, u64)>> {
    let mut sim = Sim::new(s.clone(), seed, schedule(faults), false)?;
    if sim.violations.is_empty() {
        // The deadline only matters for programs that never let time advance.
        sim.run_until(s.horizon_ms * 1000, Some(Instant::now() + Duration::from_secs(20)), true);
    }
    p.trials.fetch_add(1, SeqCst);
    p.events.fetch_add(sim.steps, SeqCst);
    p.simulated_us.fetch_add(sim.now, SeqCst);
    Ok(sim.violations.first().cloned().map(|v| (v, sim.hash)))
}

/// Two violations are the same bug if they differ only in numbers.
fn kind(v: &Violation) -> String {
    v.text.chars().filter(|c| !c.is_ascii_digit()).collect()
}

struct Hit {
    trial: u64,
    seed: u64,
    faults: Vec<Fault>,
    violation: Violation,
    hash: u64,
}

struct Search<'a> {
    scenario: &'a Scenario,
    label: &'a str,
    base_seed: u64,
    trials: u64,
    allowed: &'a [FaultKind],
    max_faults: u64,
    /// Only accept this kind of violation.
    target: Option<&'a str>,
}

/// Runs trials in parallel and returns the lowest-numbered failure. Workers
/// finish everything below the best hit before they stop, so the answer never
/// depends on thread timing.
fn search(q: Search, p: &Progress) -> Result<Option<Hit>> {
    let next = AtomicU64::new(0);
    let best = AtomicU64::new(u64::MAX);
    let hit: Mutex<Option<Hit>> = Mutex::new(None);
    let error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    // Half the machine: each trial has one busy thread at a time.
    let workers = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, SeqCst);
                    if i >= q.trials || i > best.load(SeqCst) || p.cancel.load(SeqCst) {
                        return;
                    }
                    // 52 bits, so the seed survives a trip through JSON.
                    let seed = Rng::stream(q.base_seed, &format!("{} {i}", q.label)).next() >> 12;
                    let faults = random_faults(q.scenario, q.allowed, q.max_faults, &mut Rng::stream(seed, "faults"));
                    match trial(q.scenario, seed, &faults, p) {
                        Ok(Some((violation, hash))) if q.target.is_none_or(|t| kind(&violation) == t) => {
                            let mut hit = hit.lock().unwrap();
                            if i < best.load(SeqCst) {
                                best.store(i, SeqCst);
                                *hit = Some(Hit { trial: i, seed, faults, violation, hash });
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            error.lock().unwrap().get_or_insert(e);
                            best.store(0, SeqCst);
                            return;
                        }
                    }
                }
            });
        }
    });
    match error.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(hit.into_inner().unwrap()),
    }
}

/// More faults than this and a person can't follow the story.
const READABLE: u64 = 3;

pub fn hunt(s: &Scenario, base_seed: u64, trials: u64, p: &Progress) -> Result<Option<Found>> {
    let wide = Search {
        scenario: s, label: "trial", base_seed, trials, allowed: &s.faults, max_faults: 40, target: None,
    };
    let Some(mut hit) = search(wide, p)? else { return Ok(None) };
    let (trial_no, faults_before) = (hit.trial, hit.faults.len());
    if faults_before as u64 > READABLE {
        // Removing one fault reshuffles everything after it, so big failures
        // shrink badly. Look for the same bug with few faults to begin with.
        p.shrinking.store(faults_before as u64, SeqCst);
        let used: Vec<FaultKind> = (s.faults.iter().copied())
            .filter(|k| hit.faults.iter().any(|f| kind_of(&f[0].mutation) == Some(*k)))
            .collect();
        let target = kind(&hit.violation);
        // Failures tend to recur at about the same point, so stop soon after.
        let mut short = s.clone();
        short.horizon_ms = s.horizon_ms.min(hit.violation.t / 1000 * 5 / 4 + 100);
        let narrow = Search {
            scenario: &short, label: "simplify", base_seed: hit.seed, trials: 4000, allowed: &used,
            max_faults: READABLE, target: Some(&target),
        };
        if let Some(simpler) = search(narrow, p)? {
            hit = simpler;
        }
    }
    let (faults, violation, h) = shrink(s, hit.seed, hit.faults, (hit.violation, hit.hash), p)?;
    // Recovery that happens after the failure tells the reader nothing.
    let mut log = schedule(&faults);
    log.retain(|e| e.at_us <= violation.t);
    Ok(Some(Found {
        trial: trial_no,
        faults_before,
        repro: Repro { seed: hit.seed, violation, hash: format!("{h:016x}"), faults: log, scenario: s.clone() },
    }))
}

fn kind_of(m: &Mutation) -> Option<FaultKind> {
    match m {
        Mutation::Kill { .. } => Some(FaultKind::Crash),
        Mutation::Cut { .. } => Some(FaultKind::Cut),
        Mutation::Partition { .. } => Some(FaultKind::Partition),
        Mutation::SetLink { props, .. } if props.contains_key("loss") => Some(FaultKind::Loss),
        Mutation::SetLink { .. } => Some(FaultKind::Latency),
        _ => None,
    }
}

fn shrink(
    s: &Scenario,
    seed: u64,
    mut faults: Vec<Fault>,
    mut result: (Violation, u64),
    p: &Progress,
) -> Result<(Vec<Fault>, Violation, u64)> {
    let target = kind(&result.0);
    // Remove chunks, halving the chunk size, until no single fault can go.
    let mut chunk = faults.len();
    while chunk > 0 && !p.cancel.load(SeqCst) {
        p.shrinking.store(faults.len().max(1) as u64, SeqCst);
        let mut removed = false;
        let mut i = 0;
        while i < faults.len() {
            let mut fewer = faults.clone();
            fewer.drain(i..(i + chunk).min(faults.len()));
            match trial(s, seed, &fewer, p)? {
                Some(r) if kind(&r.0) == target => {
                    (faults, result, removed) = (fewer, r, true);
                }
                _ => i += chunk,
            }
        }
        if chunk > 1 || !removed {
            chunk /= 2;
        }
    }
    Ok((faults, result.0, result.1))
}

impl Repro {
    pub fn sim(&self, recording: bool) -> Result<Sim> {
        Sim::new(self.scenario.clone(), self.seed, self.faults.clone(), recording)
    }
}
