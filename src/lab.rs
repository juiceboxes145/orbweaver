//! The live lab: owns the current simulation, advances it in real time, and
//! turns browser commands into mutations, rewinds and hunts.

use crate::hunt::{Found, Progress, Repro, hunt};
use crate::pcap;
use crate::scenario::Scenario;
use crate::sim::{Hop, LogEntry, Mutation, Sim, Violation};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot};

const TICK: Duration = Duration::from_millis(33);
/// Finished link crossings sent when a page connects or time is rewound.
const HISTORY: usize = 6000;

pub enum Cmd {
    /// A page connected or fell behind: send everything.
    Refresh,
    Browser(Request),
    Capture(oneshot::Sender<Vec<u8>>),
    Repro(oneshot::Sender<Option<String>>),
    HuntDone(u64, Result<Option<Found>>),
}

#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "camelCase")]
pub enum Request {
    Load { scenario: String, seed: u64 },
    Play { on: bool },
    Step,
    Speed { value: f64 },
    PauseOnBreak { on: bool },
    Seek { us: u64 },
    Mutate { change: Mutation },
    Hunt { trials: u64, seed: u64 },
    StopHunt,
    /// Opens a reproduction: the last one found, or one supplied by the page.
    OpenRepro { repro: Option<Box<Repro>> },
}

struct Hunting {
    id: u64,
    trials: u64,
    progress: Arc<Progress>,
    started: Instant,
}

pub struct Lab {
    root: PathBuf,
    /// The scenario as loaded, before any live changes.
    base: Scenario,
    sim: Sim,
    playing: bool,
    speed: f64,
    pause_on_break: bool,
    /// Furthest point reached on this branch of history.
    end: u64,
    /// Increases when the past is changed, making the known future invalid.
    epoch: u64,
    hops_sent: usize,
    logs_sent: u64,
    hunting: Option<Hunting>,
    hunts: u64,
    found: Option<Repro>,
    out: broadcast::Sender<Arc<str>>,
    tx: Sender<Cmd>,
}

fn hop_json(h: &Hop) -> Value {
    serde_json::to_value(h).unwrap_or(Value::Null)
}

