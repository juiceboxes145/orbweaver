//! The deterministic network simulator.
//!
//! A simulation is a pure function of (scenario, seed, mutation log). Events are
//! ordered by (time, sequence number), JavaScript runs one turn at a time, and
//! every random draw comes from a seeded stream. That is what lets the rest of
//! Orbweaver rewind by re-running, and reproduce a failure exactly.

use crate::rng::{Rng, hash};
use crate::scenario::{LinkProps, NodeSpec, Scenario, merge_props, valid_name};
use crate::vm::{Effect, Program, Vm, helper_boot};
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};
use std::cmp::Reverse;
use std::time::Instant;

pub const IP_UDP_HEADER: usize = 28;
const ICMP: u8 = 1;
const UDP: u8 = 17;

/// Anything a person (or a hunt) can do to a running network.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Mutation {
    Kill { node: String },
    Restart { node: String },
    AddNode { id: String, x: f64, y: f64, program: String, links: Vec<String> },
    /// Replaces a program and restarts every node running it.
    SetProgram { program: String, source: String },
    AddLink { a: String, b: String },
    Cut { link: String },
    Heal { link: String },
    /// Cuts every link between `side` and the rest.
    Partition { side: Vec<String> },
    HealAll,
    SetLink { link: String, props: serde_json::Map<String, Value> },
    /// Installs a JavaScript interceptor on a link, or removes it.
    Intercept { link: String, source: Option<String> },
    DropPacket { flight: u64 },
    EditPacket { flight: u64, text: String },
    /// Stops packets addressed from one node to another, however they are routed.
    Block { from: String, to: String, both: bool },
    Unblock { from: String, to: String },
    /// Sends one packet in another node's name.
    Inject { from: String, to: String, port: u16, text: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogEntry {
    pub at_us: u64,
    /// Events processed before this mutation. Unknown until it first runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u64>,
    #[serde(flatten)]
    pub mutation: Mutation,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Up,
    Down,
    Crashed,
}

pub struct Node {
    pub spec: NodeSpec,
    pub ip: [u8; 4],
    pub status: Status,
    pub state: Value,
    pub sent: u64,
    pub received: u64,
    generation: u32,
    storage: BTreeMap<String, String>,
    vm: Option<Vm>,
}

pub struct Link {
    pub id: String,
    pub a: usize,
    pub b: usize,
    pub up: bool,
    pub props: LinkProps,
    pub carried: u64,
    pub dropped: u64,
    pub interceptor: Option<String>,
    vm: Option<Vm>,
    /// When each direction finishes sending what is already queued.
    busy_until: [u64; 2],
    rng: Rng,
}

#[derive(Clone, Debug)]
pub struct Packet {
    pub id: u64,
    pub src: usize,
    pub dst: usize,
    pub proto: u8,
    pub src_port: u16,
    pub port: u16,
    pub ttl: u8,
    pub data: Vec<u8>,
    /// The packet whose arrival made the sender send this one.
    pub cause: Option<u64>,
}

pub struct Flight {
    pub packet: Packet,
    pub link: usize,
    pub from: usize,
    pub to: usize,
    pub t0: u64,
    pub t1: u64,
}

/// One finished link crossing, for the timeline.
#[derive(Clone, Serialize, Debug)]
pub struct Hop {
    pub id: u64,
    pub packet: u64,
    pub cause: Option<u64>,
    pub from: String,
    pub to: String,
    pub t0: u64,
    pub t1: u64,
    pub label: String,
    pub text: String,
    pub icmp: bool,
    /// Addresses of the original sender and the final destination.
    pub src: String,
    pub dst: String,
    pub port: u16,
    /// Payload length in bytes, and how many of its bits are set.
    pub size: usize,
    pub ones: u32,
    /// The text is a hex dump because the payload isn't printable.
    pub binary: bool,
    /// None when it arrived, otherwise why it did not.
    pub lost: Option<String>,
}

#[derive(Clone, Serialize, Debug)]
pub struct LogLine {
    pub t: u64,
    pub node: String,
    pub level: String,
    pub text: String,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Violation {
    pub t: u64,
    pub node: Option<String>,
    pub text: String,
}

enum Ev {
    Arrive(u64),
    Timer { node: usize, generation: u32, id: u64 },
    /// A packet held back by an interceptor now enters its link.
    Transmit { link: usize, from: usize, packet: Packet },
    Loopback(Packet),
    /// Tells a node that it addressed a host that doesn't exist.
    NoHost { node: usize, generation: u32, event: Value },
}

pub struct Sim {
    pub scenario: Scenario,
    pub seed: u64,
    pub now: u64,
    pub steps: u64,
    /// Rolling hash of everything that has happened. Equal hash, equal history.
    pub hash: u64,
    pub nodes: Vec<Node>,
    pub links: Vec<Link>,
    pub flights: BTreeMap<u64, Flight>,
    /// (sender, destination) pairs that may not talk.
    pub blocked: BTreeSet<(usize, usize)>,
    pub hops: Vec<Hop>,
    pub logs: VecDeque<LogLine>,
    pub violations: Vec<Violation>,
    pub log: Vec<LogEntry>,
    pub cursor: usize,
    /// Every packet as it left its sender, for the Wireshark export.
    pub sent: Vec<(u64, Packet)>,
    pub recording: bool,
    queue: BinaryHeap<Reverse<(u64, u64)>>,
    events: BTreeMap<u64, Ev>,
    seq: u64,
    next_packet: u64,
    next_flight: u64,
    routes: Vec<Vec<Option<usize>>>,
    checker: Option<Vm>,
    check_due: bool,
    log_total: u64,
}

impl Sim {
    pub fn new(scenario: Scenario, seed: u64, log: Vec<LogEntry>, recording: bool) -> Result<Sim> {
        scenario.validate()?;
        let mut sim = Sim {
            seed,
            now: 0,
            steps: 0,
            hash: seed,
            nodes: vec![],
            links: vec![],
            flights: BTreeMap::new(),
            blocked: BTreeSet::new(),
            hops: vec![],
            logs: VecDeque::new(),
            violations: vec![],
            log,
            cursor: 0,
            sent: vec![],
            recording,
            queue: BinaryHeap::new(),
            events: BTreeMap::new(),
            seq: 0,
            next_packet: 1,
            next_flight: 1,
            routes: vec![],
            checker: None,
            check_due: false,
            log_total: 0,
            scenario: scenario.clone(),
        };
        if let Some(source) = &scenario.check {
            let mut vm = Vm::spawn();
            let effects = vm.boot(helper_boot(seed), Program::Function { source, name: "check" });
            if let Some(e) = crash_text(&effects) {
                bail!("check.js: {e}");
            }
            sim.checker = Some(vm);
        }
        for spec in &scenario.nodes {
            sim.push_node(spec.clone())?;
        }
        for l in &scenario.links {
            let props = scenario.props(l)?;
            sim.push_link(&l.between[0], &l.between[1], props)?;
        }
        // All count as up before any boots, so first packets can be forwarded.
        sim.nodes.iter_mut().for_each(|n| n.status = Status::Up);
        sim.reroute();
        for i in 0..sim.nodes.len() {
            sim.boot(i);
        }
        sim.run_check();
        Ok(sim)
    }

    pub fn log_total(&self) -> u64 {
        self.log_total
    }

    // --- driving -----------------------------------------------------------

    /// Runs every event up to and including `until`. Stops early at `deadline`
    /// or, if asked, right after the first new violation.
    pub fn run_until(&mut self, until: u64, deadline: Option<Instant>, stop_on_violation: bool) {
        let before = self.violations.len();
        while self.step_within(until) {
            if stop_on_violation && self.violations.len() > before {
                return;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return;
            }
        }
        self.now = self.now.max(until);
    }

    /// Processes one event or scheduled mutation at or before `until`.
    pub fn step_within(&mut self, until: u64) -> bool {
        let next_event = self.queue.peek().map(|Reverse((t, _))| *t);
        if let Some(entry) = self.log.get(self.cursor) {
            let due = match entry.step {
                Some(step) => step <= self.steps,
                None => next_event.is_none_or(|t| t > entry.at_us),
            };
            if due {
                if entry.at_us > until {
                    return false;
                }
                let entry = entry.clone();
                self.now = self.now.max(entry.at_us);
                self.log[self.cursor].step = Some(self.steps);
                self.log[self.cursor].at_us = self.now;
                self.cursor += 1;
                // A shrunk log may refer to things that no longer happen.
                let _ = self.apply(&entry.mutation);
                return true;
            }
        }
        let Some(t) = next_event.filter(|t| *t <= until) else { return false };
        let Reverse((_, seq)) = self.queue.pop().unwrap();
        self.now = t;
        self.steps += 1;
        let ev = self.events.remove(&seq).expect("queued event exists");
        self.dispatch(ev);
        self.run_check();
        true
    }

    pub fn next_event_at(&self) -> Option<u64> {
        let queued = self.queue.peek().map(|Reverse((t, _))| *t);
        let logged = self.log.get(self.cursor).map(|e| e.at_us);
        [queued, logged].into_iter().flatten().min()
    }

    /// Applies a mutation now. Any recorded future is discarded: this is a fork.
    pub fn mutate(&mut self, m: Mutation) -> Result<()> {
        self.apply(&m)?;
        self.log.truncate(self.cursor);
        self.log.push(LogEntry { at_us: self.now, step: Some(self.steps), mutation: m });
        self.cursor += 1;
        Ok(())
    }

    fn at(&mut self, t: u64, ev: Ev) {
        self.seq += 1;
        self.queue.push(Reverse((t, self.seq)));
        self.events.insert(self.seq, ev);
    }

    fn note(&mut self, tag: &str, nums: &[u64], bytes: &[u8]) {
        let mut h = hash(self.hash, tag.as_bytes());
        h = hash(h, &self.now.to_le_bytes());
        for n in nums {
            h = hash(h, &n.to_le_bytes());
        }
        self.hash = hash(h, bytes);
    }

    // --- topology ----------------------------------------------------------

    pub fn node(&self, id: &str) -> Result<usize> {
        self.nodes.iter().position(|n| n.spec.id == id).ok_or_else(|| anyhow!("there is no node called \"{id}\""))
    }

    fn link(&self, id: &str) -> Result<usize> {
        self.links.iter().position(|l| l.id == id).ok_or_else(|| anyhow!("there is no link \"{id}\""))
    }

    fn push_node(&mut self, spec: NodeSpec) -> Result<usize> {
        if !valid_name(&spec.id) {
            bail!("node names may only use letters, digits, - and _");
        }
        if self.node(&spec.id).is_ok() {
            bail!("a node called \"{}\" already exists", spec.id);
        }
        if !self.scenario.programs.contains_key(&spec.program) {
            bail!("there is no program called \"{}\"", spec.program);
        }
        let n = self.nodes.len() + 1;
        if n > 200 {
            bail!("a simulation can have at most 200 nodes");
        }
        self.nodes.push(Node {
            spec,
            ip: [10, 0, 0, n as u8],
            status: Status::Down,
            state: Value::Null,
            sent: 0,
            received: 0,
            generation: 0,
            storage: BTreeMap::new(),
            vm: None,
        });
        Ok(n - 1)
    }

    fn push_link(&mut self, a: &str, b: &str, props: LinkProps) -> Result<()> {
        let (a, b) = if a < b { (a, b) } else { (b, a) };
        let id = format!("{a}~{b}");
        let (ai, bi) = (self.node(a)?, self.node(b)?);
        if ai == bi {
            bail!("a node can't be linked to itself");
        }
        if self.link(&id).is_ok() {
            bail!("{a} and {b} are already linked");
        }
        self.links.push(Link {
            rng: Rng::stream(self.seed, &id),
            id,
            a: ai,
            b: bi,
            up: true,
            props,
            carried: 0,
            dropped: 0,
            interceptor: None,
            vm: None,
            busy_until: [0, 0],
        });
        Ok(())
    }

    /// Shortest paths by latency. Dead nodes don't forward, but remain valid
    /// destinations so that traffic to them is lost at their door.
    fn reroute(&mut self) {
        let n = self.nodes.len();
        let mut routes = vec![vec![None; n]; n];
        for dst in 0..n {
            let mut dist = vec![u64::MAX; n];
            let mut heap = BinaryHeap::from([Reverse((0u64, dst))]);
            dist[dst] = 0;
            while let Some(Reverse((d, v))) = heap.pop() {
                if d > dist[v] || (v != dst && self.nodes[v].status != Status::Up) {
                    continue;
                }
                for (li, l) in self.links.iter().enumerate().filter(|(_, l)| l.up && (l.a == v || l.b == v)) {
                    let u = if l.a == v { l.b } else { l.a };
                    let cost = d + (l.props.latency_ms * 1000.0) as u64 + 1;
                    if cost < dist[u] {
                        dist[u] = cost;
                        routes[u][dst] = Some(li);
                        heap.push(Reverse((cost, u)));
                    }
                }
            }
        }
        self.routes = routes;
    }

    // --- nodes -------------------------------------------------------------

    fn boot(&mut self, i: usize) {
        let peers: Vec<Value> = (self.nodes.iter().enumerate())
            .filter(|(j, _)| *j != i)
            .map(|(_, n)| json!({ "id": n.spec.id, "ip": ip_text(n.ip) }))
            .collect();
        let neighbors: Vec<&str> = (self.links.iter())
            .filter(|l| l.a == i || l.b == i)
            .map(|l| self.nodes[if l.a == i { l.b } else { l.a }].spec.id.as_str())
            .collect();
        let node = &self.nodes[i];
        let generation = node.generation + 1;
        let seed = Rng::stream(self.seed, &format!("{}#{generation}", node.spec.id)).next();
        let event = json!({
            "k": "boot", "now": self.now, "seed": [seed as u32, (seed >> 32) as u32],
            "id": node.spec.id, "ip": ip_text(node.ip), "config": node.spec.config,
            "peers": peers, "neighbors": neighbors, "storage": node.storage,
        });
        let source = self.scenario.programs[&node.spec.program].clone();
        let mut vm = Vm::spawn();
        let effects = vm.boot(event, Program::Node(&source));
        let node = &mut self.nodes[i];
        node.generation = generation;
        node.status = Status::Up;
        node.state = Value::Null;
        node.vm = Some(vm);
        self.check_due = true;
        self.note("boot", &[i as u64], source.as_bytes());
        self.effects(i, effects, None);
    }

    fn stop(&mut self, i: usize, status: Status) {
        let node = &mut self.nodes[i];
        node.vm = None;
        node.status = status;
        node.state = Value::Null;
        self.check_due = true;
        self.note("stop", &[i as u64], &[]);
        self.reroute();
    }

    fn turn(&mut self, i: usize, mut event: Value, body: Vec<u8>, cause: Option<u64>) {
        event["now"] = self.now.into();
        if let Some(vm) = &mut self.nodes[i].vm {
            let effects = vm.turn(event, body);
            self.effects(i, effects, cause);
        }
    }

    fn effects(&mut self, i: usize, effects: Vec<Effect>, cause: Option<u64>) {
        for e in effects {
            match e {
                Effect::Send { to, src_port, port, ttl, data } => self.send(i, &to, src_port, port, ttl, data, cause),
                Effect::Timer { id, delay_us } => {
                    let generation = self.nodes[i].generation;
                    // Capped at about 31 years, so times can never overflow.
                    self.at(self.now + delay_us.min(1_000_000_000_000_000), Ev::Timer { node: i, generation, id });
                }
                Effect::Out { kind, text } => {
                    self.note(&kind, &[i as u64], text.as_bytes());
                    match kind.as_str() {
                        "log" => {
                            let (level, text) = text.split_once(' ').unwrap_or(("info", &text));
                            self.say(i, level, text);
                        }
                        "publish" => {
                            let state = serde_json::from_str(&text).unwrap_or(Value::Null);
                            if self.nodes[i].state != state {
                                self.nodes[i].state = state;
                                self.check_due = true;
                            }
                        }
                        "store" => {
                            if let Ok((k, v)) = serde_json::from_str::<(String, String)>(&text) {
                                self.nodes[i].storage.insert(k, v);
                            }
                        }
                        "assert" => self.violate(Some(i), text),
                        "crash" => {
                            self.say(i, "error", &text);
                            let first = text.lines().next().unwrap_or("crashed").to_string();
                            self.violate(Some(i), format!("Program crashed: {first}"));
                            self.stop(i, Status::Crashed);
                            return;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn say(&mut self, i: usize, level: &str, text: &str) {
        if !self.recording {
            return;
        }
        self.log_total += 1;
        self.logs.push_back(LogLine {
            t: self.now,
            node: self.nodes[i].spec.id.clone(),
            level: level.into(),
            text: text.chars().take(2000).collect(),
        });
        if self.logs.len() > 2000 {
            self.logs.pop_front();
        }
    }

    fn violate(&mut self, node: Option<usize>, text: String) {
        self.note("violation", &[], text.as_bytes());
        let node = node.map(|i| self.nodes[i].spec.id.clone());
        // Report each distinct broken promise once, not on every event after it.
        if self.violations.iter().any(|v| v.text == text && v.node == node) {
            return;
        }
        self.violations.push(Violation { t: self.now, node, text });
    }

    fn run_check(&mut self) {
        if !std::mem::take(&mut self.check_due) {
            return;
        }
        let Some(vm) = &mut self.checker else { return };
        let nodes: serde_json::Map<String, Value> = (self.nodes.iter())
            .filter(|n| n.status == Status::Up && !n.state.is_null())
            .map(|n| (n.spec.id.clone(), n.state.clone()))
            .collect();
        for e in vm.turn(json!({ "k": "check", "now": self.now, "nodes": nodes }), vec![]) {
            if let Effect::Out { kind, text } = e {
                match kind.as_str() {
                    "violation" => self.violate(None, text),
                    "crash" => {
                        self.violate(None, format!("check.js crashed: {}", text.lines().next().unwrap_or("")));
                        self.checker = None;
                        return;
                    }
                    _ => {}
                }
            }
        }
    }

    // --- the wire ----------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn send(&mut self, src: usize, to: &str, src_port: u16, port: u16, ttl: u8, data: Vec<u8>, cause: Option<u64>) {
        let Some(dst) = self.nodes.iter().position(|n| n.spec.id == to || ip_text(n.ip) == to) else {
            let event = json!({ "k": "icmp", "type": "unreachable", "to": to, "reason": "no such host" });
            self.say(src, "warn", &format!("send: no host \"{to}\""));
            self.note("nohost", &[src as u64], to.as_bytes());
            // Reported on a later turn, like a real error would be.
            let generation = self.nodes[src].generation;
            return self.at(self.now + 1, Ev::NoHost { node: src, generation, event });
        };
        let packet = Packet { id: self.next_packet, src, dst, proto: UDP, src_port, port, ttl, data, cause };
        self.next_packet += 1;
        self.originate(packet);
    }

    fn originate(&mut self, packet: Packet) {
        self.nodes[packet.src].sent += 1;
        self.note("send", &[packet.id, packet.src as u64, packet.dst as u64], &packet.data);
        if self.recording {
            self.sent.push((self.now, packet.clone()));
            if self.sent.len() > 200_000 {
                self.sent.drain(..50_000);
            }
        }
        if packet.src == packet.dst {
            self.at(self.now + 1, Ev::Loopback(packet));
        } else {
            self.forward(packet.src, packet);
        }
    }

    fn icmp(&mut self, from: usize, about: &Packet, kind: &str, extra: Value) {
        if about.proto == ICMP {
            return; // never answer an error with an error
        }
        let mut body = json!({
            "type": kind, "to": self.nodes[about.dst].spec.id, "port": about.port,
            "packet": about.id, "router": self.nodes[from].spec.id,
        });
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            body.extend(extra.clone());
        }
        let packet = Packet {
            id: self.next_packet,
            src: from,
            dst: about.src,
            proto: ICMP,
            src_port: 0,
            port: 0,
            ttl: 64,
            data: body.to_string().into_bytes(),
            cause: Some(about.id),
        };
        self.next_packet += 1;
        self.originate(packet);
    }

    fn forward(&mut self, at: usize, packet: Packet) {
        let Some(link) = self.routes[at][packet.dst] else {
            return self.icmp(at, &packet, "unreachable", json!({ "reason": "no route" }));
        };
        if self.blocked.contains(&(packet.src, packet.dst)) {
            return self.lose(link, at, packet, "route blocked");
        }
        let mtu = self.links[link].props.mtu;
        if packet.data.len() + IP_UDP_HEADER > mtu as usize {
            return self.icmp(at, &packet, "too-big", json!({ "mtu": mtu }));
        }
        self.intercept(link, at, packet);
    }

    fn intercept(&mut self, link: usize, from: usize, mut packet: Packet) {
        if self.links[link].vm.is_none() || packet.proto == ICMP {
            return self.transmit(link, from, packet);
        }
        let event = json!({
            "k": "intercept", "now": self.now, "id": packet.id, "port": packet.port, "srcPort": packet.src_port,
            "from": self.nodes[packet.src].spec.id, "to": self.nodes[packet.dst].spec.id,
            "src": ip_text(self.nodes[packet.src].ip), "ttl": packet.ttl,
        });
        let effects = self.links[link].vm.as_mut().unwrap().turn(event, packet.data.clone());
        let (mut drop, mut delay_us) = (false, 0);
        for e in effects {
            match e {
                Effect::Send { data, .. } => packet.data = data,
                Effect::Out { kind, text } if kind == "verdict" => {
                    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    drop = v["drop"] == true;
                    delay_us = (v["delay"].as_f64().unwrap_or(0.0).clamp(0.0, 1e9) * 1000.0) as u64;
                }
                Effect::Out { kind, text } if kind == "crash" => {
                    self.say(from, "error", &format!("Interceptor on {} removed: {text}", self.links[link].id));
                    self.links[link].vm = None;
                    self.links[link].interceptor = None;
                }
                Effect::Out { kind, text } if kind == "log" => {
                    let text = text.split_once(' ').map_or("", |(_, t)| t).to_string();
                    self.say(from, "info", &format!("[{}] {text}", self.links[link].id));
                }
                _ => {}
            }
        }
        self.note("intercept", &[packet.id, drop as u64, delay_us], &packet.data);
        if drop {
            self.lose(link, from, packet, "dropped by interceptor");
        } else if delay_us > 0 {
            self.at(self.now + delay_us, Ev::Transmit { link, from, packet });
        } else {
            self.transmit(link, from, packet);
        }
    }

    fn transmit(&mut self, link: usize, from: usize, packet: Packet) {
        let now = self.now;
        let l = &mut self.links[link];
        if !l.up {
            return self.lose(link, from, packet, "link is cut");
        }
        let p = l.props;
        let size = packet.data.len() + IP_UDP_HEADER;
        let dir = (from == l.b) as usize;
        let mut depart = now;
        if p.bandwidth_kbps > 0.0 {
            let us_per_byte = 8000.0 / p.bandwidth_kbps;
            let start = l.busy_until[dir].max(now);
            if (start - now) as f64 / us_per_byte > p.queue_bytes as f64 {
                return self.lose(link, from, packet, "queue full");
            }
            depart = start + (size as f64 * us_per_byte).ceil() as u64;
            l.busy_until[dir] = depart;
        }
        // Always draw the same count, so one packet's fate can't shift another's.
        let (jitter, loss, dup, dup_jitter) = (l.rng.f64(), l.rng.f64(), l.rng.f64(), l.rng.f64());
        let travel = |j: f64| ((p.latency_ms + p.jitter_ms * j) * 1000.0).max(1.0) as u64;
        if loss < p.loss {
            return self.lose(link, from, packet, "lost on the wire");
        }
        if dup < p.duplicate {
            self.launch(link, from, packet.clone(), depart + travel(dup_jitter));
        }
        self.launch(link, from, packet, depart + travel(jitter));
    }

    fn launch(&mut self, link: usize, from: usize, packet: Packet, t1: u64) {
        let l = &self.links[link];
        let to = if l.a == from { l.b } else { l.a };
        let id = self.next_flight;
        self.next_flight += 1;
        self.flights.insert(id, Flight { packet, link, from, to, t0: self.now, t1 });
        self.at(t1, Ev::Arrive(id));
    }

    /// Records a packet that never made it across a link.
    fn lose(&mut self, link: usize, from: usize, packet: Packet, why: &str) {
        let l = &self.links[link];
        let to = if l.a == from { l.b } else { l.a };
        let t1 = self.now + (l.props.latency_ms * 500.0) as u64;
        let id = self.next_flight;
        self.next_flight += 1;
        let flight = Flight { packet, link, from, to, t0: self.now, t1 };
        self.finish(id, flight, Some(why));
    }

    fn finish(&mut self, id: u64, f: Flight, lost: Option<&str>) {
        self.note(lost.unwrap_or("arrive"), &[id, f.packet.id], &[]);
        let l = &mut self.links[f.link];
        if lost.is_some() { l.dropped += 1 } else { l.carried += 1 }
        if self.recording {
            self.hops.push(self.describe(id, &f, lost));
        }
    }

    pub fn describe(&self, id: u64, f: &Flight, lost: Option<&str>) -> Hop {
        let text = payload_text(&f.packet.data);
        Hop {
            id,
            packet: f.packet.id,
            cause: f.packet.cause,
            from: self.nodes[f.from].spec.id.clone(),
            to: self.nodes[f.to].spec.id.clone(),
            t0: f.t0,
            t1: f.t1,
            label: label(&text),
            text,
            icmp: f.packet.proto == ICMP,
            src: ip_text(self.nodes[f.packet.src].ip),
            dst: ip_text(self.nodes[f.packet.dst].ip),
            port: f.packet.port,
            size: f.packet.data.len(),
            ones: f.packet.data.iter().map(|b| b.count_ones()).sum(),
            binary: !printable(&f.packet.data),
            lost: lost.map(Into::into),
        }
    }

    fn dispatch(&mut self, ev: Ev) {
        match ev {
            Ev::Timer { node, generation, id } => {
                if self.nodes[node].generation == generation && self.nodes[node].status == Status::Up {
                    self.turn(node, json!({ "k": "timer", "id": id }), vec![], None);
                }
            }
            Ev::NoHost { node, generation, event } => {
                if self.nodes[node].generation == generation && self.nodes[node].status == Status::Up {
                    self.turn(node, event, vec![], None);
                }
            }
            Ev::Transmit { link, from, packet } => self.transmit(link, from, packet),
            Ev::Loopback(packet) => self.deliver(packet),
            Ev::Arrive(id) => {
                let Some(f) = self.flights.remove(&id) else { return }; // dropped by hand
                let at = f.to;
                if self.nodes[at].status != Status::Up {
                    return self.finish(id, f, Some("host is down"));
                }
                let mut packet = f.packet.clone();
                self.finish(id, f, None);
                if packet.dst == at {
                    return self.deliver(packet);
                }
                packet.ttl = packet.ttl.saturating_sub(1);
                if packet.ttl == 0 {
                    return self.icmp(at, &packet, "ttl-exceeded", json!({}));
                }
                self.forward(at, packet);
            }
        }
    }

    fn deliver(&mut self, p: Packet) {
        self.nodes[p.dst].received += 1;
        if p.proto == ICMP {
            let mut event: Value = serde_json::from_slice(&p.data).unwrap_or(json!({}));
            event["k"] = "icmp".into();
            return self.turn(p.dst, event, vec![], Some(p.id));
        }
        let from = &self.nodes[p.src];
        let event = json!({
            "k": "packet", "id": p.id, "from": from.spec.id, "src": ip_text(from.ip),
            "port": p.port, "srcPort": p.src_port, "ttl": p.ttl,
        });
        self.turn(p.dst, event, p.data, Some(p.id));
    }

    // --- mutations ---------------------------------------------------------

    fn set_up(&mut self, link: usize, up: bool) {
        self.links[link].up = up;
        if !up {
            // What is on a severed wire is gone.
            let ids: Vec<u64> = self.flights.iter().filter(|(_, f)| f.link == link).map(|(id, _)| *id).collect();
            for id in ids {
                self.drop_flight(id, "link was cut");
            }
        }
    }

    fn drop_flight(&mut self, id: u64, why: &str) {
        if let Some(mut f) = self.flights.remove(&id) {
            f.t1 = self.now;
            self.finish(id, f, Some(why));
        }
    }

    fn apply(&mut self, m: &Mutation) -> Result<()> {
        match m {
            Mutation::Kill { node } => {
                let i = self.node(node)?;
                if self.nodes[i].status != Status::Up {
                    bail!("{node} is not running");
                }
                self.stop(i, Status::Down);
            }
            Mutation::Restart { node } => {
                let i = self.node(node)?;
                self.stop(i, Status::Down);
                self.nodes[i].status = Status::Up;
                self.reroute();
                self.boot(i);
            }
            Mutation::AddNode { id, x, y, program, links } => {
                for peer in links {
                    self.node(peer)?;
                }
                let config = (self.nodes.iter().find(|n| n.spec.program == *program))
                    .map_or(Value::Null, |n| n.spec.config.clone());
                let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
                let i = self.push_node(NodeSpec { id: id.clone(), x, y, program: program.clone(), config })?;
                self.nodes[i].status = Status::Up;
                let mut links = links.clone();
                links.sort();
                links.dedup();
                for peer in &links {
                    self.push_link(id, peer, self.scenario.link_defaults.clamped())?;
                }
                self.reroute();
                self.boot(i);
            }
            Mutation::SetProgram { program, source } => {
                if !self.scenario.programs.contains_key(program) {
                    bail!("there is no program called \"{program}\"");
                }
                self.scenario.programs.insert(program.clone(), source.clone());
                for i in 0..self.nodes.len() {
                    if self.nodes[i].spec.program == *program {
                        self.stop(i, Status::Down);
                        self.nodes[i].status = Status::Up;
                        self.reroute();
                        self.boot(i);
                    }
                }
            }
            Mutation::AddLink { a, b } => {
                self.push_link(a, b, self.scenario.link_defaults.clamped())?;
                self.reroute();
            }
            Mutation::Cut { link } | Mutation::Heal { link } => {
                let l = self.link(link)?;
                self.set_up(l, matches!(m, Mutation::Heal { .. }));
                self.reroute();
            }
            Mutation::Partition { side } => {
                let side = side.iter().map(|s| self.node(s)).collect::<Result<Vec<_>>>()?;
                for l in 0..self.links.len() {
                    if side.contains(&self.links[l].a) != side.contains(&self.links[l].b) {
                        self.set_up(l, false);
                    }
                }
                self.reroute();
            }
            Mutation::HealAll => {
                self.links.iter_mut().for_each(|l| l.up = true);
                self.blocked.clear();
                self.reroute();
            }
            Mutation::SetLink { link, props } => {
                let l = self.link(link)?;
                self.links[l].props = merge_props(self.links[l].props, Some(props))?;
                self.reroute();
            }
            Mutation::Intercept { link, source } => {
                let l = self.link(link)?;
                let vm = match source {
                    None => None,
                    Some(source) => {
                        let mut vm = Vm::spawn();
                        let seed = Rng::stream(self.seed, &format!("intercept {link}")).next();
                        let effects = vm.boot(helper_boot(seed), Program::Function { source, name: "intercept" });
                        if let Some(e) = crash_text(&effects) {
                            bail!("{e}");
                        }
                        Some(vm)
                    }
                };
                self.links[l].vm = vm;
                self.links[l].interceptor = source.clone();
            }
            Mutation::DropPacket { flight } => {
                if !self.flights.contains_key(flight) {
                    bail!("that packet has already landed");
                }
                self.drop_flight(*flight, "dropped by hand");
            }
            Mutation::EditPacket { flight, text } => {
                let Some(f) = self.flights.get_mut(flight) else { bail!("that packet has already landed") };
                f.packet.data = text.clone().into_bytes();
            }
            Mutation::Block { from, to, both } => {
                let (a, b) = (self.node(from)?, self.node(to)?);
                self.blocked.insert((a, b));
                if *both {
                    self.blocked.insert((b, a));
                }
                let ids: Vec<u64> = (self.flights.iter())
                    .filter(|(_, f)| self.blocked.contains(&(f.packet.src, f.packet.dst)))
                    .map(|(id, _)| *id)
                    .collect();
                for id in ids {
                    self.drop_flight(id, "route blocked");
                }
            }
            Mutation::Unblock { from, to } => {
                let pair = (self.node(from)?, self.node(to)?);
                self.blocked.remove(&pair);
            }
            Mutation::Inject { from, to, port, text } => {
                let (src, dst) = (self.node(from)?, self.node(to)?);
                if text.len() > 60_000 {
                    bail!("a packet can carry at most 60,000 bytes");
                }
                let data = text.clone().into_bytes();
                let packet =
                    Packet { id: self.next_packet, src, dst, proto: UDP, src_port: *port, port: *port, ttl: 64, data, cause: None };
                self.next_packet += 1;
                self.originate(packet);
            }
        }
        let text = serde_json::to_string(m)?;
        self.note("mutate", &[], text.as_bytes());
        self.run_check();
        Ok(())
    }
}

fn crash_text(effects: &[Effect]) -> Option<&str> {
    effects.iter().find_map(|e| match e {
        Effect::Out { kind, text } if kind == "crash" => Some(text.as_str()),
        _ => None,
    })
}

pub fn ip_text(ip: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

fn printable(data: &[u8]) -> bool {
    std::str::from_utf8(data).is_ok_and(|s| !s.chars().any(|c| c.is_control() && !c.is_whitespace()))
}

fn payload_text(data: &[u8]) -> String {
    match std::str::from_utf8(data) {
        Ok(s) if printable(data) => s.chars().take(2000).collect(),
        _ => data.iter().take(600).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" "),
    }
}

/// A short name for a payload: its `type` field if it has one.
fn label(text: &str) -> String {
    if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(text)
        && let Some(t) = o.get("type").and_then(Value::as_str)
    {
        return t.chars().take(20).collect();
    }
    text.chars().take(14).collect()
}
