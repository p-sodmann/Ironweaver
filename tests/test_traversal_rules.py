"""bfs / traverse with Expr rules: edge_filter, expand, emit and direction."""
import random
import sys

import pytest

import ironweaver
from ironweaver import Vertex, attr, edge_type, label

METHODS = ["bfs", "traverse"]


def reference(g, start, method, depth=None, follow=lambda e: True, expand=lambda n: True,
              emit=lambda n: True, direction="out"):
    """Plain Python traversal with the documented rules."""
    limit = float("inf") if depth is None else depth
    out, seen = [], {start}

    def children(id):
        node = g[id]
        if direction != "in":
            for e in node.edges:
                if follow(e):
                    yield e.to_node.id
        if direction != "out":
            for e in node.inverse_edges:
                if follow(e) and not (direction == "both" and e.from_node == node):
                    yield e.from_node.id

    def visit(id):
        if emit(g[id]):
            out.append(id)

    def expandable(id, d):
        return d < limit and (id == start or expand(g[id]))

    visit(start)
    if method == "bfs":
        queue = [(start, 0)]
        for id, d in queue:
            if expandable(id, d):
                for child in children(id):
                    if child not in seen:
                        seen.add(child)
                        visit(child)
                        queue.append((child, d + 1))
    else:
        def dfs(id, d):
            if expandable(id, d):
                for child in children(id):
                    if child not in seen:
                        seen.add(child)
                        visit(child)
                        dfs(child, d + 1)
        dfs(start, 0)
    return out


def ids(g, start, method, *args, **kwargs):
    return getattr(g[start], method)(*args, **kwargs).meta["nodelist"]


@pytest.fixture
def rules():
    """root -lists-> group -lists-> r1 -lists-> r2; root -not-> r3."""
    g = Vertex()
    g.add_nodes(["root", "group"])
    g.add_nodes(["r1", "r2", "r3"], labels=["Rule"])
    g.add_edges([("root", "group"), ("group", "r1"), ("r1", "r2")], type="lists")
    g.add_edge("root", "r3", type="not")
    return g


@pytest.mark.parametrize("method", METHODS)
def test_emit_and_expand_are_separate(rules, method):
    follow, rule = edge_type("lists"), label("Rule")
    # r1 is found through group, which is not reported
    assert ids(rules, "root", method, edge_filter=follow, emit=rule) == ["r1", "r2"]
    # r1 is reported, but the search stops there
    assert ids(rules, "root", method, edge_filter=follow, emit=rule, expand=~rule) == ["r1"]
    assert ids(rules, "root", method, edge_filter=follow, expand=~rule) == ["root", "group", "r1"]
    assert ids(rules, "root", method, emit=attr("missing").exists()) == []


@pytest.mark.parametrize("method", METHODS)
def test_start_is_always_expanded(rules, method):
    assert ids(rules, "r1", method, expand=~label("Rule")) == ["r1", "r2"]
    assert ids(rules, "root", method, expand=label("Rule"), emit=~label("Rule")) == ["root", "group"]


@pytest.mark.parametrize("method", METHODS)
def test_result_holds_reported_nodes_and_edges_between_them(rules, method):
    found = getattr(rules["root"], method)(emit=label("Rule"), edge_filter=edge_type("lists"))
    assert sorted(found.keys()) == ["r1", "r2"]
    assert [(e.from_node.id, e.to_node.id) for n in found for e in n.edges] == [("r1", "r2")]
    assert found["r1"].labels == ["Rule"]


@pytest.mark.parametrize("method", METHODS)
def test_cycles_and_converging_paths(method):
    g = Vertex()
    g.add_nodes(["a", "b", "c", "d"])
    g.add_edges([("a", "b"), ("a", "c"), ("b", "d"), ("c", "d"), ("d", "a"), ("d", "d")])
    # d is reached twice, but blocked b does not hide the way through c
    assert sorted(ids(g, "a", method)) == ["a", "b", "c", "d"]
    assert sorted(ids(g, "a", method, expand=attr("missing").exists())) == ["a", "b", "c"]
    g["b"].add_label("Stop")
    assert sorted(ids(g, "a", method, expand=~label("Stop"), emit=~label("Stop"))) == ["a", "c", "d"]