/// Runs until the program exits. Isolates can't move between threads, so the
/// lab is created and used here only.
pub fn run(root: PathBuf, rx: Receiver<Cmd>, tx: Sender<Cmd>, out: broadcast::Sender<Arc<str>>) -> Result<()> {
    let first = ["election".to_string()].into_iter().chain(Scenario::list(&root)?.into_iter().map(|s| s.0));
    let base = first.map(|n| Scenario::load(&root, &n)).find_map(Result::ok).context("no usable scenario found")?;
    let mut lab = Lab {
        sim: Sim::new(base.clone(), 1, vec![], true)?,
        base,
        root,
        playing: true,
        speed: 0.1,
        pause_on_break: true,
        end: 0,
        epoch: 0,
        hops_sent: 0,
        logs_sent: 0,
        hunting: None,
        hunts: 0,
        found: None,
        out,
        tx,
    };
    let mut last = Instant::now();
    loop {
        let mut dirty = false;
        loop {
            match rx.recv_timeout(TICK.saturating_sub(last.elapsed())) {
                Ok(cmd) => {
                    dirty = true;
                    if let Err(e) = lab.handle(cmd) {
                        lab.send(json!({ "type": "error", "text": format!("{e:#}") }));
                    }
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            if last.elapsed() >= TICK {
                break;
            }
        }
        // After a stall, resume smoothly rather than jumping ahead.
        let elapsed = last.elapsed().min(TICK * 3);
        last = Instant::now();
        if lab.playing {
            let target = lab.sim.now + (elapsed.as_micros() as f64 * lab.speed) as u64;
            let broken = lab.sim.violations.len();
            lab.sim.run_until(target, Some(Instant::now() + TICK * 2 / 3), lab.pause_on_break);
            if lab.pause_on_break && lab.sim.violations.len() > broken {
                lab.playing = false;
            }
        }
        if lab.playing || dirty || lab.hunting.is_some() {
            lab.frame();
        }
    }
}

impl Lab {
    fn send(&self, v: Value) {
        let _ = self.out.send(v.to_string().into()); // fine if nobody is watching
    }

    fn rebuild(&mut self, base: Scenario, seed: u64, log: Vec<LogEntry>) -> Result<()> {
        self.sim = Sim::new(base.clone(), seed, log, true)?;
        self.base = base;
        Ok(())
    }

    fn fresh(&mut self) -> Result<()> {
        self.epoch += 1;
        self.end = self.sim.now;
        self.refresh()
    }

    fn handle(&mut self, cmd: Cmd) -> Result<()> {
        match cmd {
            Cmd::Refresh => self.refresh()?,
            Cmd::Capture(reply) => drop(reply.send(pcap::export(&self.sim))),
            Cmd::Repro(reply) => drop(reply.send(self.repro().and_then(|r| serde_json::to_string_pretty(&r).ok()))),
            Cmd::HuntDone(id, result) => {
                if self.hunting.as_ref().is_none_or(|h| h.id != id) {
                    return Ok(()); // an abandoned hunt
                }
                let h = self.hunting.take().unwrap();
                let mut msg = json!({
                    "type": "hunted", "trials": h.progress.trials.load(SeqCst),
                    "seconds": h.started.elapsed().as_secs_f64(),
                    "simulated": h.progress.simulated_us.load(SeqCst) as f64 / 1e6,
                });
                match result {
                    Err(e) => msg["error"] = format!("{e:#}").into(),
                    Ok(None) => {}
                    Ok(Some(f)) => {
                        msg["found"] = json!({
                            "trial": f.trial, "before": f.faults_before, "violation": f.repro.violation,
                            "faults": f.repro.faults, "seed": f.repro.seed,
                        });
                        self.found = Some(f.repro);
                    }
                }
                self.send(msg);
            }
            Cmd::Browser(r) => self.request(r)?,
        }
        Ok(())
    }

    fn request(&mut self, r: Request) -> Result<()> {
        match r {
            Request::Load { scenario, seed } => {
                self.rebuild(Scenario::load(&self.root, &scenario)?, seed, vec![])?;
                self.stop_hunt();
                self.fresh()?;
            }
            Request::Play { on } => self.playing = on,
            Request::Step => {
                self.playing = false;
                if let Some(t) = self.sim.next_event_at() {
                    self.sim.step_within(t.max(self.sim.now));
                }
            }
            Request::Speed { value } if value.is_finite() => self.speed = value.clamp(0.001, 20.0),
            Request::Speed { .. } => bail!("speed must be a number"),
            Request::PauseOnBreak { on } => self.pause_on_break = on,
            Request::Seek { us } => {
                self.playing = false;
                self.end = self.end.max(self.sim.now);
                let us = us.min(self.end);
                if us < self.sim.now {
                    self.rebuild(self.base.clone(), self.sim.seed, self.sim.log.clone())?;
                }
                self.sim.run_until(us, Some(Instant::now() + Duration::from_secs(20)), false);
                self.refresh()?;
            }
            Request::Mutate { change } => {
                self.sim.mutate(change)?;
                if self.sim.now < self.end {
                    self.epoch += 1;
                }
                self.end = self.sim.now;
                self.topology();
            }
            Request::Hunt { trials, seed } => {
                self.stop_hunt();
                self.hunts += 1;
                let id = self.hunts;
                let progress = Arc::new(Progress::default());
                // Hunt with the code as it is now, live edits included.
                let mut scenario = self.base.clone();
                scenario.programs = self.sim.scenario.programs.clone();
                let trials = trials.clamp(1, 100_000);
                self.hunting = Some(Hunting { id, trials, progress: progress.clone(), started: Instant::now() });
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result = hunt(&scenario, seed, trials, &progress);
                    let _ = tx.send(Cmd::HuntDone(id, result));
                });
            }
            Request::StopHunt => self.stop_hunt(),
            Request::OpenRepro { repro } => {
                let Some(r) = repro.map(|r| *r).or_else(|| self.found.clone()) else {
                    bail!("there is no reproduction to open yet");
                };
                self.rebuild(r.scenario, r.seed, r.faults)?;
                self.playing = false;
                self.sim.run_until(r.violation.t, Some(Instant::now() + Duration::from_secs(20)), true);
                self.fresh()?;
            }
        }
        Ok(())
    }

    fn stop_hunt(&mut self) {
        if let Some(h) = self.hunting.take() {
            h.progress.cancel.store(true, SeqCst);
        }
    }

    /// The current session as a shareable reproduction, once something broke.
    fn repro(&self) -> Option<Repro> {
        let violation: Violation = self.sim.violations.first()?.clone();
        let faults: Vec<_> =
            self.sim.log[..self.sim.cursor].iter().filter(|e| e.at_us <= violation.t).cloned().collect();
        let mut sim = Sim::new(self.base.clone(), self.sim.seed, faults.clone(), false).ok()?;
        sim.run_until(violation.t, None, true);
        let hash = format!("{:016x}", sim.hash);
        Some(Repro { seed: self.sim.seed, violation, hash, faults, scenario: self.base.clone() })
    }

    // --- messages to the page ----------------------------------------------

    fn refresh(&mut self) -> Result<()> {
        let from = self.sim.hops.len().saturating_sub(HISTORY);
        self.hops_sent = self.sim.hops.len();
        self.logs_sent = self.sim.log_total();
        self.send(json!({
            "type": "reset", "epoch": self.epoch, "t": self.sim.now,
            "scenarios": Scenario::list(&self.root)?.into_iter()
                .map(|(id, title)| json!({ "id": id, "title": title })).collect::<Vec<_>>(),
            "scenario": {
                "id": self.base.name, "title": self.base.title, "about": self.base.about,
                "faults": self.base.faults, "checked": self.base.check.is_some(),
            },
            "seed": self.sim.seed,
            "hops": self.sim.hops[from..].iter().map(hop_json).collect::<Vec<_>>(),
            "logs": self.sim.logs,
        }));
        self.topology();
        Ok(())
    }

    /// Things that only change through mutations.
    fn topology(&self) {
        let interceptors: serde_json::Map<String, Value> = (self.sim.links.iter())
            .filter_map(|l| Some((l.id.clone(), l.interceptor.clone()?.into())))
            .collect();
        self.send(json!({
            "type": "topology", "epoch": self.epoch,
            "programs": self.sim.scenario.programs, "interceptors": interceptors, "log": self.sim.log,
        }));
    }

    fn frame(&mut self) {
        let sim = &self.sim;
        self.end = self.end.max(sim.now);
        let nodes: Vec<Value> = (sim.nodes.iter())
            .map(|n| {
                json!({
                    "id": n.spec.id, "ip": crate::sim::ip_text(n.ip), "x": n.spec.x, "y": n.spec.y,
                    "program": n.spec.program, "status": n.status, "state": n.state,
                    "sent": n.sent, "received": n.received,
                })
            })
            .collect();
        let links: Vec<Value> = (sim.links.iter())
            .map(|l| {
                json!({
                    "id": l.id, "a": sim.nodes[l.a].spec.id, "b": sim.nodes[l.b].spec.id, "up": l.up,
                    "props": l.props, "carried": l.carried, "dropped": l.dropped,
                    "intercepted": l.interceptor.is_some(),
                })
            })
            .collect();
        let flights: Vec<Value> =
            sim.flights.iter().take(1500).map(|(id, f)| hop_json(&sim.describe(*id, f, None))).collect();
        let hops: Vec<Value> = sim.hops[self.hops_sent..].iter().map(hop_json).collect();
        let fresh_logs = (sim.log_total() - self.logs_sent) as usize;
        let logs: Vec<Value> = (sim.logs.iter().skip(sim.logs.len().saturating_sub(fresh_logs)))
            .map(|l| json!(l))
            .collect();
        let hunt = self.hunting.as_ref().map(|h| {
            json!({
                "trials": h.progress.trials.load(SeqCst), "of": h.trials,
                "simulated": h.progress.simulated_us.load(SeqCst) as f64 / 1e6,
                "shrinking": h.progress.shrinking.load(SeqCst),
            })
        });
        self.send(json!({
            "type": "frame", "epoch": self.epoch, "t": sim.now, "end": self.end,
            "playing": self.playing, "speed": self.speed, "pauseOnBreak": self.pause_on_break,
            "steps": sim.steps, "hash": format!("{:016x}", sim.hash),
            "nodes": nodes, "links": links,
            "blocked": sim.blocked.iter().map(|(a, b)| [&sim.nodes[*a].spec.id, &sim.nodes[*b].spec.id]).collect::<Vec<_>>(), "flights": flights, "hops": hops, "logs": logs,
            "violations": sim.violations, "hunt": hunt,
        }));
        self.hops_sent = self.sim.hops.len();
        self.logs_sent = self.sim.log_total();
    }
}
