"""Projection.is_current / refresh: reusing a saved selection safely."""
import gc
import random
import weakref

import pytest

from ironweaver import Projection, Vertex, attr, edge_type, label


def build():
    g = Vertex()
    for i, id in enumerate("abcd"):
        g.add_node(id, {"x": i, "y": 0, "on": True, "tags": ["t"]}, labels=["Rule"])
    for a, b, w in [("a", "b", 1.0), ("b", "c", 2.0), ("a", "c", 5.0), ("c", "d", 1.0)]:
        g.add_edge(a, b, {"type": "lists", "w": w})
    return g


OPTIONS = dict(weight="w", node_filter=label("Rule") & (attr("on") == True),  # noqa: E712
               edge_filter=edge_type("lists"), coords=["x", "y"])


def contents(p):
    ids = p.ids()
    pairs = [(s, t) for s in ids for t in ids]
    out = [ids, p.direction, p.weighted, p.coord_dim, p.edge_count(),
           [p.neighbors(i) for i in ids], [p.neighbors(i, "in") for i in ids], p.shortest_paths(pairs, "bfs")]
    if p.weighted:
        out.append(p.shortest_paths(pairs, "dijkstra"))
        if p.coord_dim:
            out.append(p.shortest_paths(pairs, "astar", stats=True))
    return out


CHANGES = {
    "add_node": lambda g: g.add_node("e", {"x": 9, "y": 0, "on": True}, labels=["Rule"]),
    "add_nodes": lambda g: g.add_nodes([("e", {"x": 9, "y": 0, "on": True})], labels=["Rule"]),
    "add_edge": lambda g: g.add_edge("a", "d", {"type": "lists", "w": 0.5}),
    "add_edges": lambda g: g.add_edges([("a", "d")], type="lists", attrs={"w": [0.5]}),
    "remove_node": lambda g: g.remove_node("b"),
    "remove_nodes": lambda g: g.remove_nodes(["b"]),
    "remove_edge": lambda g: g.remove_edge("a", "b"),
    "remove_edges": lambda g: g.remove_edges([("a", "b")]),
    "rename": lambda g: setattr(g["a"], "id", "z"),
    "node attr_set": lambda g: g["b"].attr_set("on", False),
    "node attr": lambda g: setattr(g["b"], "attr", {"x": 1, "y": 0, "on": False, "labels": ["Rule"]}),
    "coordinate": lambda g: g["b"].attr_set("x", 50),
    "attr_list_append": lambda g: g["b"].attr_list_append("tags", "u"),
    "node meta": lambda g: setattr(g["b"], "meta", {"m": 1}),
    "add_label": lambda g: g["b"].add_label("Other"),
    "remove_label": lambda g: g["b"].remove_label("Rule"),
    "labels": lambda g: setattr(g["b"], "labels", []),
    "labels attr_set": lambda g: g["b"].attr_set("labels", []),
    "edge attr_set": lambda g: g["a"].edges[0].attr_set("w", 9.0),
    "edge attr": lambda g: setattr(g["a"].edges[0], "attr", {"type": "lists", "w": 9.0}),
    "edge meta": lambda g: setattr(g["a"].edges[0], "meta", {"m": 1}),
    "edge type": lambda g: setattr(g["a"].edges[0], "type", "not"),
    "edge type attr_set": lambda g: g["a"].edges[0].attr_set("type", "not"),
    "shuffle_seed": lambda g: g.set_shuffle_seed(3),
}


@pytest.mark.parametrize("change", CHANGES)
def test_changes_are_noticed_and_refresh_matches_a_fresh_projection(change):
    g = build()
    p = g.project(**OPTIONS)
    before = contents(p)
    assert p.is_current(g) and p.refresh(g) is p
    CHANGES[change](g)
    assert not p.is_current(g)
    new = p.refresh(g)
    assert new is not p and new.is_current(g) and new.refresh(g) is new
    assert contents(new) == contents(g.project(**OPTIONS))
    # The old projection is still the snapshot it was
    assert contents(p) == before and not p.is_current(g)
    # The options are kept: refreshing works again from the new one
    g.add_node("later", {"x": 3, "y": 3, "on": True}, labels=["Rule"])
    assert contents(new.refresh(g)) == contents(g.project(**OPTIONS))


def test_reading_does_not_make_it_stale(tmp_path):
    g = build()
    p = g.project(**OPTIONS)
    node, edge = g["a"], g["a"].edges[0]
    node.attr["x"] = 100  # a copy
    node.attr_get("x"), edge.attr, node.labels, g.meta, g.labels(), g.edge_types()
    node.bfs(), node.traverse(), g.filter(label("Rule")), g.shortest_path("a", "d", weight="w")
    g.expand(g), g.ancestors("d"), g.random_walks("a", 3, 5), g.match("(a:Rule)-[:lists]->(b)")
    g.create_index("on"), g.find("on", True), g.drop_index("on"), g.clone()
    g.save_to_json(str(tmp_path / "g.json")), g.to_binary(), g.get_metadata(), g.memory_usage(deep=True)
    g.meta["note"] = 1
    g.on_node_add_callbacks.append(print)
    p.shortest_paths([("a", "d")]), g.project()
    # Changes that fail or change nothing
    for fail in [lambda: g.add_node("a"), lambda: g.remove_nodes(["a", "zz"]), lambda: g.add_edge("a", "zz"),
                 lambda: setattr(node, "id", "b"), lambda: edge.attr_set("type", 1)]:
        with pytest.raises(Exception):
            fail()
    node.add_label("Rule"), g.remove_edges([]), g.remove_edge("d", "a")
    assert p.is_current(g)


