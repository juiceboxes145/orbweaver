// The Orbweaver page: a live map of the network, a timeline woven from every
// packet, and an inspector for whatever is selected.

const $ = (id) => document.getElementById(id);
const css = getComputedStyle(document.documentElement);
const COLOR = Object.fromEntries(["night", "panel", "line", "ink", "dim", "silk", "accent", "dew", "gold", "icmp", "broken"]
  .map((name) => [name, css.getPropertyValue(`--${name}`).trim()]));
const FONT = getComputedStyle(document.body).fontFamily;
const calm = matchMedia("(prefers-reduced-motion: reduce)");

/** Builds an element. All text goes through textContent, never HTML. */
function h(tag, props = {}, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k in el && k !== "list") el[k] = v;
    else el.setAttribute(k, v);
  }
  el.append(...children.flat().filter((c) => c != null && c !== false));
  return el;
}
const ms = (us, digits = 1) => `${(us / 1000).toLocaleString("en", { minimumFractionDigits: digits, maximumFractionDigits: digits })} ms`;
const count = (n) => Math.round(n).toLocaleString("en");
const linkName = (id) => id.replace("~", " to ");
const timecode = (us) => `${String(Math.floor(us / 60e6)).padStart(2, "0")}:${((us % 60e6) / 1e6).toFixed(3).padStart(6, "0")}`;

const ROLE = { leader: "#d9893a", candidate: "#e2c044", follower: "#5b9bd5" };
const HUES = ["#67b168", "#5b9bd5", "#9b6bc9", "#6fc3cf", "#d98c8c", "#a8d672", "#e2c044"];
const nodeColor = (n) => ROLE[n.state?.role] ?? HUES[Math.max(0, Object.keys(programs).indexOf(n.program)) % HUES.length];
/** Packets of one kind share a color. */
const packetColor = (p) => (p.icmp ? COLOR.icmp : HUES[[...p.label].reduce((a, c) => (a * 31 + c.charCodeAt(0)) >>> 0, 7) % HUES.length]);


// --- state -----------------------------------------------------------------

let frame = null; // latest live state from the lab
let frameAt = 0;
let info = { scenario: {}, seed: 1 };
let programs = {}, interceptors = {}, changes = [];
let epoch = -1;
let hops = new Map(); // crossing id -> finished crossing, including known futures
let broken = new Map(); // text -> violation, including known futures
let logs = [];
let selection = null; // { kind: "node" | "link" | "packet" | "group" | "add" | "found", ... }
let found = null;
let dismissed = ""; // the violation whose notice was closed
const moved = new Map(); // nodes dragged on this page
const pluck = new Map(); // link id -> time it was last touched by a packet

// --- connection ------------------------------------------------------------

let socket;
function connect() {
  socket = new WebSocket(`ws://${location.host}/ws`);
  socket.onmessage = (e) => receive(JSON.parse(e.data));
  socket.onclose = () => {
    badge("conn", "offline", "bad");
    toast("Lost the connection to Orbweaver. Trying again\u2026 Is it still running?");
    setTimeout(connect, 1500);
  };
  socket.onopen = () => { $("toast").hidden = true; badge("conn", "connected", "good"); };
}
const ask = (request) => socket.readyState === 1 && socket.send(JSON.stringify(request));
const change = (op, args) => ask({ do: "mutate", change: { op, ...args } });

function badge(id, text, cls) {
  $(id).textContent = text;
  $(id).className = `badge ${cls}`;
}
function forget(after) {
  for (const [id, hop] of hops) if (hop.t1 > after) hops.delete(id);
  for (const [text, v] of broken) if (v.t > after) broken.delete(text);
}

function receive(m) {
  if (m.type === "error") return toast(m.text);
  if (m.type === "hunted") return hunted(m);
  if (m.type === "reset") {
    seeking = false;
    if (m.epoch !== epoch) {
      hops.clear(); broken.clear(); moved.clear();
      view.start = Math.max(0, m.t - view.span * 0.85);
      if (selection?.kind !== "found") selection = null;
    }
    epoch = m.epoch;
    info = m;
    logs = m.logs;
    for (const hop of m.hops) hops.set(hop.id, hop);
    fillScenarios();
    inspect();
    return;
  }
  if (m.epoch !== epoch) {
    // The past was changed, so the future we knew no longer applies.
    epoch = m.epoch;
    forget(m.t ?? frame?.t ?? 0);
  }
  if (m.type === "topology") {
    programs = m.programs; interceptors = m.interceptors; changes = m.log;
    inspect();
    return;
  }
  const first = !frame;
  const structure = frame && signature(frame);
  frame = m;
  frameAt = performance.now();
  for (const hop of m.hops) hops.set(hop.id, hop);
  if (hops.size > 24000) hops = new Map([...hops].slice(-18000));
  for (const v of m.violations) broken.set(`${v.node ?? ""} ${v.text}`, v);
  for (const f of m.flights) pluck.set(f.from < f.to ? `${f.from}~${f.to}` : `${f.to}~${f.from}`, frameAt);
  if (m.logs.length) { logs.push(...m.logs); if (logs.length > 2000) logs.splice(0, 500); }
  if (first || structure !== signature(m)) inspect(); else live(m.logs);
  controls();
}
const signature = (f) => f.nodes.map((n) => n.id + n.status).join() + f.links.map((l) => l.id + l.up + l.intercepted).join() + f.blocked.join();

/** The simulated time to draw, gliding between updates from the lab. */
function clock() {
  if (!frame) return 0;
  if (!frame.playing) return frame.t;
  return frame.t + Math.min(performance.now() - frameAt, 60) * 1000 * frame.speed;
}

// --- top bar and notices ---------------------------------------------------

function fillScenarios() {
  $("scenario").replaceChildren(...info.scenarios.map((s) => h("option", { value: s.id }, s.title)));
  $("scenario").value = info.scenario.id;
  $("seed").value = info.seed;
}
const load = () => {
  dismissed = ""; found = null; selection = null;
  ask({ do: "load", scenario: $("scenario").value, seed: Math.max(0, Math.floor(Number($("seed").value)) || 0) });
  ask({ do: "play", on: true });
};
$("scenario").onchange = load;
$("reload").onclick = load;
$("seed").onchange = load;
const play = (on = !frame?.playing) => ask({ do: "play", on });
$("play").onclick = () => play();
$("step").onclick = () => ask({ do: "step" });
$("speed").onchange = (e) => ask({ do: "speed", value: Number(e.target.value) });
$("pause-on-break").onchange = (e) => ask({ do: "pauseOnBreak", on: e.target.checked });
$("heal-all").onclick = () => change("healAll");
$("add-node").onclick = () => select({ kind: "add", x: 0.5 + (Math.random() - 0.5) * 0.3, y: 0.5 + (Math.random() - 0.5) * 0.3 });

