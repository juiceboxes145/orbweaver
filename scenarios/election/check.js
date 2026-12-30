// Called whenever any node's published state changes. Return a message to
// report a broken promise.
const leaders = new Map(); // term -> the node that led it

function check(nodes, now) {
  for (const [id, s] of Object.entries(nodes)) {
    if (s.role !== "leader") continue;
    const first = leaders.get(s.term) ?? id;
    leaders.set(s.term, first);
    if (first !== id) return `Two leaders in term ${s.term}: ${first} and ${id}`;
  }
}
