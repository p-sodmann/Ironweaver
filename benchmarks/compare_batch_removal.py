"""Compare Vertex.remove_nodes / remove_edges with loops of single removals.

- random: 20,000 nodes with 100,000 random edges; 5,000 nodes or 20,000
  edges are removed.
- hub: 20,000 edges into (and out of) one node; half of them are removed,
  by edge or by removing the other end.

Every run works on a fresh graph (building it is not timed) and both ways
must leave the same graph. Run against an optimized build:
python benchmarks/compare_batch_removal.py
Outputs JSON; alternates which way runs first."""
import json
import random
import statistics
import sys
import time

from ironweaver import Vertex

rng = random.Random(1)
N, HUB = 20_000, 20_000
RANDOM_EDGES = [(str(rng.randrange(N)), str(rng.randrange(N))) for _ in range(5 * N)]
LEAVES = [str(i) for i in range(HUB)]


def random_graph():
    g = Vertex()
    g.add_nodes([str(i) for i in range(N)])
    g.add_edges(RANDOM_EDGES)
    return g


def hub_graph():
    g = Vertex()
    g.add_nodes(["hub", *LEAVES])
    g.add_edges([(leaf, "hub") for leaf in LEAVES])
    g.add_edges([("hub", leaf) for leaf in LEAVES])
    return g


def nodes_loop(g, ids):
    for id in ids:
        g.remove_node(id)
    return len(ids)


def edges_loop(g, pairs):
    return sum(g.remove_edge(a, b) for a, b in pairs)


half = rng.sample(LEAVES, HUB // 2)
CASES = {
    "random/nodes": (random_graph, nodes_loop, Vertex.remove_nodes, rng.sample([str(i) for i in range(N)], 5000)),
    "random/edges": (random_graph, edges_loop, Vertex.remove_edges, rng.sample(RANDOM_EDGES, 20_000)),
    "hub/nodes": (hub_graph, nodes_loop, Vertex.remove_nodes, half),
    "hub/edges in": (hub_graph, edges_loop, Vertex.remove_edges, [(leaf, "hub") for leaf in half]),
    "hub/edges out": (hub_graph, edges_loop, Vertex.remove_edges, [("hub", leaf) for leaf in half]),
}


def run(build, remove, items):
    g = build()
    start = time.perf_counter()
    removed = remove(g, items)
    elapsed = time.perf_counter() - start
    return elapsed, (removed, g.keys(), [[e.id for e in n.edges] for n in g])


results = {"python": sys.version, "measurements": []}
for name, (build, loop, batch, items) in CASES.items():
    times = [[], []]
    for repeat in range(5):
        left = [None, None]
        for which in ([0, 1] if repeat % 2 == 0 else [1, 0]):
            elapsed, left[which] = run(build, [loop, batch][which], items)
            times[which].append(elapsed)
        assert left[0] == left[1]
    a, b = [statistics.median(t) * 1e3 for t in times]
    results["measurements"].append(
        {"case": name, "items": len(items), "loop_ms": a, "batch_ms": b, "speedup": a / b})
print(json.dumps(results, indent=2))