let hunts = 0, huntedScenario = "";
$("hunt").onclick = () => {
  if (frame?.hunt) return ask({ do: "stopHunt" });
  if (huntedScenario !== info.scenario.id) { hunts = 0; huntedScenario = info.scenario.id; }
  hunts++;
  found = null;
  if (selection?.kind === "found") select(null);
  ask({ do: "hunt", trials: 1000, seed: hunts });
};

function hunted(m) {
  if (m.error) return toast(m.error);
  found = m;
  select({ kind: "found" });
}

let toastTimer;
function toast(text) {
  $("toast").textContent = text;
  $("toast").hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => ($("toast").hidden = true), 7000);
}

let noticeKey = "";
function notice(key, cls, build) {
  const box = $("notice");
  if (key !== noticeKey) {
    noticeKey = key;
    box.hidden = !key;
    box.className = `notice ${cls}`;
    box.replaceChildren(...(key ? build() : []));
  }
}

function controls() {
  $("play").textContent = frame.playing ? "Pause" : "Play";
  $("clock").textContent = `t=${timecode(frame.t)}`;
  badge("state", frame.playing ? "running" : "paused", frame.playing ? "run" : "stop");
  $("hash").textContent = frame.hash;
  $("hunt").textContent = frame.hunt ? "Stop hunting" : "Hunt for bugs";
  const speed = [...$("speed").options].find((o) => Number(o.value) === frame.speed);
  if (speed && document.activeElement !== $("speed")) $("speed").value = speed.value;
  $("pause-on-break").checked = frame.pauseOnBreak;
  const bar = $("strands");
  bar.setAttribute("aria-valuemax", Math.round(frame.end / 1000));
  bar.setAttribute("aria-valuenow", Math.round(frame.t / 1000));
  bar.setAttribute("aria-valuetext", ms(frame.t));

  legend();
  if (frame.hunt) {
    notice("hunting", "hunting", () => [h("strong", { id: "hunt-count" }), h("progress", { id: "hunt-bar", max: 1 }), h("span", { id: "hunt-text" })]);
    const { trials, of, simulated, shrinking } = frame.hunt;
    $("hunt-count").textContent = shrinking ? "Caught one" : `Run ${count(trials)} of ${count(of)}`;
    $("hunt-text").textContent = shrinking
      ? `Looking for the simplest way to cause it (${count(trials)} runs so far)`
      : `Breaking things at random, ${count(simulated)} simulated seconds so far`;
    if (shrinking) $("hunt-bar").removeAttribute("value"); else $("hunt-bar").value = trials / of;
    return;
  }
  const v = frame.violations.at(-1);
  if (v && v.text !== dismissed) {
    notice(`broken ${v.text} ${v.t}`, "broken", () => [
      h("span", {}, `${v.node ? v.node + ": " : ""}${v.text}`),
      h("button", { onclick: () => ask({ do: "seek", us: Math.max(0, v.t - 100_000) }) }, "Rewind 100 ms"),
      h("button", { onclick: saveRepro }, "Save reproduction"),
      h("button", { onclick: () => { dismissed = v.text; controls(); } }, "Dismiss"),
    ]);
  } else notice("", "", () => []);
}
let legendKey = "";
/** Names the node colors that are on the map right now. */
function legend() {
  const seen = new Map();
  for (const n of frame.nodes) if (n.status === "up") seen.set(n.state?.role ?? n.program.split("/").at(-1), nodeColor(n));
  if (frame.nodes.some((n) => n.status !== "up")) seen.set("down", "#3a4150");
  if (frame.flights.some((f) => f.icmp)) seen.set("ICMP error", COLOR.icmp);
  if (frame.links.some((l) => !l.up) || frame.blocked.length) seen.set("cut or blocked", COLOR.broken);
  if (frame.links.some((l) => l.intercepted)) seen.set("interceptor ◆", COLOR.ink);
  const key = JSON.stringify([...seen]);
  if (key === legendKey) return;
  legendKey = key;
  $("legend").replaceChildren(...[...seen].map(([text, color]) => h("li", {}, h("span", { className: "key", style: `background:${color}` }), text)));
}
const saveRepro = () => h("a", { href: "/repro.json", download: "orbweaver-repro.json" }).click();

// --- inspector -------------------------------------------------------------

const refs = {}; // live-updating parts of the current panel

function select(s) {
  selection = s;
  inspect(true);
}

const node = (id) => frame?.nodes.find((n) => n.id === id);
const link = (id) => frame?.links.find((l) => l.id === id);

let drafts = {}; // unsaved editor text, so a redraw never loses typing
function editor(key, value, cls = "") {
  return h("textarea", {
    value: drafts[key] ?? value, spellcheck: false, className: cls, "aria-label": "Code",
    oninput: (e) => (drafts[key] = e.target.value),
    onkeydown: (e) => {
      if (e.key !== "Tab" || e.shiftKey) return;
      e.preventDefault();
      e.target.setRangeText("  ", e.target.selectionStart, e.target.selectionEnd, "end");
      drafts[key] = e.target.value;
    },
  });
}

function inspect(force = false) {
  if (!frame) return;
  const box = $("inspector");
  // Don't pull the rug from under someone who is typing or dragging a slider.
  if (!force && box.contains(document.activeElement) && document.activeElement.matches("textarea, input, select")) return;
  const scroll = force ? 0 : box.scrollTop;
  for (const k in refs) delete refs[k];
  const panel = { node: nodePanel, link: linkPanel, packet: packetPanel, group: groupPanel, add: addPanel, found: foundPanel }[selection?.kind];
  box.replaceChildren(...((panel && panel()) || overview()).filter(Boolean));
  box.scrollTop = scroll;
  live();
}

const title = (text) =>
  h("div", { className: "head" }, h("button", { onclick: () => select(null) }, "← Back"), h("h2", {}, text));
const card = (name, ...children) => h("div", { className: "card" }, name && h("h3", {}, name), ...children);

