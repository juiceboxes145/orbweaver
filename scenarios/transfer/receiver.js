// Accepts chunks out of order, delivers them in order, acknowledges everything.
let base = 0;
let delivered = "";
const buffer = new Map();
node.publish({ count: 0, tail: "" });

for await (const pkt of node) {
  const { seq, body, window, space } = pkt.json();
  node.send(pkt.from, { type: `ack ${seq}`, seq });
  for (let n = base; n < base + window; n++) {
    if (n % space === seq && !buffer.has(n)) buffer.set(n, body);
  }
  while (buffer.has(base)) {
    delivered += buffer.get(base);
    buffer.delete(base++);
  }
  node.publish({ count: base, tail: delivered.slice(-12) });
}
