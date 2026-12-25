"""Reusing a projection across queries versus building it for each one.

A graph of 50,000 nodes and 250,000 edges, half of them of the wanted type; the
selection keeps one label and one edge type, with weights. Measures building
the projection, `is_current`, `refresh` of a current and of a stale one, and a
batch of queries with a projection per batch or one reused after checking it.
Also reports the memory a kept projection retains. Run against an optimized
build: python benchmarks/compare_projection_reuse.py (prints JSON)."""
import json
import random
import statistics
import sys
import time

from ironweaver import Vertex, edge_type, label

rng = random.Random(1)
N, M = 50_000, 250_000
g = Vertex()
g.add_nodes([str(i) for i in range(N)], labels=["Rule"])
g.add_edges([(str(rng.randrange(N)), str(rng.randrange(N))) for _ in range(M)],
            attrs={"w": [rng.random() for _ in range(M)], "type": [rng.choice(["lists", "not"]) for _ in range(M)]})
options = dict(weight="w", node_filter=label("Rule"), edge_filter=edge_type("lists"))
pairs = [(str(rng.randrange(N)), str(rng.randrange(N))) for _ in range(10)]
saved = g.project(**options)


def ms(f, repeats=7, inner=1):
    times = []
    for _ in range(repeats):
        start = time.perf_counter()
        for _ in range(inner):
            f()
        times.append((time.perf_counter() - start) / inner)
    return statistics.median(times) * 1e3


def query(p):
    return p.shortest_paths(pairs, "dijkstra", max_cost=0.5)


def refresh_stale():
    edge.attr_set("w", rng.random())
    return saved.refresh(g)


assert query(saved.refresh(g)) == query(g.project(**options))
result = {
    "python": sys.version, "nodes": N, "edges": M, "projected_edges": saved.edge_count(),
    "build_ms": ms(lambda: g.project(**options)),
    "is_current_ms": ms(lambda: saved.is_current(g), inner=10_000),
    "refresh_current_ms": ms(lambda: saved.refresh(g), inner=10_000),
    "build_and_query_ms": ms(lambda: query(g.project(**options))),
    "refresh_and_query_ms": ms(lambda: query(saved.refresh(g))),
    "retained_mb": saved.memory_usage() / 1e6,
    "graph_structure_mb": g.memory_usage() / 1e6,
}
edge = g["0"].edges[0] if g["0"].edges else next(e for n in g for e in n.edges)
result["refresh_stale_ms"] = ms(refresh_stale)
assert not saved.is_current(g) and query(saved.refresh(g)) == query(g.project(**options))
print(json.dumps(result, indent=2))