def test_depth_and_revisits():
    """BFS reaches nodes at their shortest distance, DFS on its first path."""
    g = Vertex()
    g.add_nodes(["s", "x", "y", "z"])
    g.add_edges([("s", "x"), ("x", "y"), ("s", "y"), ("y", "z")])
    assert ids(g, "s", "bfs", depth=2) == ["s", "x", "y", "z"]
    # y is first reached through x, at depth 2, and not expanded again
    assert ids(g, "s", "traverse", depth=2) == ["s", "x", "y"]
    # Unreported nodes count towards the depth as well
    assert ids(g, "s", "bfs", depth=1, emit=~label("none")) == ["s", "x", "y"]
    assert ids(g, "s", "traverse", depth=0) == ["s"]


@pytest.mark.parametrize("method", METHODS)
def test_expr_combines_with_other_filters(rules, method):
    rules["root"].edges[0].attr_set("w", 1)
    lists = edge_type("lists")
    assert ids(rules, "root", method, filter=lists) == ids(rules, "root", method, edge_filter=lists)
    assert ids(rules, "root", method, None, {"w": 1}, lists) == ["root", "group"]
    # Callables still work, also together with node rules
    assert ids(rules, "root", method, filter=lambda e: e.type == "lists", emit=label("Rule")) == ["r1", "r2"]
    with pytest.raises(ValueError, match="both"):
        ids(rules, "root", method, filter=lists, edge_filter=lambda e: True)
    with pytest.raises(ValueError, match="both"):
        ids(rules, "root", method, filter=lambda e: True, edge_filter=lists)


def test_bfs_search_takes_an_expr(rules):
    assert rules["root"].bfs_search("r2", edge_filter=edge_type("lists")) == rules["r2"]
    assert rules["root"].bfs_search("r3", filter=edge_type("lists")) is None


@pytest.mark.parametrize("method", METHODS)
def test_bad_arguments(rules, method):
    for option in ["expand", "emit"]:
        for bad in [lambda n: True, {"a": 1}, "Rule"]:
            with pytest.raises(TypeError, match=option):
                ids(rules, "root", method, **{option: bad})
    with pytest.raises(ValueError, match="direction"):
        ids(rules, "root", method, direction="up")


@pytest.mark.parametrize("method", METHODS)
def test_no_python_calls_per_edge(monkeypatch, method):
    def calls(size):
        g = Vertex()
        g.add_nodes([str(i) for i in range(size)], labels=["L"])
        g.add_edges([(str(i), str(i + 1)) for i in range(size - 1)], type="next", attrs={"w": [1.5] * (size - 1)})
        node, made = g["0"], []
        sys.setprofile(lambda frame, event, arg: made.append(event) if event in ("call", "c_call") else None)
        try:
            found = getattr(node, method)(edge_filter=edge_type("next") & (attr("w") > 1),
                                          expand=label("L"), emit=label("L"))
        finally:
            sys.setprofile(None)
        assert len(found) == size
        return len(made)

    def no_view(*args):
        raise AssertionError("Expr rules must not create views")

    monkeypatch.setattr(ironweaver, "EdgeView", no_view)
    monkeypatch.setattr(ironweaver, "NodeView", no_view)
    assert calls(10) == calls(1000)


@pytest.mark.parametrize("method", METHODS)
@pytest.mark.parametrize("seed", range(6))
def test_matches_reference(seed, method):
    rng = random.Random(seed)
    g = Vertex()
    names = [str(i) for i in range(25)]
    for name in names:
        g.add_node(name, {"level": rng.randrange(4)}, labels=rng.sample(["Rule", "Stop"], rng.randint(0, 2)))
    for _ in range(rng.choice([30, 60, 120])):
        g.add_edge(rng.choice(names), rng.choice(names),
                   {"type": rng.choice(["lists", "not"]), "w": rng.randrange(3)})
    for start in names:
        for direction in ["out", "in", "both"]:
            for depth in [None, 0, 1, 3]:
                found = ids(g, start, method, depth, edge_filter=edge_type("lists") | (attr("w") == 0),
                            expand=~label("Stop"), emit=label("Rule") & (attr("level") >= 1), direction=direction)
                assert found == reference(
                    g, start, method, depth,
                    follow=lambda e: e.type == "lists" or e.attr["w"] == 0,
                    expand=lambda n: not n.has_label("Stop"),
                    emit=lambda n: n.has_label("Rule") and n.attr["level"] >= 1,
                    direction=direction)
