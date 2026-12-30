// Routers need no code of their own: the simulated network forwards packets
// for them. This one just reports that it is up.
node.log(`router ${node.id} connects ${node.neighbors.join(" and ")}`);
