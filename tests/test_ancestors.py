"""Vertex.ancestors: reverse reachability that keeps the targets apart."""
import random

import pytest

from ironweaver import Vertex


def reference(g, target, depth=None, types=None, labels=None):
    """One reverse BFS in Python; ids by (distance, graph order)."""
    order = {id: i for i, id in enumerate(g.keys())}
    seen, level, out, d = {target}, [target], [], 0
    while level and (depth is None or d < depth):
        found = {
            e.from_node.id
            for id in level
            for e in g[id].inverse_edges
            if types is None or e.type in types
        } - seen
        level = sorted(found, key=order.__getitem__)
        seen |= found
        out += level
        d += 1
    return [id for id in out if labels is None or set(labels) & set(g[id].labels)]


@pytest.fixture
def graph():
    g = Vertex()
    g.add_nodes(["A", "B", "C", "X", "Y", "alone"])
    for a, b in [("A", "X"), ("B", "X"), ("B", "Y"), ("C", "B")]:
        g.add_edge(a, b, type="uses")
    return g


def test_targets_stay_apart(graph):
    assert graph.ancestors(["X", "Y"]) == {"X": ["A", "B", "C"], "Y": ["B", "C"]}


def test_isolated_duplicate_and_no_targets(graph):
    found = graph.ancestors(["Y", "alone", "Y"])
    assert found == {"Y": ["B", "C"], "alone": []}
    assert list(found) == ["Y", "alone"]
    assert graph.ancestors("Y") == {"Y": ["B", "C"]}
    assert graph.ancestors([]) == {}


def test_depth(graph):
    assert graph.ancestors(["X", "Y"], depth=0) == {"X": [], "Y": []}
    assert graph.ancestors(["X", "Y"], depth=1) == {"X": ["A", "B"], "Y": ["B"]}
    assert graph.ancestors(["X"], depth=2) == graph.ancestors(["X"], depth=None)


def test_cycles_exclude_only_the_target_itself():
    g = Vertex()
    g.add_nodes(["a", "b", "c"])
    for a, b in [("a", "b"), ("b", "c"), ("c", "a"), ("a", "a")]:
        g.add_edge(a, b)
    # Other targets are still reported as ancestors
    assert g.ancestors(["a", "b"]) == {"a": ["c", "b"], "b": ["a", "c"]}


def test_types(graph):
    graph.add_edge("A", "Y", type="not")
    graph.add_edge("alone", "Y")  # untyped
    assert graph.ancestors("Y") == {"Y": ["A", "B", "alone", "C"]}
    assert graph.ancestors("Y", types="uses") == {"Y": ["B", "C"]}
    assert graph.ancestors("Y", types=["uses", "not"]) == {"Y": ["A", "B", "C"]}
    assert graph.ancestors("Y", types=[]) == graph.ancestors("Y", types="unknown") == {"Y": []}


def test_labels_do_not_stop_the_search(graph):
    graph["A"].add_label("Rule")
    graph["C"].add_label("Rule")
    graph["B"].add_label("Group")
    # C is only reachable through B, which is not a Rule
    assert graph.ancestors(["X", "Y"], labels="Rule") == {"X": ["A", "C"], "Y": ["C"]}
    assert graph.ancestors("Y", labels=["Rule", "Group"]) == {"Y": ["B", "C"]}
    assert graph.ancestors("Y", labels=[]) == graph.ancestors("Y", labels="unknown") == {"Y": []}


def test_bad_arguments(graph):
    with pytest.raises(ValueError, match="missing"):
        graph.ancestors(["X", "missing"])
    with pytest.raises(OverflowError):
        graph.ancestors("X", depth=-1)
    for kwargs in [{"types": [1]}, {"labels": 1}]:
        with pytest.raises(TypeError):
            graph.ancestors("X", **kwargs)


@pytest.mark.parametrize("seed", range(6))
def test_matches_independent_searches(seed):
    rng = random.Random(seed)
    g = Vertex()
    ids = [f"n{i}" for i in range(90)]  # more than one batch of 64 targets
    for id in ids:
        g.add_node(id, labels=rng.sample(["Rule", "Group"], rng.randint(0, 2)))
    for _ in range(rng.choice([80, 150, 400])):
        g.add_edge(rng.choice(ids), rng.choice(ids), type=rng.choice(["uses", "not", None]))
    for options in [{}, {"depth": 2}, {"types": ["uses"]}, {"labels": ["Rule"]},
                    {"depth": 3, "types": ["uses", "not"], "labels": ["Group"]}]:
        assert g.ancestors(ids, **options) == {id: reference(g, id, **options) for id in ids}
