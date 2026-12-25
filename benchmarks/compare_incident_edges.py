"""Compare Node.incident_edges with filtering node.edges / inverse_edges in Python.

A hub node has `degree` edges each way, of which ten have the
wanted type. Run against an optimized build:
python benchmarks/compare_incident_edges.py
Outputs JSON; alternates baseline/candidate order and checks equal results."""
import json
import statistics
import sys
import timeit

from ironweaver import Vertex

MATCHES = 10
results = {'python': sys.version, 'matches': MATCHES, 'measurements': []}
for degree in [10, 1000, 100_000]:
    g = Vertex()
    ids = [str(i) for i in range(degree)]
    g.add_nodes(['hub', *ids])
    for i, id in enumerate(ids):
        ty = 'found_in' if i % (degree // MATCHES) == 0 else 'other'
        g.add_edge('hub', id, type=ty)
        g.add_edge(id, 'hub', type=ty)
    hub = g['hub']
    checks = {
        'out/attr': (lambda: [e for e in hub.edges if e.attr.get('type') == 'found_in'],
                     lambda: hub.incident_edges('found_in')),
        'out/type': (lambda: [e for e in hub.edges if e.type == 'found_in'],
                     lambda: hub.incident_edges('found_in')),
        'in/type': (lambda: [e for e in hub.inverse_edges if e.type == 'found_in'],
                    lambda: hub.incident_edges('found_in', direction='in')),
        'out/all': (lambda: hub.edges, lambda: hub.incident_edges()),
    }
    number = max(1, 20_000 // degree)
    for name, (before, after) in checks.items():
        assert before() == after()
        samples = [[], []]
        for repeat in range(7):
            for which in ([0, 1] if repeat % 2 == 0 else [1, 0]):
                samples[which].append(timeit.timeit([before, after][which], number=number) / number)
        a, b = [statistics.median(sample) for sample in samples]
        results['measurements'].append(
            {'query': name, 'degree': degree, 'before_us': a * 1e6, 'after_us': b * 1e6, 'speedup': a / b})
print(json.dumps(results, indent=2))