let linksOpen = false;
function overview() {
  refs.roster = new Map();
  return [
    card(info.scenario.title ?? "", h("p", {}, info.scenario.about ?? "")),
    card("Nodes", h("div", { className: "roster" }, frame.nodes.map((n) => {
      const dot = h("span", { className: "key" }), state = h("small");
      const row = h("button", { onclick: () => select({ kind: "node", id: n.id }) }, dot, h("b", {}, n.id), state);
      refs.roster.set(n.id, { row, dot, state });
      return row;
    }))),
    h("details", { className: "card", open: linksOpen, ontoggle: (e) => (linksOpen = e.target.open) },
      h("summary", {}, `Links (${frame.links.length})`), h("div", { className: "names" },
        frame.links.map((l) => h("button", { onclick: () => select({ kind: "link", id: l.id }) }, linkName(l.id))))),
    frame.blocked.length > 0 && card("Blocked routes", h("div", { className: "buttons" }, frame.blocked.map(([from, to]) =>
      h("button", { onclick: () => change("unblock", { from, to }), title: "Unblock" }, `${from} → ${to}  ✕`)))),
    changes.length > 0 && card("Changes in this run", stepList(changes)),
    logSection("Log", () => true),
  ];
}
const stateText = (n) => Object.entries(n.state ?? {}).map(([k, v]) => (k === "role" ? v : `${k} ${typeof v === "string" ? v : JSON.stringify(v)}`)).join(", ");

const STEP = {
  kill: (c) => `crash ${c.node}`, restart: (c) => `restart ${c.node}`, addNode: (c) => `add ${c.id}`,
  setProgram: (c) => `new code for ${c.program}`, addLink: (c) => `link ${c.a} to ${c.b}`,
  cut: (c) => `cut ${linkName(c.link)}`, heal: (c) => `heal ${linkName(c.link)}`,
  partition: (c) => `cut off ${c.side.join(", ")}`, healAll: () => "heal all links",
  setLink: (c) => `set ${linkName(c.link)}: ${Object.entries(c.props).map(([k, v]) => `${k.replace("_", " ")} ${+Number(v).toFixed(3)}`).join(", ")}`,
  intercept: (c) => `${c.source ? "intercept" : "stop intercepting"} ${linkName(c.link)}`,
  dropPacket: () => "drop a packet", editPacket: () => "rewrite a packet",
  block: (c) => `block ${c.from} ${c.both ? "and" : "to"} ${c.to}`, unblock: (c) => `unblock ${c.from} to ${c.to}`,
  inject: (c) => `send a packet as ${c.from} to ${c.to}`,
};
const describe = (c) => STEP[c.op]?.(c) ?? c.op;
const line = (t, cls, ...text) => h("li", { className: cls }, h("time", {}, (t / 1000).toFixed(1)), h("span", {}, ...text));
const stepList = (list, end) =>
  h("ol", { className: "log steps" }, list.map((c) => line(c.at_us, "", describe(c))), end && line(end.t, "broken", end.text));

function logSection(name, filter) {
  refs.log = h("ol", { className: "log" });
  refs.logFilter = filter;
  refs.log.append(...logs.filter(filter).slice(-300).map(logLine));
  queueMicrotask(() => refs.log && (refs.log.scrollTop = 1e9));
  return card(name, refs.log);
}
const logLine = (l) => line(l.t, l.level, h("b", {}, l.node), ` ${l.text}`);

function nodePanel() {
  const n = node(selection.id);
  if (!n) return null;
  const up = n.status === "up";
  const others = frame.nodes.filter((x) => x.program === n.program).length - 1;
  const code = editor(`program ${n.program}`, programs[n.program] ?? "");
  return [
    title(`Node ${n.id}`),
    card("Details",
      h("dl", {},
        h("dt", {}, "status"), h("dd", {}, { up: "running", down: "down", crashed: "crashed by its own code" }[n.status]),
        h("dt", {}, "address"), h("dd", {}, n.ip),
        h("dt", {}, "packets"), (refs.traffic = h("dd")),
        h("dt", {}, "state"), (refs.state = h("dd")))),
    card("Control", h("div", { className: "buttons" },
      up && h("button", { onclick: () => change("kill", { node: n.id }) }, "Crash"),
      h("button", { onclick: () => change("restart", { node: n.id }) }, up ? "Crash and restart" : "Restart"),
      h("button", { className: "danger", onclick: () => change("partition", { side: [n.id] }) }, "Isolate"))),
    logSection("Log", (l) => l.node === n.id),
    card(`Code (${n.program.split("/").at(-1)})`, code,
      h("div", { className: "row" }, h("button", {
        onclick: () => { change("setProgram", { program: n.program, source: code.value }); delete drafts[`program ${n.program}`]; },
      }, others ? `Run this on all ${others + 1} nodes that share it` : "Run this code"))),
  ];
}

const INTERCEPT = `// Runs for every packet entering this link.
// Return false to drop it, { delay: ms } to hold it back,
// or { data } to rewrite it.
function intercept(pkt) {
  if (pkt.text().includes("yes")) return { delay: 200 };
}`;

function linkPanel() {
  const l = link(selection.id);
  if (!l) return null;
  const slider = (name, key, max, unit, scale = 1, step = 1) => {
    const text = (v) => (key === "bandwidth_kbps" && !v ? "unlimited" : `${+Number(v).toFixed(1)} ${unit}`);
    const out = h("output", {}, text(l.props[key] * scale));
    const input = h("input", {
      type: "range", min: 0, step, "aria-label": name,
      oninput: () => (out.textContent = text(input.value)),
      onchange: () => { change("setLink", { link: l.id, props: { [key]: Number(input.value) / scale } }); input.blur(); },
    });
    input.max = Math.max(max, l.props[key] * scale);
    input.value = l.props[key] * scale;
    return h("div", { className: "slider" }, h("span", {}, name), input, out);
  };
  const code = editor(`link ${l.id}`, interceptors[l.id] ?? INTERCEPT);
  const send = (source) => { change("intercept", { link: l.id, source }); if (!source) delete drafts[`link ${l.id}`]; };
  return [
    title(`Link ${linkName(l.id)}`),
    card("Details",
      h("dl", {}, h("dt", {}, "carried"), (refs.carried = h("dd")), h("dt", {}, "lost"), (refs.dropped = h("dd"))),
      h("div", { className: "row" }, h("button", { className: l.up ? "danger" : "", onclick: () => change(l.up ? "cut" : "heal", { link: l.id }) }, l.up ? "Cut this link" : "Heal this link"))),
    card("Conditions",
      slider("Latency", "latency_ms", 300, "ms"), slider("Jitter", "jitter_ms", 300, "ms"),
      slider("Loss", "loss", 100, "%", 100), slider("Duplicates", "duplicate", 100, "%", 100),
      slider("Bandwidth", "bandwidth_kbps", 2000, "kbps", 1, 10)),
    card("Interceptor", code,
      h("div", { className: "row" }, h("button", { onclick: () => send(code.value) }, l.intercepted ? "Update" : "Install"),
        l.intercepted && h("button", { onclick: () => send(null) }, "Remove"))),
  ];
}

