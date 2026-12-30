use orbweaver::hunt::{Progress, hunt};
use orbweaver::scenario::Scenario;
use orbweaver::sim::{LogEntry, Mutation, Sim, Status};
use serde_json::json;
use std::path::Path;

fn load(name: &str) -> Scenario {
    Scenario::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("scenarios"), name).unwrap()
}

/// a - b - c in a row, 10 ms per hop, no randomness.
fn chain(a: &str, b: &str, c: &str) -> Scenario {
    serde_json::from_value(json!({
        "title": "", "about": "",
        "nodes": [
            { "id": "a", "x": 0, "y": 0, "program": "a" },
            { "id": "b", "x": 0, "y": 0, "program": "b" },
            { "id": "c", "x": 0, "y": 0, "program": "c" },
        ],
        "links": [{ "between": ["a", "b"] }, { "between": ["b", "c"] }],
        "link_defaults": { "latency_ms": 10, "jitter_ms": 0 },
        "programs": { "a": a, "b": b, "c": c },
    }))
    .unwrap()
}

fn sim(s: Scenario) -> Sim {
    Sim::new(s, 1, vec![], true).unwrap()
}

fn log(s: &Sim) -> Vec<(f64, String)> {
    s.logs.iter().map(|l| (l.t as f64 / 1000.0, l.text.clone())).collect()
}

const ECHO: &str = "for await (const p of node) node.send(p.from, 'echo ' + p.text())";
const PRINT: &str = "node.onIcmp(e => node.log(e.type, e.router ?? '')); for await (const p of node) node.log(p.text(), p.ttl)";

#[test]
fn packets_are_routed_and_take_time() {
    let mut s = sim(chain(&format!("node.send('10.0.0.3', 'hi'); {PRINT}"), "", ECHO));
    s.run_until(100_000, None, false);
    assert_eq!(log(&s), [(40.0, "echo hi 63".into())]);
}

#[test]
fn icmp_errors() {
    let go = |send: &str| {
        let mut s = sim(chain(&format!("{send}; {PRINT}"), "", ECHO));
        s.run_until(100_000, None, false);
        log(&s).into_iter().map(|l| l.1).collect::<Vec<_>>()
    };
    assert_eq!(go("node.send('c', 'x', { ttl: 1 })"), ["ttl-exceeded b"]);
    assert_eq!(go("node.send('c', 'x'.repeat(1473))"), ["too-big a"]);
    assert_eq!(go("node.send('zed', 'x')"), ["send: no host \"zed\"", "unreachable "]);
    // The largest payload that fits a 1500 byte MTU gets through.
    assert_eq!(go("node.send('c', 'x'.repeat(1467))").len(), 1);
}

#[test]
fn bandwidth_queues_packets() {
    let mut sc = chain("for (let i = 0; i < 3; i++) node.send('b', 'x'.repeat(97))", PRINT, "");
    sc.link_defaults.bandwidth_kbps = 100.0; // 125 bytes with headers: 10 ms each
    let mut s = sim(sc);
    s.run_until(100_000, None, false);
    assert_eq!(log(&s).iter().map(|l| l.0).collect::<Vec<_>>(), [20.0, 30.0, 40.0]);
}

#[test]
fn time_and_randomness_are_simulated() {
    let probe = "const t = Date.now(); await node.sleep(1500); node.log(Date.now() - t, performance.now(), Math.random(), typeof Deno)";
    let run = || {
        let mut s = sim(chain(probe, "", ""));
        s.run_until(2_000_000, None, false);
        log(&s)
    };
    assert!(run()[0].1.starts_with("1500 1500 0."));
    assert!(run()[0].1.ends_with("undefined"));
    assert_eq!(run(), run());
}

#[test]
fn crashes_and_hangs_are_contained() {
    let mut s = sim(chain("await node.sleep(5); null.boom", "await node.sleep(5); while (true);", ECHO));
    s.run_until(50_000, None, false);
    let status: Vec<_> = s.nodes.iter().map(|n| n.status).collect();
    assert_eq!(status, [Status::Crashed, Status::Crashed, Status::Up]);
    assert!(s.violations[0].text.contains("boom"), "{:?}", s.violations);
    assert!(s.violations[1].text.contains("infinite loop"), "{:?}", s.violations);
}

#[test]
fn interceptors_drop_delay_and_rewrite() {
    let mut s = sim(chain("await node.sleep(1); for (const m of ['no', 'slow', 'old']) node.send('b', m)", PRINT, ""));
    let bad = Mutation::Intercept { link: "a~b".into(), source: Some("let x = ;".into()) };
    assert!(s.mutate(bad).is_err());
    assert!(s.log.is_empty(), "a rejected change must not enter history");
    let source = "function intercept(p) {
        if (p.text() === 'no') return false;
        if (p.text() === 'slow') return { delay: 30 };
        return { data: 'new' };
    }";
    s.mutate(Mutation::Intercept { link: "a~b".into(), source: Some(source.into()) }).unwrap();
    s.run_until(100_000, None, false);
    assert_eq!(log(&s), [(11.0, "new 64".into()), (41.0, "slow 64".into())]);
}

#[test]
fn storage_survives_a_crash_but_memory_does_not() {
    let p = "let mem = 0; mem++; const n = (node.storage.get('n') ?? 0) + 1; node.storage.set('n', n); node.log(mem, n)";
    let mut s = sim(chain(p, "", ""));
    s.run_until(1000, None, false);
    s.mutate(Mutation::Kill { node: "a".into() }).unwrap();
    s.mutate(Mutation::Restart { node: "a".into() }).unwrap();
    assert_eq!(log(&s).iter().map(|l| l.1.as_str()).collect::<Vec<_>>(), ["1 1", "1 2"]);
}

