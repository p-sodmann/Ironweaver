"""Compare Expr rules in Node.bfs / traverse with a callable edge filter and
with a traversal written in Python.

20,000 nodes with 100,000 random edges, half of them of the wanted type; one
node in ten is reported. The callable can only pick edges, so its result is
filtered by label afterwards. Run against an optimized build:
python benchmarks/compare_traversal_rules.py
Outputs JSON; rotates the order of the methods and checks equal results."""
import json
import random
import statistics
import sys
import time

from ironweaver import Vertex, edge_type, label

rng = random.Random(1)
N = 20_000
g = Vertex()
g.add_nodes([str(i) for i in range(N)])
for i in range(0, N, 10):
    g[str(i)].add_label("Rule")
for ty in ["lists", "not"]:
    g.add_edges([(str(rng.randrange(N)), str(rng.randrange(N))) for _ in range(50_000)], type=ty)
start = g["0"]


def rules(method):
    return getattr(start, method)(edge_filter=edge_type("lists"), emit=label("Rule")).meta["nodelist"]


def callable_filter(method):
    found = getattr(start, method)(filter=lambda e: e.type == "lists").meta["nodelist"]
    return [id for id in found if g[id].has_label("Rule")]


def python(method):
    seen, out = set(), []
    if method == "bfs":
        seen.add(start.id)
        queue = [start]
        for node in queue:
            if node.has_label("Rule"):
                out.append(node.id)
            for e in node.edges:
                if e.type == "lists" and e.to_node.id not in seen:
                    seen.add(e.to_node.id)
                    queue.append(e.to_node)
        return out
    stack = [iter([start])]
    while stack:
        node = next(stack[-1], None)
        if node is None:
            stack.pop()
        elif node.id not in seen:
            seen.add(node.id)
            if node.has_label("Rule"):
                out.append(node.id)
            stack.append(e.to_node for e in node.edges if e.type == "lists")
    return out


results = {"python": sys.version, "measurements": []}
ways = [rules, callable_filter, python]
for method in ["bfs", "traverse"]:
    times = {way.__name__: [] for way in ways}
    for repeat in range(7):
        found = {}
        for way in ways[repeat % 3:] + ways[:repeat % 3]:
            begin = time.perf_counter()
            found[way.__name__] = way(method)
            times[way.__name__].append(time.perf_counter() - begin)
        assert found["rules"] == found["callable_filter"] == found["python"]
    results["measurements"].append({"method": method, "reported": len(found["rules"]),
                                    **{f"{k}_ms": statistics.median(v) * 1e3 for k, v in times.items()}})
print(json.dumps(results, indent=2))