const flying = (id) => frame.flights.find((f) => f.id === id);
let viewMode = "utf-8";
const idOf = (ip) => frame.nodes.find((n) => n.ip === ip)?.id;
/** The payload's bytes, as far as the lab sent them. */
const bytesOf = (p) => (p.binary ? p.text.split(" ").filter(Boolean).map((x) => parseInt(x, 16)) : [...new TextEncoder().encode(p.text)]);
function payloadView(p) {
  const bytes = bytesOf(p);
  let text = p.text;
  if (viewMode === "hex") text = bytes.map((b) => b.toString(16).padStart(2, "0")).join(" ");
  if (viewMode === "binary") text = bytes.map((b) => b.toString(2).padStart(8, "0")).join(" ");
  return bytes.length < p.size ? `${text}\n… first ${count(bytes.length)} of ${count(p.size)} bytes` : text;
}
/** Moves the progress bar without rebuilding the panel. */
function progress() {
  const p = refs.packet;
  if (!p || !refs.bar) return;
  const now = Math.min(Math.max(clock(), p.t0), p.t1);
  const k = p.t1 > p.t0 ? (now - p.t0) / (p.t1 - p.t0) : 1;
  refs.bar.style.width = `${(p.lost ? 1 : k) * 100}%`;
  refs.elapsed.textContent = p.lost ? `lost: ${p.lost}` : `elapsed ${ms(now - p.t0, 2)} (${Math.round(k * 100)}%)`;
}

function packetPanel() {
  const p = flying(selection.id) ?? hops.get(selection.id);
  if (!p) return null;
  const inFlight = !!flying(selection.id);
  refs.inFlight = inFlight;
  refs.packet = p;
  const chain = story(p);
  const from = idOf(p.src), to = idOf(p.dst);
  const step = (hop) => h("li", {}, h("time", {}, (hop.t0 / 1000).toFixed(1)),
    h("span", {}, h("b", {}, `${hop.from} → ${hop.to}`), ` ${hop.label}${hop.lost ? ` (${hop.lost})` : ""}`));

  const dump = h("pre", { className: "dump" }, payloadView(p));
  const mode = h("select", { "aria-label": "Payload view", onchange: () => { viewMode = mode.value; dump.textContent = payloadView(p); mode.blur(); } },
    ["utf-8", "hex", "binary"].map((v) => h("option", { value: v }, v)));
  mode.value = viewMode;

  const rewrite = inFlight && !p.binary && editor(`packet ${p.id}`, p.text, "short");
  const sender = h("select", { "aria-label": "Sender" }, frame.nodes.map((n) => h("option", { value: n.id }, `${n.id}  ${n.ip}`)));
  sender.value = drafts[`sender ${p.id}`] ?? from;
  sender.onchange = () => { drafts[`sender ${p.id}`] = sender.value; sender.blur(); };
  const resend = editor(`resend ${p.id}`, p.text, "short");

  return [
    title("Packet"),
    card("Details", h("dl", {},
      h("dt", {}, "src"), h("dd", {}, `${p.src}  ${from ?? ""}`),
      h("dt", {}, "dst"), h("dd", {}, `${p.dst}  ${to ?? ""}`),
      h("dt", {}, "hop"), h("dd", {}, `${p.from} → ${p.to}`),
      h("dt", {}, "port"), h("dd", {}, p.icmp ? "ICMP" : p.port),
      h("dt", {}, "color"), h("dd", {}, h("span", { className: "swatch", style: `background:${packetColor(p)}` }), packetColor(p)),
      h("dt", {}, "note"), h("dd", {}, p.label || "(empty)"))),
    card("Progress",
      h("div", { className: "track" }, (refs.bar = h("i", { className: p.lost ? "lost" : "" }))),
      h("div", { className: "note" },
        h("div", {}, `sent t=${timecode(p.t0)}`),
        !p.lost && h("div", {}, `${inFlight ? "arrives" : "arrived"} t=${timecode(p.t1)}`),
        !p.lost && h("div", {}, `transit ${ms(p.t1 - p.t0, 2)}`),
        (refs.elapsed = h("div")))),
    card("Binary analysis",
      h("dl", {},
        h("dt", {}, "bytes"), h("dd", {}, count(p.size)),
        h("dt", {}, "bits"), h("dd", {}, count(p.size * 8)),
        h("dt", {}, "ones"), h("dd", {}, count(p.ones)),
        h("dt", {}, "zeros"), h("dd", {}, count(p.size * 8 - p.ones))),
      h("label", { className: "field" }, "view", mode), dump),
    inFlight && card("In the air",
      rewrite,
      h("div", { className: "row" },
        h("button", { className: "danger", onclick: () => change("dropPacket", { flight: p.id }) }, "Drop it"),
        rewrite && h("button", { onclick: () => { change("editPacket", { flight: p.id, text: rewrite.value }); delete drafts[`packet ${p.id}`]; } }, "Rewrite it")),
      frame.playing && h("p", {}, "Pause first to catch it before it lands.")),
    from && to && card("Route control",
      h("div", { className: "note" }, `${p.src} → ${p.dst}`),
      h("div", { className: "buttons" },
        h("button", { onclick: () => change("block", { from, to, both: false }) }, "Block this route →"),
        h("button", { onclick: () => change("block", { from, to, both: true }) }, "Block both ways ⇄"),
        h("button", { className: "danger", onclick: () => change("partition", { side: [from] }) }, "Isolate sender"),
        h("button", { className: "danger", onclick: () => change("partition", { side: [to] }) }, "Isolate receiver"))),
    to && !p.icmp && !p.binary && p.size <= bytesOf(p).length && card("Resend modified",
      h("p", {}, "Sends one packet to the same destination, in the name of whichever node you pick."),
      h("label", { className: "stack" }, "Sender", sender),
      h("label", { className: "stack" }, "Contents", resend),
      h("div", { className: "row" }, h("button", {
        className: "primary",
        onclick: () => change("inject", { from: sender.value, to, port: p.port, text: resend.value }),
      }, "Send packet"))),
    card("What led to it", h("ol", { className: "log steps" }, chain.before.slice(-12).map(step))),
    chain.after.length > 0 && card("What it caused", h("ol", { className: "log steps" }, chain.after.slice(0, 20).map(step))),
  ];
}

