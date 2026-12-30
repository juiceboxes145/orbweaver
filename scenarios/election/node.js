// Raft-style leader election.
//
// Each term may have at most one leader. A node wins a term by collecting votes
// from a majority, and every node may vote only once per term.

const { persistVote } = node.config;
const quorum = Math.floor((node.peers.length + 1) / 2) + 1;

let role = "follower";
let term = node.storage.get("term") ?? 0;
let votedFor = node.storage.get("votedFor") ?? null;
let votes = new Set();
let deadline = 0;

const show = () => node.publish({ role, term });
const resetDeadline = () => { deadline = node.now() + 200 + node.random() * 100; };
const broadcast = (msg) => { for (const p of node.peers) node.send(p.id, { ...msg, term }); };

function save() {
  node.storage.set("term", term);
  // Forgetting this is a classic mistake: after a crash the node no longer
  // knows that it already voted, and may vote again in the same term.
  if (persistVote) node.storage.set("votedFor", votedFor);
}

function enterTerm(t) {
  term = t;
  role = "follower";
  votedFor = null;
  save();
}

function campaign() {
  term += 1;
  role = "candidate";
  votedFor = node.id;
  votes = new Set([node.id]);
  save();
  resetDeadline();
  node.log(`standing for election in term ${term}`);
  broadcast({ type: "vote?" });
  show();
}

setInterval(() => {
  if (role === "leader") broadcast({ type: "heartbeat" });
}, 50);

setInterval(() => {
  if (role !== "leader" && node.now() >= deadline) campaign();
}, 10);

resetDeadline();
show();

for await (const pkt of node) {
  const msg = pkt.json();
  if (msg.term > term) enterTerm(msg.term);

  if (msg.type === "vote?") {
    const granted = msg.term === term && (votedFor === null || votedFor === pkt.from);
    if (granted) {
      votedFor = pkt.from;
      save();
      resetDeadline();
    }
    node.send(pkt.from, { type: granted ? "yes" : "no", term });
  } else if (msg.type === "yes" && role === "candidate" && msg.term === term) {
    votes.add(pkt.from);
    if (votes.size >= quorum) {
      role = "leader";
      node.log(`leading term ${term} with votes from ${[...votes].join(", ")}`);
      broadcast({ type: "heartbeat" });
    }
  } else if (msg.type === "heartbeat" && msg.term === term) {
    if (role === "candidate") role = "follower";
    resetDeadline();
  }
  show();
}
