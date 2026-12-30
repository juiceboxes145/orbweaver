// Runs once in every fresh isolate, before any user code. It hides Deno, swaps
// every source of nondeterminism (clock, timers, randomness) for a simulated
// one, and exposes the `node` API. The host drives everything via __turn().
((g) => {
  "use strict";
  const core = Deno.core;
  const { op_orb_event, op_orb_body, op_orb_out, op_orb_send, op_orb_timer } = core.ops;
  const { encode, decode } = core;
  delete g.Deno;
  // GC timing is not reproducible, so nothing may observe it.
  delete g.WeakRef;
  delete g.FinalizationRegistry;

  let nowUs = 0;

  // --- seeded randomness (sfc32) ---
  let s0 = 1, s1 = 2, s2 = 3, s3 = 4;
  const random = () => {
    const t = (((s0 + s1) | 0) + s3) | 0;
    s3 = (s3 + 1) | 0;
    s0 = s1 ^ (s1 >>> 9);
    s1 = (s2 + (s2 << 3)) | 0;
    s2 = ((s2 << 21) | (s2 >>> 11)) + t | 0;
    return (t >>> 0) / 4294967296;
  };
  const seed = (lo, hi) => {
    s0 = lo | 0; s1 = hi | 0; s2 = 0x9e3779b9 | 0; s3 = 1;
    for (let i = 0; i < 12; i++) random();
  };
  Math.random = random;

  // --- simulated clock ---
  const now = () => nowUs / 1000;
  const EPOCH = 1767225600000; // simulations start at 2026-01-01T00:00:00Z
  const RealDate = Date;
  g.Date = class Date extends RealDate {
    constructor(...a) { a.length ? super(...a) : super(EPOCH + Math.floor(now())); }
    static now() { return EPOCH + Math.floor(now()); }
  };
  g.performance = { now, timeOrigin: EPOCH };

  // --- timers ---
  let nextTimer = 1;
  const timers = new Map();
  const arm = (id, ms) => op_orb_timer(id, Math.max(0, Math.round((Number(ms) || 0) * 1000)));
  g.setTimeout = (fn, ms, ...args) => {
    const id = nextTimer++;
    timers.set(id, { fn, args });
    arm(id, ms);
    return id;
  };
  g.setInterval = (fn, ms, ...args) => {
    const id = nextTimer++;
    // A zero interval would stop simulated time from ever advancing.
    const every = Math.max(1, Number(ms) || 0);
    timers.set(id, { fn, args, every });
    arm(id, every);
    return id;
  };
  g.clearTimeout = g.clearInterval = (id) => { timers.delete(id); };

  g.TextEncoder ??= class { encode(s = "") { return encode(String(s)); } };
  g.TextDecoder ??= class { decode(b) { return b ? decode(new Uint8Array(b.buffer ?? b, b.byteOffset ?? 0, b.byteLength)) : ""; } };

  const show = (v) => {
    if (typeof v === "string") return v;
    if (v instanceof Error) return v.stack ?? String(v);
    try { return JSON.stringify(v) ?? String(v); } catch { return String(v); }
  };
  const log = (level) => (...a) => op_orb_out("log", level + " " + a.map(show).join(" "));
  g.console = { log: log("info"), info: log("info"), debug: log("info"), warn: log("warn"), error: log("error") };

  const toBytes = (d) => {
    if (d instanceof Uint8Array) return d;
    if (d instanceof ArrayBuffer) return new Uint8Array(d);
    return encode(typeof d === "string" ? d : JSON.stringify(d ?? null));
  };
  const packet = (ev, body) => ({
    id: ev.id, from: ev.from, src: ev.src, port: ev.port, srcPort: ev.srcPort, ttl: ev.ttl,
    data: body,
    text() { return decode(body); },
    json() { return JSON.parse(decode(body)); },
  });

  // --- the node API ---
  const inbox = [];
  const waiting = [];
  const icmpHandlers = [];
  let store = {};

  const recv = ({ timeout } = {}) => {
    if (inbox.length) return Promise.resolve(inbox.shift());
    return new Promise((resolve) => {
      const w = { resolve };
      waiting.push(w);
      if (timeout !== undefined) {
        w.timer = g.setTimeout(() => {
          const i = waiting.indexOf(w);
          if (i >= 0) waiting.splice(i, 1);
          resolve(null);
        }, timeout);
      }
    });
  };

  const node = {
    id: "", ip: "", config: {}, peers: [], neighbors: [],
    now,
    random,
    sleep: (ms) => new Promise((r) => g.setTimeout(r, ms)),
    send(to, data, { port = 9000, srcPort = 9000, ttl = 64 } = {}) {
      op_orb_send(String(to), srcPort, port, ttl, toBytes(data));
    },
    recv,
    async *[Symbol.asyncIterator]() { while (true) yield await recv(); },
    onIcmp(fn) { icmpHandlers.push(fn); },
    log: (...a) => g.console.log(...a),
    publish: (state) => op_orb_out("publish", JSON.stringify(state)),
    assert(ok, msg = "assertion failed") { if (!ok) op_orb_out("assert", String(msg)); },
    storage: {
      get: (k) => (k in store ? JSON.parse(store[k]) : undefined),
      set(k, v) {
        store[k] = JSON.stringify(v ?? null);
        op_orb_out("store", JSON.stringify([String(k), store[k]]));
      },
    },
  };

  const handlers = {
    boot(ev) {
      Object.assign(node, { id: ev.id, ip: ev.ip, config: ev.config, peers: ev.peers, neighbors: ev.neighbors });
      store = Object.assign(Object.create(null), ev.storage);
      Object.freeze(node);
      g.node = node;
    },
    packet(ev) {
      const p = packet(ev, op_orb_body());
      const w = waiting.shift();
      if (!w) { inbox.push(p); return; }
      if (w.timer) g.clearTimeout(w.timer);
      w.resolve(p);
    },
    icmp(ev) { for (const fn of icmpHandlers) fn(ev); },
    timer(ev) {
      const t = timers.get(ev.id);
      if (!t) return;
      if (t.every) arm(ev.id, t.every); else timers.delete(ev.id);
      t.fn(...t.args);
    },
    intercept(ev) {
      const body = op_orb_body();
      const p = packet(ev, body);
      p.to = ev.to;
      const r = g.__user(p);
      if (r === false) return op_orb_out("verdict", '{"drop":true}');
      if (r && typeof r === "object") {
        if (r.data !== undefined) op_orb_send("", 0, 0, 0, toBytes(r.data));
        op_orb_out("verdict", JSON.stringify({ drop: !!r.drop, delay: Number(r.delay) || 0 }));
      }
    },
    check(ev) {
      const r = g.__user(ev.nodes, nowUs / 1000);
      if (r) op_orb_out("violation", String(r));
    },
  };

  Object.defineProperty(g, "__turn", {
    value: () => {
      const ev = JSON.parse(op_orb_event());
      nowUs = ev.now;
      if (ev.seed) seed(ev.seed[0], ev.seed[1]);
      handlers[ev.k]?.(ev);
    },
  });
  Object.defineProperty(g, "__crash", {
    value: (e) => op_orb_out("crash", e instanceof Error ? (e.stack ?? String(e)) : "Uncaught " + show(e)),
  });
})(globalThis);