function groupPanel() {
  const ids = selection.ids.filter(node);
  if (!ids.length) return null;
  return [
    title(ids.join(", ")),
    h("p", { className: "note" }, "Shift-click nodes to add or remove them."),
    h("div", { className: "row" },
      h("button", { className: "danger", onclick: () => change("partition", { side: ids }) }, "Cut off from the rest"),
      ids.length === 2 && h("button", { onclick: () => change("addLink", { a: ids[0], b: ids[1] }) }, "Link them")),
  ];
}

function addPanel() {
  let i = 1;
  while (node(`new${i}`)) i++;
  const name = h("input", { type: "text", value: `new${i}` });
  const program = h("select", {}, Object.keys(programs).map((p) => h("option", { value: p }, p.split("/").at(-1))));
  const peers = frame.nodes.map((n) => [n.id, h("input", { type: "checkbox" })]);
  return [
    title("Add node"),
    h("form", {
      className: "stack",
      onsubmit: (e) => {
        e.preventDefault();
        const id = name.value.trim();
        change("addNode", { id, x: selection.x, y: selection.y, program: program.value, links: peers.filter(([, c]) => c.checked).map(([p]) => p) });
        document.activeElement.blur();
        select(null);
      },
    },
      h("label", { className: "field" }, "Name", name), h("label", { className: "field" }, "Program", program),
      h("h3", {}, "Link to"), h("div", { className: "checks" }, peers.map(([id, c]) => h("label", { className: "check" }, c, id))),
      h("div", { className: "row" }, h("button", {}, "Add node"))),
  ];
}

function foundPanel() {
  if (!found) return null;
  const effort = `${count(found.trials)} runs and ${count(found.simulated)} simulated seconds in ${found.seconds.toFixed(1)} seconds.`;
  const f = found.found;
  if (!f) return [
    title("Nothing broke"), h("p", {}, effort),
    h("p", {}, info.scenario.checked
      ? "Every run used different random faults. Hunting again tries a fresh set."
      : "This scenario has no check.js, so a hunt can only notice crashes and failed asserts."),
  ];
  const watch = (us) => {
    dismissed = "";
    ask({ do: "openRepro" });
    if (us != null) ask({ do: "seek", us });
  };
  const knot = (us, text, cls = "") => h("li", { className: cls },
    h("button", { onclick: () => watch(us), title: "Show this moment" }, h("span", {}, text), h("time", {}, ms(us))));
  return [
    title("Found a bug"),
    card(f.faults.length ? "To make it happen" : "It happens with no faults at all",
      h("ol", { className: "thread" }, f.faults.map((c) => knot(c.at_us, describe(c))), knot(f.violation.t, f.violation.text, "end"))),
    h("div", { className: "row" }, h("button", { className: "primary", onclick: () => watch() }, "Watch it happen")),
    h("p", {}, "Choose any step to see the network at that moment, or drag the timeline to see why."),
    h("p", {}, `${f.before > 3 ? `The run that first failed had ${f.before} faults. This is the simplest version found. ` : ""}${effort}`),
    logSection("Log", () => true),
  ];
}

function live(newLogs = []) {
  if (refs.log && newLogs.length) {
    const atEnd = refs.log.scrollHeight - refs.log.scrollTop - refs.log.clientHeight < 30;
    refs.log.append(...newLogs.filter(refs.logFilter).map(logLine));
    while (refs.log.childElementCount > 400) refs.log.firstChild.remove();
    if (atEnd) refs.log.scrollTop = 1e9;
  }
  for (const [id, r] of (!selection && refs.roster) || []) {
    const x = node(id);
    if (!x) continue;
    const down = x.status !== "up", role = x.state?.role;
    r.dot.style.background = down ? "#3a4150" : nodeColor(x);
    r.row.className = down ? "down" : role ?? "";
    r.state.textContent = down ? x.status : stateText(x);
  }
  const n = selection?.kind === "node" && node(selection.id);
  if (n && refs.state) {
    refs.traffic.textContent = `${count(n.sent)} sent, ${count(n.received)} received`;
    refs.state.textContent = n.state ? Object.entries(n.state).map(([k, v]) => `${k}: ${typeof v === "string" ? v : JSON.stringify(v)}`).join(", ") : "nothing published";
  }
  const l = selection?.kind === "link" && link(selection.id);
  if (l && refs.carried) {
    refs.carried.textContent = `${count(l.carried)} packets`;
    refs.dropped.textContent = `${count(l.dropped)} packets`;
  }
  if (selection?.kind === "packet") {
    if (refs.inFlight && !flying(selection.id)) inspect();
    else progress();
  }
}

/** Follows cause and effect through the history we know. */
function story(p) {
  const all = [...hops.values(), ...frame.flights];
  const byPacket = new Map(), causedBy = new Map();
  for (const hop of all) {
    (byPacket.get(hop.packet) ?? byPacket.set(hop.packet, []).get(hop.packet)).push(hop);
    if (hop.cause != null) (causedBy.get(hop.cause) ?? causedBy.set(hop.cause, new Set()).get(hop.cause)).add(hop.packet);
  }
  const packets = new Set([p.packet]);
  const before = [];
  for (let id = p.packet; id != null; ) {
    const list = byPacket.get(id);
    if (!list) break;
    before.unshift(...list);
    packets.add(id);
    id = list[0].cause;
  }
  const after = [];
  const queue = [...(causedBy.get(p.packet) ?? [])];
  while (queue.length && after.length < 400) {
    const id = queue.shift();
    if (packets.has(id)) continue;
    packets.add(id);
    after.push(...(byPacket.get(id) ?? []));
    queue.push(...(causedBy.get(id) ?? []));
  }
  return { before, after, packets };
}

// --- canvases --------------------------------------------------------------

function fit(canvas) {
  const { clientWidth: w, clientHeight: hh } = canvas;
  const dpr = devicePixelRatio || 1;
  if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(hh * dpr)) {
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(hh * dpr);
  }
  const c = canvas.getContext("2d");
  c.setTransform(dpr, 0, 0, dpr, 0, 0);
  c.clearRect(0, 0, w, hh);
  return [c, w, hh];
}
const pointer = (e, canvas) => {
  const r = canvas.getBoundingClientRect();
  return { x: e.clientX - r.left, y: e.clientY - r.top };
};

