"""Compare Vertex.ancestors for many targets with independent searches.

The graph is layered: every node depends on three nodes of the layer below,
so the reverse trees of the targets (the bottom layer) overlap heavily.
Each method runs in its own process, which reports its median time and how
much its peak memory grew during the first call.

Run against an optimized build: python benchmarks/compare_ancestors.py"""
import json
import random
import resource
import statistics
import subprocess
import sys
import time

from ironweaver import Vertex

LAYERS, WIDTH = 10, 1000


def build():
    rng = random.Random(1)
    g = Vertex()
    g.add_nodes([f"{layer}.{i}" for layer in range(LAYERS) for i in range(WIDTH)])
    g.add_edges([(f"{layer}.{i}", f"{layer - 1}.{j}")
                 for layer in range(1, LAYERS) for i in range(WIDTH) for j in rng.sample(range(WIDTH), 3)])
    return g


def together(g, targets):
    return g.ancestors(targets)


def one_by_one(g, targets):
    return {t: g.ancestors([t])[t] for t in targets}


def expand_each(g, targets):
    # A Vertex per target, as before Vertex.ancestors
    return {t: [id for id in g.filter(id=t).expand(g, depth=LAYERS, direction="in").keys() if id != t]
            for t in targets}


def python_bfs(g, targets):
    out = {}
    for t in targets:
        seen, queue = {t}, [t]
        for id in queue:
            for e in g[id].inverse_edges:
                source = e.from_node.id
                if source not in seen:
                    seen.add(source)
                    queue.append(source)
        out[t] = queue[1:]
    return out


METHODS = {f.__name__: f for f in [together, one_by_one, expand_each, python_bfs]}


def peak_bytes():
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return peak if sys.platform == "darwin" else peak * 1024


def measure(name, count):
    g = build()
    targets = [f"0.{i}" for i in range(count)]
    method = METHODS[name]
    before, start = peak_bytes(), time.perf_counter()
    result = method(g, targets)
    times = [time.perf_counter() - start]
    grown = peak_bytes() - before
    while len(times) < 5 and sum(times) < 2:
        start = time.perf_counter()
        method(g, targets)
        times.append(time.perf_counter() - start)
    expected = g.ancestors(targets)
    assert {t: sorted(ids) for t, ids in result.items()} == {t: sorted(ids) for t, ids in expected.items()}
    return {"method": name, "targets": count, "ancestors": sum(map(len, expected.values())),
            "ms": statistics.median(times) * 1e3, "runs": len(times), "peak_growth_mb": grown / 1e6}


if __name__ == "__main__":
    if len(sys.argv) == 3:
        print(json.dumps(measure(sys.argv[1], int(sys.argv[2]))))
    else:
        rows = [json.loads(subprocess.check_output([sys.executable, __file__, name, str(count)]))
                for count in [1, 64, 256] for name in METHODS]
        print(json.dumps({"python": sys.version, "nodes": LAYERS * WIDTH, "measurements": rows}, indent=2))
