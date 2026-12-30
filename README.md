# Orbweaver

A network lab where every node is a JavaScript program, every packet is visible, and time runs backwards.
It can also hunt for bugs in your protocol by itself.

Inspired by Octoculus, a simulator built to test [ipqdp](https://github.com/shuntia/qdp). This is an independent
implementation; no code is shared.

```powershell
cargo run --release
```

Then open http://localhost:7788.

## What it does

- **Simulates an IP network.** Shortest-path routing over many hops, TTL, MTU, ICMP errors, latency, jitter, loss,
  duplication, bandwidth and queues.
- **Runs real programs.** Each node is ordinary async JavaScript in its own V8 isolate, embedded with `deno_core`.
- **Lets you interfere live.** Crash, restart and add nodes, cut links, partition groups, drop or rewrite a packet in
  flight, change code, and put a JavaScript interceptor on any link.
  A packet's panel can also block its route, isolate either end, or send an edited copy in any node's name.
- **Rewinds.** Drag the timeline back, look around, and play it again. Change something in the past and history forks.
- **Explains.** Click a packet to see the chain of packets that led to it, and what it caused.
- **Hunts.** Press "Hunt for bugs" and it tries up to a thousand runs with random crashes, cuts, partitions and loss.
  When a promise breaks, it looks for the simplest way to cause it and opens that run at the moment of failure.
- **Exports** a capture for Wireshark, and reproductions as JSON files.

## Why rewinding and hunting work

A simulation depends only on its scenario, its seed and the list of changes made to it. Programs can't see real time or
real randomness: `Date`, `Math.random`, `setTimeout` and friends are replaced by simulated ones. Rewinding simply runs
everything again up to an earlier moment. The fingerprint in the timeline is a hash of all history so far; if two match,
the runs were identical. The one exception is a program stuck in an endless loop, which is stopped after 3 real seconds.

## Command line

```
orbweaver run election --seed 4             run once and print the log
orbweaver hunt transfer --out bug.json      exits with 1 if it finds a bug
orbweaver replay bug.json                   the same failure again, exactly
orbweaver replay bug.json --latest          the same faults against today's code
```

`hunt` and `replay --latest` fit in CI.

## Writing a scenario

A folder in `scenarios/` with a `scenario.json`, node programs, and optionally `check.js`. Start by copying `election`.

```js
// A node. Top-level await works; packets arrive by iterating over `node`.
node.publish({ role: "follower" });             // shown on the map, seen by check.js
for await (const pkt of node) {
  node.send(pkt.from, { type: "pong", got: pkt.json() });
}
```

| `node.` | |
|---|---|
| `id`, `ip`, `config`, `peers`, `neighbors` | who and where this node is |
| `send(to, data, { port, srcPort, ttl })` | `to` is an id or address; `data` is bytes, text or anything JSON |
| `recv({ timeout })` | the next packet, or `null` after `timeout` ms |
| `sleep(ms)`, `now()`, `random()` | simulated time and seeded randomness |
| `onIcmp(fn)` | called with `ttl-exceeded`, `too-big` or `unreachable` errors |
| `storage.get(key)`, `storage.set(key, value)` | survives a crash, unlike variables |
| `publish(state)`, `log(...)`, `assert(ok, message)` | what the outside world sees |

`check.js` defines `check(nodes, now)`. It gets every running node's published state whenever one changes, and returns a
message if a promise is broken. Crashes and failed asserts count as bugs too.

## The examples

- **election**: leader election that forgets votes in a crash. The hunt gets two leaders in one term.
- **election-fixed**: the same program, saving votes first.
- **transfer**: a sliding window whose sequence numbers wrap too soon. Set `SEQ_SPACE` to 65536 to fix it. (The textbook
  fix, a smaller window, was the first one tried here. The hunt broke that too, by reordering packets with a route change.)
- **gossip**: thirteen nodes on an orb web, for playing with.

## Limits

- Traffic is UDP-like datagrams. There is no TCP, broadcast or fragmentation, and nothing touches the real network.
- Routes update instantly everywhere. Real routing protocols take time to notice.
- Rewinding re-runs from the start, so it gets slower as a run gets longer.
- A clean hunt means nothing broke in those runs. It isn't a proof.

## Code

`src/sim.rs` is the simulator, `vm.rs` and `prelude.js` the node runtime, `hunt.rs` the bug hunt, `lab.rs` the live
session, `server.rs` the local web server, `ui/` the page. `cargo test` covers the simulator and the hunt.

On Windows, building needs the Visual Studio C++ build tools.
