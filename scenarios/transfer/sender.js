// Reliable transfer over a lossy path, using selective repeat.
//
// Sequence numbers wrap around after SEQ_SPACE. If an old packet can still be
// travelling when its number comes round again, the receiver takes it for new
// data. Eight numbers are far too few. (The textbook rule, WINDOW at most half of
// SEQ_SPACE, is not enough here either: a route change can reorder packets.)
const SEQ_SPACE = 8; // try 65536
const WINDOW = 6;

const RETRY_MS = 150;
let base = 0; // oldest chunk not yet acknowledged
let next = 0;
const acked = new Set();
const sentAt = new Map();

const chunk = (n) => "abcdefghijklmnopqrstuvwxyz"[n % 26];
const transmit = (n) => {
  sentAt.set(n, node.now());
  node.send("receiver", { type: `data ${n % SEQ_SPACE}`, seq: n % SEQ_SPACE, body: chunk(n), window: WINDOW, space: SEQ_SPACE });
};

setInterval(() => {
  while (next < base + WINDOW) transmit(next++);
  for (let n = base; n < next; n++) {
    if (!acked.has(n) && node.now() - sentAt.get(n) > RETRY_MS) transmit(n);
  }
  node.publish({ sent: next, acknowledged: base });
}, 10);

for await (const pkt of node) {
  const { seq } = pkt.json();
  for (let n = base; n < next; n++) if (n % SEQ_SPACE === seq) acked.add(n);
  while (acked.has(base)) base++;
}
