"""Node.incident_edges: one-hop edges filtered by type in Rust."""
import random

import pytest

from ironweaver import Vertex


def reference(node, types=None, direction="out"):
    """The same query with explicit Python filtering."""
    edges = [] if direction == "in" else list(node.edges)
    if direction != "out":
        edges += [e for e in node.inverse_edges if direction == "in" or e.from_node != node]
    return [e for e in edges if types is None or e.type in types]


@pytest.fixture
def graph():
    g = Vertex()
    g.add_nodes(["a", "b", "c", "isolated"])
    g.add_edge("a", "b", {"type": "found_in", "page": 1})
    g.add_edge("a", "b", {"type": "found_in", "page": 2})
    g.add_edge("a", "c", {"type": "lists"})
    g.add_edge("a", "c", {"page": 3})  # untyped
    g.add_edge("a", "a", {"type": "found_in", "page": 4})
    g.add_edge("c", "a", {"type": "found_in", "page": 5})
    g.add_edge("b", "a")  # untyped
    return g


def pages(edges):
    return [e.attr_get("page") for e in edges]


def test_directions(graph):
    a = graph["a"]
    assert pages(a.incident_edges(types=["found_in"])) == [1, 2, 4]
    assert pages(a.incident_edges(types=["found_in"], direction="out")) == [1, 2, 4]
    assert pages(a.incident_edges(types=["found_in"], direction="in")) == [4, 5]
    # outgoing first, the self-loop once
    assert pages(a.incident_edges(types=["found_in"], direction="both")) == [1, 2, 4, 5]
    assert graph["isolated"].incident_edges(direction="both") == []


def test_parallel_edges_are_the_original_edges(graph):
    first, second = graph["b"].incident_edges("found_in", direction="in")
    assert first != second and first.id != second.id
    assert graph.get_edge(first.id) == first
    first.attr_set("page", 10)
    assert pages(graph["a"].incident_edges("found_in")) == [10, 2, 4]


def test_omitted_and_empty_types(graph):
    a = graph["a"]
    assert a.incident_edges() == a.edges
    assert a.incident_edges(None, direction="in") == a.inverse_edges
    assert len(a.incident_edges(direction="both")) == 7
    for direction in ["out", "in", "both"]:
        assert a.incident_edges([], direction=direction) == []
        assert a.incident_edges(["unknown"], direction=direction) == []


def test_untyped_edges(graph):
    a = graph["a"]
    assert None in [e.type for e in a.incident_edges()]
    every_type = ["found_in", "lists"]
    assert [e.type for e in a.incident_edges(every_type)] == ["found_in", "found_in", "lists", "found_in"]
    edge = a.incident_edges("lists")[0]
    edge.type = None
    assert a.incident_edges("lists") == []
    edge.attr_set("type", "cites")
    assert a.incident_edges("cites") == [edge]


def test_types_argument(graph):
    a = graph["a"]
    assert a.incident_edges("lists") == a.incident_edges(["lists"]) == a.incident_edges(("lists", "lists"))
    assert a.incident_edges(["unknown", "lists"]) == a.incident_edges("lists")
    for bad in [1, [1], [None]]:
        with pytest.raises(TypeError):
            a.incident_edges(bad)
    with pytest.raises(ValueError, match="direction"):
        a.incident_edges(direction="sideways")


def test_removed_node(graph):
    a = graph["a"]
    graph.remove_node("a")
    for types in [None, [], "found_in"]:
        with pytest.raises(RuntimeError, match="removed"):
            a.incident_edges(types)


@pytest.mark.parametrize("seed", range(5))
def test_matches_python_filtering(seed):
    rng = random.Random(seed)
    g = Vertex()
    ids = [str(i) for i in range(8)]
    g.add_nodes(ids)
    for _ in range(80):
        g.add_edge(rng.choice(ids), rng.choice(ids), type=rng.choice(["x", "y", "z", None]))
    for id in rng.sample(ids, 2):
        g.remove_node(id)
    for node in g:
        for direction in ["out", "in", "both"]:
            for types in [None, [], ["x"], ["x", "z"], ["x", "y", "z"], ["missing"]]:
                assert node.incident_edges(types, direction=direction) == reference(node, types, direction)