// --- the web ---------------------------------------------------------------

const web = $("web");
const PAD = 60, ROOF = 60;
let threads = []; // link geometry from the last draw, for hit tests

function place(n, w, hh) {
  const p = moved.get(n.id) ?? n;
  const b = bounds(w, hh);
  return { x: b.x + p.x * b.w, y: b.y + p.y * b.h };
}
/** Where nodes may sit: the full height, but never stretched too wide. */
function bounds(w, hh) {
  const b = { y: ROOF, h: hh - ROOF - PAD };
  b.w = Math.min(w - 2 * Math.min(PAD, w * 0.14), b.h * 2.1);
  b.x = (w - b.w) / 2;
  return b;
}
function unplace(p) {
  const b = bounds(web.clientWidth, web.clientHeight);
  const unit = (v) => Math.min(1, Math.max(0, v));
  return { x: unit((p.x - b.x) / b.w), y: unit((p.y - b.y) / b.h) };
}
const along = (t, k) => ({ x: t.a.x + (t.b.x - t.a.x) * k, y: t.a.y + (t.b.y - t.a.y) * k });

function segment(c, a, b, color, width, alpha = 1) {
  c.globalAlpha = alpha; c.strokeStyle = color; c.lineWidth = width;
  c.beginPath(); c.moveTo(a.x, a.y); c.lineTo(b.x, b.y); c.stroke();
  c.globalAlpha = 1;
}
function disc(c, p, r, color) {
  c.fillStyle = color; c.beginPath(); c.arc(p.x, p.y, r, 0, 7); c.fill();
}

function drawWeb(now, chain) {
  const [c, w, hh] = fit(web);
  const at = new Map(frame.nodes.map((n) => [n.id, place(n, w, hh)]));
  const time = performance.now();
  threads = frame.links.map((l) => ({ l, a: at.get(l.a), b: at.get(l.b) }));
  const byLink = new Map(threads.map((t) => [t.l.id, t]));
  const threadOf = (f) => byLink.get(f.from < f.to ? `${f.from}~${f.to}` : `${f.to}~${f.from}`);
  const live = frame.flights.filter((f) => f.t1 >= now && threadOf(f));

  for (const t of threads) {
    if (selection?.kind === "link" && selection.id === t.l.id) segment(c, t.a, t.b, COLOR.accent, 8, 0.4);
    // A link glows for a moment after traffic crosses it, then fades back.
    const since = (time - (pluck.get(t.l.id) ?? -1e9)) / 1000;
    if (t.l.up) segment(c, t.a, t.b, since < 1 ? COLOR.accent : COLOR.silk, 1.2, since < 1 ? 0.28 + 0.2 * (1 - since) : 0.28);
    else { c.setLineDash([3, 7]); segment(c, t.a, t.b, COLOR.broken, 1.4, 0.8); c.setLineDash([]); }
    if (t.l.intercepted) {
      const m = along(t, 0.5);
      c.fillStyle = COLOR.ink; c.beginPath();
      c.moveTo(m.x, m.y - 6); c.lineTo(m.x + 6, m.y); c.lineTo(m.x, m.y + 6); c.lineTo(m.x - 6, m.y); c.fill();
    }
  }
  for (const f of live) {
    const t = threadOf(f);
    segment(c, t.a, t.b, chain?.packets.has(f.packet) ? COLOR.gold : packetColor(f), 1.6, 0.45);
  }
  // Blocked routes are between endpoints, which need not be neighbors.
  c.font = `12px ${FONT}`; c.textAlign = "center";
  for (const [from, to] of frame.blocked) {
    const a = at.get(from), b = at.get(to);
    c.setLineDash([1, 5]); segment(c, a, b, COLOR.broken, 2, 0.7); c.setLineDash([]);
    c.fillStyle = COLOR.broken; c.fillText("✕", a.x + (b.x - a.x) * 0.6, a.y + (b.y - a.y) * 0.6 + 4);
  }

  const small = frame.nodes.length > 9;
  const r = small ? 16 : 22;
  for (const n of frame.nodes) {
    const p = at.get(n.id);
    const chosen = (selection?.kind === "node" && selection.id === n.id) || (selection?.kind === "group" && selection.ids.includes(n.id));
    const up = n.status === "up";
    if (chosen) { c.strokeStyle = "#fff"; c.lineWidth = 2; c.beginPath(); c.arc(p.x, p.y, r + 5, 0, 7); c.stroke(); }
    disc(c, p, r, up ? nodeColor(n) : "#3a4150");
    c.textAlign = "center";
    const say = (text, y, font, color) => {
      c.font = font; c.lineJoin = "round"; c.lineWidth = 3; c.strokeStyle = "#090d16b0"; c.strokeText(text, p.x, y);
      c.fillStyle = color; c.fillText(text, p.x, y);
    };
    say(n.id, p.y + 1, `700 ${small ? 11 : 13}px ${FONT}`, "#fff");
    say(n.ip, p.y + (small ? 12 : 14), `${small ? 9 : 10}px ${FONT}`, "#e8ecf4");
    if (small && !chosen && up) continue;
    const state = up ? stateText(n) : n.status;
    say(state.slice(0, 34), p.y + r + 15, `11px ${FONT}`, up ? COLOR.dim : COLOR.broken);
  }

  dots = [];
  const labels = live.length <= 16 && w > 600;
  for (const f of live) {
    const t = threadOf(f);
    let k = Math.min(1, Math.max(0, (now - f.t0) / (f.t1 - f.t0)));
    if (t.l.a !== f.from) k = 1 - k;
    const p = along(t, k);
    dots.push({ ...p, id: f.id });
    const color = chain?.packets.has(f.packet) ? COLOR.gold : packetColor(f);
    const chosen = selection?.kind === "packet" && selection.id === f.id;
    disc(c, p, chosen ? 11 : 7, chosen ? "#fff" : color);
    disc(c, p, chosen ? 9 : 5, COLOR.night);
    disc(c, p, chosen ? 5 : 3, color);
    if (chosen || (labels && k > 0.12 && k < 0.88)) {
      c.font = `11px ${FONT}`; c.textAlign = "left"; c.fillStyle = color; c.fillText(f.label, p.x + 10, p.y - 7);
    }
  }
}
let dots = [];

