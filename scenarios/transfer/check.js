// The receiver must deliver exactly the stream that was sent.
const letters = "abcdefghijklmnopqrstuvwxyz";

function check(nodes) {
  const r = nodes.receiver;
  if (!r) return;
  for (let i = 0; i < r.tail.length; i++) {
    const n = r.count - r.tail.length + i;
    const want = letters[n % 26];
    if (r.tail[i] !== want) return `Corrupt stream: chunk ${n} should be "${want}" but "${r.tail[i]}" was delivered`;
  }
}