def test_other_graphs_are_never_current():
    g = build()
    p = g.project(**OPTIONS)
    for other in [g.clone(), g.filter(label("Rule")), Vertex.from_binary(g.to_binary()), build(), Vertex()]:
        assert not p.is_current(other)
        assert contents(p.refresh(other)) == contents(other.project(**OPTIONS))
        assert p.refresh(other).is_current(other) and not p.refresh(other).is_current(g)
    # Nor a clone once both were changed the same way
    c = g.clone()
    pc = c.project(**OPTIONS)
    for v in [g, c]:
        v.add_node("e")
    assert not p.is_current(c) and not pc.is_current(g)


def test_derived_graph_edits_do_not_touch_the_source():
    g = build()
    derived = g.filter(label("Rule"))  # shares attribute dicts until one changes
    p, pd = g.project(**OPTIONS), derived.project(**OPTIONS)
    derived["a"].attr_set("on", False)
    assert p.is_current(g) and not pd.is_current(derived)
    g["b"].attr_set("on", False)
    assert not p.is_current(g)


def test_a_new_graph_does_not_inherit_the_identity():
    g = build()
    p = g.project()
    for _ in range(20):
        del g
        gc.collect()
        g = build()
        assert not p.is_current(g)


def test_projection_does_not_keep_the_graph_alive():
    class Value:
        pass

    g, value = build(), Value()
    g["a"].attr_set("v", value)
    ref = weakref.ref(value)
    p = g.project()
    del g, value
    gc.collect()
    assert ref() is None and len(p) == 4


def test_set_weights():
    g = build()
    p = g.project(**OPTIONS)
    fresh = contents(p)
    p.set_weights([], [])
    with pytest.raises(ValueError):
        p.set_weights([0], [-1.0])
    assert p.is_current(g)
    p.set_weights([0], [7.0])
    # The weights no longer come from the graph; refresh reads them again
    assert not p.is_current(g)
    new = p.refresh(g)
    assert new.is_current(g) and contents(new) == fresh != contents(p)


def test_from_arrays_has_no_source():
    g = build()
    p = Projection.from_arrays(["a"], [], [])
    assert not p.is_current(g)
    with pytest.raises(ValueError, match="Vertex.project"):
        p.refresh(g)


@pytest.mark.parametrize("node_filter, edge_filter", [
    (None, None),
    ({"on": True}, {"type": "lists"}),
    (attr("on") == True, edge_type("lists")),  # noqa: E712
    (lambda n: n.attr("on"), lambda e: e.type == "lists"),
])
@pytest.mark.parametrize("direction", ["out", "in", "both"])
def test_every_filter_kind_is_kept(node_filter, edge_filter, direction):
    g = build()
    options = dict(node_filter=node_filter, edge_filter=edge_filter, direction=direction, default_weight=2.0)
    p = g.project(**options)
    g["b"].attr_set("on", False)
    g["c"].edges[0].type = "not"
    g.add_edge("d", "a", type="lists")
    assert contents(p.refresh(g)) == contents(g.project(**options))


def test_nodes_option_and_caller_changes_to_the_options():
    g = build()
    nodes, wanted = ["a", "b", "c"], {"on": True}
    p = g.project(nodes=nodes, node_filter=wanted)
    nodes.append("d")
    wanted["on"] = False
    g["b"].attr_set("on", False)
    assert p.refresh(g).ids() == ["a", "c"]
    g.remove_node("c")
    with pytest.raises(ValueError, match="'c' not found"):
        p.refresh(g)
    assert g.project(nodes=["a"] * 1000).memory_usage() > g.project(nodes=["a"]).memory_usage()


def test_a_filter_that_changes_attributes_leaves_it_stale():
    g = build()

    def meddling(n):
        n.node.attr_set("on", False)
        return True

    p = g.project(node_filter=meddling)
    assert not p.is_current(g)


def test_attribute_values_changed_in_place_are_not_noticed():
    """Documented limit, as for property indexes."""
    g = build()
    p = g.project()
    g["a"].attr["tags"].append("u")
    assert p.is_current(g)


def test_callable_filters_do_not_leak():
    class Filter:
        projection = None

        def __call__(self, node):
            return True

    g, f = build(), Filter()
    f.projection = g.project(node_filter=f)  # a cycle through the saved filter
    copy = g.project(node_filter=f)
    g.add_node("e")
    copy = copy.refresh(g)
    ref = weakref.ref(f)
    del f, copy
    gc.collect()
    assert ref() is None


def test_random_edits():
    rng = random.Random(5)
    g = Vertex()
    g.add_nodes([str(i) for i in range(30)])
    options = dict(weight="w", node_filter=~label("Hidden"), edge_filter=attr("w") < 8)
    p = g.project(**options)
    for step in range(300):
        ids = g.keys()
        a, b = rng.choice(ids), rng.choice(ids)
        kind = rng.randrange(7)
        changed = True
        if kind <= 2:
            g.add_edge(a, b, {"w": rng.randrange(10)})
        elif kind == 3 and g[a].edges:
            rng.choice(g[a].edges).attr_set("w", rng.randrange(10))
        elif kind == 4:
            changed = g[a].add_label("Hidden") if rng.random() < 0.5 else g[a].remove_label("Hidden")
        elif kind == 5:
            changed = g.remove_edge(a, b) > 0
        elif kind == 6 and len(ids) > 5:
            g.remove_node(a)
            g.add_node(f"n{step}")
        else:
            changed = False
        assert p.is_current(g) is not changed
        p = p.refresh(g)
        fresh = g.project(**options)
        assert (p.ids(), [p.neighbors(i) for i in p.ids()]) == (fresh.ids(), [fresh.neighbors(i) for i in fresh.ids()])
        sources = p.ids()[:3]
        assert p.distances(sources) == fresh.distances(sources)