function hitWeb({ x, y }) {
  const near = (p, r) => Math.hypot(p.x - x, p.y - y) < r;
  const w = web.clientWidth, hh = web.clientHeight;
  const n = frame.nodes.find((n) => near(place(n, w, hh), 22));
  if (n) return { kind: "node", id: n.id };
  const d = dots.find((d) => near(d, 12));
  if (d) return { kind: "packet", id: d.id };
  for (const t of threads) for (let k = 0.05; k < 1; k += 0.02) if (near(along(t, k), 9)) return { kind: "link", id: t.l.id };
  return null;
}
let grab = null;
web.onpointerdown = (e) => {
  if (!frame) return;
  const p = pointer(e, web);
  const hit = hitWeb(p);
  if (hit?.kind === "node" && e.shiftKey) {
    const had = selection?.kind === "group" ? selection.ids : selection?.kind === "node" ? [selection.id] : [];
    const ids = had.includes(hit.id) ? had.filter((i) => i !== hit.id) : [...had, hit.id];
    return select(ids.length ? { kind: "group", ids } : null);
  }
  document.activeElement?.blur();
  select(hit);
  if (hit?.kind === "node") { grab = hit.id; web.setPointerCapture(e.pointerId); }
};
web.onpointermove = (e) => {
  if (!frame) return;
  const p = pointer(e, web);
  if (grab) {
    moved.set(grab, unplace(p));
  } else web.style.cursor = hitWeb(p) ? "pointer" : "default";
};
web.onpointerup = web.onpointercancel = () => (grab = null);
web.ondblclick = (e) => {
  const p = pointer(e, web);
  if (!hitWeb(p)) select({ kind: "add", ...unplace(p) });
};

// --- the timeline ----------------------------------------------------------

const strands = $("strands");
const GUTTER = 84, TOP = 22, BOTTOM = 22;
const view = { start: 0, span: 700_000 };
let seeking = false; // waiting for the lab to finish a rewind
let scrub = null; // time under the pointer while dragging
let wanted = null;

const timeX = (t, w) => GUTTER + ((t - view.start) / view.span) * (w - GUTTER - 14);
const xTime = (x, w) => view.start + ((x - GUTTER) / (w - GUTTER - 14)) * view.span;

function drawStrands(now, chain) {
  const [c, w, hh] = fit(strands);
  if (frame.playing && !scrub) view.start = Math.max(0, now - view.span * 0.85);
  else if (scrub == null && !seeking && (now < view.start || now > view.start + view.span)) view.start = Math.max(0, now - view.span / 2);
  const end = view.start + view.span;
  const lanes = new Map(frame.nodes.map((n, i) => [n.id, TOP + ((i + 0.5) * (hh - TOP - BOTTOM)) / frame.nodes.length]));
  const x = (t) => timeX(t, w);

  // Time marks.
  const rough = view.span / 8;
  const mag = 10 ** Math.floor(Math.log10(rough));
  const tick = [1, 2, 5, 10].map((k) => k * mag).find((k) => k >= rough);
  c.font = `12px ${FONT}`; c.textAlign = "center";
  for (let t = Math.ceil(view.start / tick) * tick; t < end; t += tick) {
    c.fillStyle = COLOR.dim;
    c.fillText(tick >= 1000 ? `${count(t / 1000)} ms` : `${(t / 1000).toFixed(3)} ms`, x(t), hh - 6);
    c.fillStyle = COLOR.line; c.globalAlpha = 0.45; c.fillRect(x(t), TOP, 1, hh - TOP - BOTTOM); c.globalAlpha = 1;
  }
  // Threads, solid as far as time has run.
  c.textAlign = "right";
  for (const [id, y] of lanes) {
    const n = node(id);
    c.fillStyle = n.status === "up" ? COLOR.ink : COLOR.broken;
    c.font = `${selection?.id === id ? "700" : "400"} ${frame.nodes.length > 10 ? 12 : 14}px ${FONT}`;
    c.fillText(id, GUTTER - 10, y + 4);
    c.fillStyle = COLOR.line; c.fillRect(GUTTER, y, Math.max(0, Math.min(x(now), w - 14) - GUTTER), 1);
  }
  c.save();
  c.beginPath(); c.rect(GUTTER, 0, w - GUTTER - 14, hh); c.clip();

  strandHits = [];
  const paint = (hop, going) => {
    if (hop.t1 < view.start || hop.t0 > end) return;
    const y0 = lanes.get(hop.from), y1 = lanes.get(hop.to);
    if (y0 == null || y1 == null) return;
    const hot = chain?.packets.has(hop.packet);
    const future = hop.t0 > now;
    // Where it stops: the far lane, where it was lost, or wherever it is now.
    let k = hop.lost ? (hop.t1 > hop.t0 ? 0.55 : 0.1) : 1;
    if (going) k = Math.min(1, (now - hop.t0) / (hop.t1 - hop.t0));
    const a = { x: x(hop.t0), y: y0 }, b = { x: x(hop.t0 + (hop.t1 - hop.t0) * k), y: y0 + (y1 - y0) * k };
    strandHits.push({ a, b, hop });
    c.globalAlpha = future ? 0.22 : chain && !hot ? 0.25 : 1;
    c.strokeStyle = hot ? COLOR.gold : hop.lost ? COLOR.broken : hop.icmp ? COLOR.icmp : COLOR.dew;
    c.lineWidth = hot ? 3 : 1.3;
    c.beginPath(); c.moveTo(a.x, a.y); c.lineTo(b.x, b.y); c.stroke();
    if (hop.lost) {
      c.lineWidth = 1.6; c.strokeStyle = COLOR.broken;
      c.beginPath(); c.moveTo(b.x - 3, b.y - 3); c.lineTo(b.x + 3, b.y + 3); c.moveTo(b.x + 3, b.y - 3); c.lineTo(b.x - 3, b.y + 3); c.stroke();
    } else if (!going) { c.fillStyle = c.strokeStyle; c.beginPath(); c.arc(b.x, b.y, hot ? 3.5 : 2.4, 0, 7); c.fill(); }
  };
  const airborne = new Set(frame.flights.map((f) => f.id));
  for (const hop of hops.values()) if (!airborne.has(hop.id)) paint(hop, false);
  for (const f of frame.flights) paint(f, true);
  c.globalAlpha = 1;

  // What was done to the network, and what broke.
  c.textAlign = "left"; c.font = `12px ${FONT}`;
  let clear = -1e9;
  for (const m of changes) {
    if (m.at_us < view.start || m.at_us > end) continue;
    const at = x(m.at_us), text = describe(m), y = lanes.get(m.node);
    c.globalAlpha = m.at_us > now ? 0.4 : 1;
    c.fillStyle = COLOR.ink;
    c.fillRect(at, TOP - 8, 1.5, hh - TOP - BOTTOM + 8);
    if (y != null) { c.beginPath(); c.arc(at + 0.75, y, 5, 0, 7); c.fillStyle = m.op === "kill" ? COLOR.broken : COLOR.ink; c.fill(); }
    if (at > clear) { c.fillStyle = COLOR.ink; c.fillText(text, at + 4, 11); clear = at + c.measureText(text).width + 12; }
  }
  c.globalAlpha = 1;
  for (const v of broken.values()) {
    if (v.t < view.start || v.t > end) continue;
    c.fillStyle = COLOR.broken; c.globalAlpha = v.t > now ? 0.5 : 1;
    c.fillRect(x(v.t) - 1, 0, 3, hh - BOTTOM);
  }
  c.globalAlpha = 1;
  const head = scrub ?? now;
  c.fillStyle = COLOR.gold; c.fillRect(x(head) - 1, 5, 2, hh - BOTTOM - 1);
  c.beginPath(); c.arc(x(head), 7, 6, 0, 7); c.fill();
  c.restore();

  if (hovered && !scrub) {
    const { hop } = hovered.hit;
    const text = `${hop.from} to ${hop.to}: ${hop.label}${hop.lost ? `, ${hop.lost}` : ""}`;
    c.font = `13px ${FONT}`;
    const tw = c.measureText(text).width + 16;
    const tx = Math.min(hovered.x + 12, w - tw - 4), ty = Math.max(2, hovered.y - 30);
    c.fillStyle = COLOR.ink; c.beginPath(); c.roundRect(tx, ty, tw, 24, 6); c.fill();
    c.fillStyle = COLOR.night; c.textAlign = "left"; c.fillText(text, tx + 8, ty + 17);
  }
}