/// The promise everything else rests on: replaying the log of a session full of
/// live changes gives the same history, no matter how time was sliced.
#[test]
fn replay_is_exact() {
    let mut live = Sim::new(load("gossip"), 7, vec![], true).unwrap();
    let mut t = 0;
    let mut advance = |s: &mut Sim, us: u64| {
        t += us;
        while s.now < t {
            s.run_until((s.now + 3_333).min(t), None, false);
        }
    };
    advance(&mut live, 700_000);
    live.mutate(Mutation::Cut { link: "hub~in1".into() }).unwrap();
    live.mutate(Mutation::Kill { node: "in3".into() }).unwrap();
    advance(&mut live, 450_000);
    live.mutate(Mutation::Restart { node: "in3".into() }).unwrap();
    live.mutate(Mutation::AddNode {
        id: "late".into(), x: 0.1, y: 0.1, program: "node.js".into(), links: vec!["hub".into(), "out2".into()],
    }).unwrap();
    // Single steps, then act while a packet is in the air.
    while live.flights.is_empty() {
        let next = live.next_event_at().unwrap();
        live.step_within(next);
    }
    let flight = *live.flights.keys().next().unwrap();
    live.mutate(Mutation::DropPacket { flight }).unwrap();
    live.mutate(Mutation::SetLink {
        link: "hub~in2".into(), props: json!({ "loss": 0.5, "duplicate": 0.5 }).as_object().unwrap().clone(),
    }).unwrap();
    let end = live.now + 2_000_000;
    live.run_until(end, None, false);

    let mut replay = Sim::new(load("gossip"), 7, live.log.clone(), false).unwrap();
    replay.run_until(end, None, false);
    assert_eq!(replay.steps, live.steps);
    assert_eq!(replay.hash, live.hash);

    let mut other = Sim::new(load("gossip"), 8, vec![], false).unwrap();
    other.run_until(end, None, false);
    assert_ne!(other.hash, live.hash);
}

#[test]
fn changing_the_past_discards_the_future() {
    let log = vec![
        LogEntry { at_us: 1_000, step: None, mutation: Mutation::Cut { link: "a~b".into() } },
        LogEntry { at_us: 9_000, step: None, mutation: Mutation::HealAll },
    ];
    let mut s = Sim::new(chain("", "", ""), 1, log, true).unwrap();
    s.run_until(5_000, None, false);
    s.mutate(Mutation::Kill { node: "c".into() }).unwrap();
    assert_eq!(s.log.len(), 2);
    assert!(matches!(s.log[1].mutation, Mutation::Kill { .. }));
}

#[test]
fn hunt_finds_and_shrinks_the_transfer_bug() {
    let found = hunt(&load("transfer"), 1, 200, &Progress::default()).unwrap().expect("a known bug");
    assert!(found.repro.faults.len() <= 4, "{:?}", found.repro.faults);
    let mut replay = found.repro.sim(false).unwrap();
    replay.run_until(u64::MAX / 2, None, true);
    assert_eq!(format!("{:016x}", replay.hash), found.repro.hash);
}

#[test]
fn a_large_sequence_space_survives_the_hunt() {
    let mut s = load("transfer");
    let fixed = s.programs["sender.js"].replace("SEQ_SPACE = 8;", "SEQ_SPACE = 65536;");
    assert!(fixed.contains("65536;"));
    s.programs.insert("sender.js".into(), fixed);
    assert!(hunt(&s, 1, 300, &Progress::default()).unwrap().is_none());
}

#[test]
fn capture_has_valid_checksums() {
    let mut s = sim(chain("node.send('c', 'odd')", "", ""));
    s.run_until(50_000, None, false);
    let file = orbweaver::pcap::export(&s);
    let ip = &file[24 + 16..];
    assert_eq!(ip.len(), 31);
    let sum = |b: &[u8]| {
        let mut n: u32 = b.chunks(2).map(|p| ((p[0] as u32) << 8) + *p.get(1).unwrap_or(&0) as u32).sum();
        while n > 0xffff { n = (n & 0xffff) + (n >> 16) }
        n
    };
    assert_eq!(sum(&ip[..20]), 0xffff);
    let pseudo = [&ip[12..20], &[0, 17, 0, 11], &ip[20..]].concat();
    assert_eq!(sum(&pseudo), 0xffff);
}

#[test]
fn routes_can_be_blocked_and_packets_sent_in_another_name() {
    let mut s = sim(chain("", "", PRINT));
    let send = |text: &str| Mutation::Inject { from: "a".into(), to: "c".into(), port: 1, text: text.into() };
    s.mutate(Mutation::Block { from: "a".into(), to: "c".into(), both: false }).unwrap();
    s.mutate(send("stopped")).unwrap();
    s.run_until(50_000, None, false);
    s.mutate(Mutation::Unblock { from: "a".into(), to: "c".into() }).unwrap();
    s.mutate(send("through")).unwrap();
    s.run_until(100_000, None, false);
    assert_eq!(log(&s), [(70.0, "through 63".into())]);
    assert!(s.hops.iter().any(|h| h.lost.as_deref() == Some("route blocked")));
    let mut replay = Sim::new(chain("", "", PRINT), 1, s.log.clone(), false).unwrap();
    replay.run_until(100_000, None, false);
    assert_eq!(replay.hash, s.hash);
}
