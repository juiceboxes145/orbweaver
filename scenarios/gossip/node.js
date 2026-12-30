// Epidemic gossip: whoever learns something new tells its neighbours, and
// everyone compares notes now and then to fill the gaps.
const known = new Map(); // rumour -> version

const show = () => node.publish({ rumours: known.size, newest: [...known.values()].at(-1) ?? 0 });

function learn(name, version, from) {
  if ((known.get(name) ?? 0) >= version) return;
  known.set(name, version);
  for (const n of node.neighbors) if (n !== from) node.send(n, { type: "rumour", name, version });
  show();
}

// Every node occasionally starts a rumour about itself.
(async () => {
  for (let version = 1; ; version++) {
    await node.sleep(500 + node.random() * 9000);
    node.log(`has news, version ${version}`);
    learn(node.id, version, null);
  }
})();

setInterval(() => {
  const n = node.neighbors[Math.floor(node.random() * node.neighbors.length)];
  if (n && known.size) node.send(n, { type: "digest", all: [...known] });
}, 1500);

show();
for await (const pkt of node) {
  const msg = pkt.json();
  if (msg.type === "rumour") learn(msg.name, msg.version, pkt.from);
  else for (const [name, version] of msg.all) learn(name, version, pkt.from);
}