let strandHits = [], hovered = null, press = null;
function hitStrand(p) {
  let best = null, dist = 6;
  for (const s of strandHits) {
    const dx = s.b.x - s.a.x, dy = s.b.y - s.a.y;
    const k = Math.min(1, Math.max(0, ((p.x - s.a.x) * dx + (p.y - s.a.y) * dy) / (dx * dx + dy * dy || 1)));
    const d = Math.hypot(s.a.x + k * dx - p.x, s.a.y + k * dy - p.y);
    if (d < dist) { dist = d; best = s; }
  }
  return best;
}
const clampTime = (t) => Math.round(Math.min(frame.end, Math.max(0, t)));
/** Asks for a moment in time, one request at a time while dragging. */
function seek(t) {
  wanted = clampTime(t);
}
setInterval(() => {
  if (wanted == null || seeking || !frame) return;
  if (wanted !== frame.t) { seeking = true; ask({ do: "seek", us: wanted }); }
  wanted = null;
}, 30);

strands.onpointerdown = (e) => {
  if (!frame) return;
  strands.setPointerCapture(e.pointerId);
  const p = pointer(e, strands);
  press = { ...p, hit: hitStrand(p) };
};
strands.onpointermove = (e) => {
  if (!frame) return;
  const p = pointer(e, strands);
  if (press && (scrub != null || Math.abs(p.x - press.x) > 4)) {
    if (scrub == null && frame.playing) play(false);
    scrub = clampTime(xTime(p.x, strands.clientWidth));
    seek(scrub);
  } else {
    const hit = hitStrand(p);
    hovered = hit && { hit, ...p };
    strands.style.cursor = hit ? "pointer" : "";
  }
};
strands.onpointerup = (e) => {
  if (!press) return;
  if (scrub == null) {
    if (press.hit) select({ kind: "packet", id: press.hit.hop.id });
    else if (press.x > GUTTER) seek(xTime(press.x, strands.clientWidth));
    else {
      const n = frame.nodes[Math.floor(((pointer(e, strands).y - TOP) / (strands.clientHeight - TOP - BOTTOM)) * frame.nodes.length)];
      if (n) select({ kind: "node", id: n.id });
    }
  }
  press = scrub = null;
};
strands.onpointercancel = () => (press = scrub = null);
strands.onpointerleave = () => (hovered = null);
strands.addEventListener("wheel", (e) => {
  if (!frame) return;
  e.preventDefault();
  const w = strands.clientWidth;
  if (Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
    view.start = Math.max(0, view.start + (e.deltaX / w) * view.span);
    return;
  }
  const at = xTime(Math.max(GUTTER, pointer(e, strands).x), w);
  const span = Math.min(60_000_000, Math.max(2_000, view.span * Math.exp(e.deltaY * 0.0015)));
  view.start = Math.max(0, at - ((at - view.start) * span) / view.span);
  view.span = span;
}, { passive: false });

document.addEventListener("keydown", (e) => {
  if (!frame || e.ctrlKey || e.metaKey || e.altKey || e.target.matches("input, textarea, select, button, a")) return;
  const move = (e.shiftKey ? 100_000 : 10_000) * ({ ArrowLeft: -1, ArrowRight: 1 }[e.key] ?? 0);
  if (move) seek((wanted ?? frame.t) + move);
  else if (e.key === " ") play();
  else if (e.key === ".") ask({ do: "step" });
  else if (e.key === "Escape") select(null);
  else return;
  e.preventDefault();
});

// --- drawing loop ----------------------------------------------------------

let chainKey = "", chainNow = null;
function draw() {
  if (frame) {
    const now = clock();
    // Following a packet's story is costly, so only redo it when history grew.
    const key = selection?.kind === "packet" ? `${selection.id} ${hops.size} ${frame.flights.length}` : "";
    if (key !== chainKey) {
      chainKey = key;
      const p = key && (flying(selection.id) ?? hops.get(selection.id));
      chainNow = p ? story(p) : null;
    }
    drawWeb(now, chainNow);
    if (!$("strands").closest(".folded")) drawStrands(now, chainNow);
  }
  requestAnimationFrame(draw);
}
$("fold").onclick = () => {
  const folded = $("fold").closest(".time").classList.toggle("folded");
  $("fold").textContent = folded ? "Show timeline" : "Hide timeline";
  $("fold").setAttribute("aria-expanded", !folded);
};
connect();
draw();
