"""Vertex.remove_nodes / remove_edges against equivalent single removals."""
import json
import random

import pytest

from ironweaver import Vertex


def contents(g):
    data = json.loads(g.save_to_json())
    data.pop("metadata", None)
    return data


def state(g):
    return (
        contents(g),
        {n.id: ([e.id for e in n.edges], [e.id for e in n.inverse_edges]) for n in g},
        g.labels(),
        g.edge_types(),
        [n.id for n in g.nodes_with_label("L")],
        [n.id for n in g.find("group", 1)],
        [n.id for n in g.find_range("group", 1, 2)],
    )


@pytest.fixture
def graph():
    g = Vertex()
    g.create_index("group")
    for i, id in enumerate(["a", "b", "c", "d"]):
        g.add_node(id, {"group": i % 3}, labels=["L"] if i % 2 else None)
    g.add_edge("a", "b", {"type": "cites", "page": 1})
    g.add_edge("a", "b", {"type": "cites", "page": 2})
    g.add_edge("a", "b", {"type": "lists", "page": 1})
    g.add_edge("a", "a", {"type": "cites"})
    g.add_edge("b", "c")
    g.add_edge("c", "d", {"type": "cites"})
    return g


def edges(g):
    return sorted((e.from_node.id, e.to_node.id, e.type, e.attr_get("page")) for n in g for e in n.edges)


def test_remove_nodes_counts_nodes_once_and_not_edges(graph):
    # a and b share three edges, a has a self-loop, "a" is repeated
    assert graph.remove_nodes(["a", "b", "a"]) == 2
    assert graph.keys() == ["c", "d"]
    assert edges(graph) == [("c", "d", "cites", None)]
    assert graph["c"].inverse_edges == []
    assert graph.labels() == {"L": 1} and graph.edge_types() == {"cites": 1}
    assert graph.find("group", 1) == []


def test_remove_edges_selectors(graph):
    assert graph.remove_edges([("a", "b", {"type": "cites", "page": 1})]) == 1
    assert ("a", "b", "cites", 2) in edges(graph) and ("a", "b", "lists", 1) in edges(graph)
    # Overlapping and repeated selectors count each edge once; self-loop too
    assert graph.remove_edges([("a", "b", {"page": 1}), ("a", "b"), ["a", "b", None], ("a", "a"), ("a", "a")]) == 3
    assert edges(graph) == [("b", "c", None, None), ("c", "d", "cites", None)]
    assert graph.edge_types() == {None: 1, "cites": 1}


def test_selector_without_a_match_is_not_an_error(graph):
    assert graph.remove_edges([("b", "a"), ("a", "b", {"type": "other"}), ("a", "b", {"missing": None})]) == 0
    assert graph.remove_edges([]) == graph.remove_nodes([]) == 0


@pytest.mark.parametrize("call", [
    lambda g: g.remove_nodes(["a", "missing"]),
    lambda g: g.remove_nodes(["a", 1]),
    lambda g: g.remove_nodes("ab"),
    lambda g: g.remove_nodes(["a", 1], strict=False),
    lambda g: g.remove_edges([("a", "b"), ("a", "missing")]),
    lambda g: g.remove_edges([("a", "b"), ("missing", "a", {"x": 1})]),
    lambda g: g.remove_edges([("a", "b"), ("a",)]),
    lambda g: g.remove_edges([("a", "b"), ("a", "b", 5)]),
    lambda g: g.remove_edges([("a", "b"), "ab"], strict=False),
    lambda g: g.remove_edges([("a", "b"), ("a", 1)]),
])
def test_bad_requests_change_nothing(graph, call):
    before = state(graph)
    with pytest.raises((KeyError, ValueError, TypeError)):
        call(graph)
    assert state(graph) == before


def test_missing_ids(graph):
    with pytest.raises(KeyError, match="missing"):  # as remove_node
        graph.remove_nodes(["missing"])
    with pytest.raises(ValueError, match="missing"):  # as remove_edge
        graph.remove_edges([("a", "missing")])
    assert graph.remove_edges([("a", "missing"), ("b", "c"), ("missing", "b")], strict=False) == 1
    assert graph.remove_nodes(["missing", "d", "missing"], strict=False) == 1


def test_a_failing_comparison_changes_nothing(graph):
    class Bad:
        def __eq__(self, other):
            raise RuntimeError("no comparison")

    before = state(graph)
    with pytest.raises(RuntimeError, match="no comparison"):
        graph.remove_edges([("b", "c"), ("a", "b", {"page": Bad()})])
    assert state(graph) == before


def test_iterables_that_change_the_graph(graph):
    def ids():
        yield "a"
        graph.remove_node("a")
        yield "b"

    with pytest.raises(KeyError, match="'a'"):
        graph.remove_nodes(ids())
    assert "b" in graph
    assert graph.remove_nodes(id for id in {"b", "c"}) == 2


def test_no_callbacks_and_stale_handles(graph):
    def fail(*args):
        raise AssertionError("removals fire no callbacks")

    for callbacks in [graph.on_node_add_callbacks, graph.on_edge_add_callbacks,
                      graph.on_node_update_callbacks, graph.on_edge_update_callbacks]:
        callbacks.append(fail)
    node, edge = graph["a"], graph["a"].edges[0]
    graph.remove_edges([("a", "b")])
    graph.remove_nodes(["a"])
    for use in [lambda: node.edges, lambda: edge.attr]:
        with pytest.raises(RuntimeError, match="removed"):
            use()


def test_removed_values_may_use_the_graph(graph):
    """__del__ of a removed attribute value runs with the graph usable."""
    seen = []

    class Watcher:
        def __del__(self):
            graph.add_node(f"extra{len(seen)}")
            seen.append(graph.node_count())

    graph.add_node("w", {"value": Watcher()})
    graph.add_edge("w", "c", {"value": Watcher()})
    graph.add_edge("c", "d", {"value": Watcher(), "type": "w"})
    assert graph.remove_edges([("c", "d", {"type": "w"})]) == 1
    assert graph.remove_nodes(["w"]) == 1
    assert seen == [6, 6, 7]


@pytest.mark.parametrize("seed", range(6))
def test_matches_single_removals(seed):
    def build():
        rng = random.Random(seed)
        g = Vertex()
        g.create_index("group")
        ids = [str(i) for i in range(rng.choice([6, 40]))]
        for id in ids:
            g.add_node(id, {"group": rng.randrange(4)}, labels=rng.sample(["L", "M"], rng.randint(0, 2)))
        for _ in range(400):
            attr = {"type": rng.choice(["x", "y"]), "w": rng.randrange(3)}
            g.add_edge(rng.choice(ids), rng.choice(ids), attr if rng.random() < 0.8 else None)
        return g, ids

    (batch, ids), (single, _) = build(), build()
    rng = random.Random(seed + 100)
    selectors = [(rng.choice(ids), rng.choice(ids), rng.choice([None, {"type": "x"}, {"w": 1}, {"type": "y", "w": 2}]))
                 for _ in range(60)]
    assert batch.remove_edges(selectors) == sum(single.remove_edge(*s) for s in selectors)
    assert state(batch) == state(single)
    doomed = rng.sample(ids, len(ids) // 3)
    assert batch.remove_nodes(doomed + doomed[:1]) == len(doomed)
    for id in doomed:
        single.remove_node(id)
    assert state(batch) == state(single)
    for g in [batch, single]:  # freed slots are reused the same way
        g.add_nodes(["new1", "new2"], attrs={"group": [1, 2]})
        g.add_edges([("new1", "new2"), ("new2", "new1")])
    assert state(batch) == state(single)
