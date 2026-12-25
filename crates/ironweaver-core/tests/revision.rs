//! `Graph::revision` rises with every change and with nothing else.
use ironweaver_core::{Graph, GraphError, Op, Record, Value};

type G = Graph<Record, Record>;
type Change = fn(&mut G);

fn graph() -> G {
    let mut g = G::new();
    let a = g.add_node("a", Record::default()).unwrap();
    let b = g.add_node("b", Record::default()).unwrap();
    g.add_label(a, "L").unwrap();
    g.insert_edge(a, b, None, Some("x"), Record::default()).unwrap();
    g
}

#[test]
fn every_change_counts() {
    let changes: Vec<(&str, Change)> = vec![
        ("add_node", |g| {
            g.add_node("c", Record::default()).unwrap();
        }),
        ("add_edge", |g| {
            let a = g.node_ix("a").unwrap();
            g.add_edge(a, a, Record::default()).unwrap();
        }),
        ("node_mut", |g| drop(g.node_mut(g.node_ix("a").unwrap()).unwrap().data.attr.insert("k".into(), Value::None))),
        ("nodes_mut", |g| g.nodes_mut().for_each(|(_, n)| n.data.attr.clear())),
        ("edge_mut", |g| {
            let e = g.edges().next().unwrap().0;
            g.edge_mut(e).unwrap().data.attr.clear();
        }),
        ("edges_mut", |g| g.edges_mut().for_each(|(_, e)| e.data.attr.clear())),
        ("add_label", |g| assert!(g.add_label(g.node_ix("b").unwrap(), "L").unwrap())),
        ("remove_label", |g| assert!(g.remove_label(g.node_ix("a").unwrap(), "L").unwrap())),
        ("set_edge_type", |g| {
            let e = g.edges().next().unwrap().0;
            g.set_edge_type(e, None).unwrap();
        }),
        ("rename_node", |g| g.rename_node(g.node_ix("a").unwrap(), "z").unwrap()),
        ("remove_node", |g| drop(g.remove_node(g.node_ix("a").unwrap()).unwrap())),
        ("remove_nodes", |g| drop(g.remove_nodes([g.node_ix("a").unwrap()]))),
        ("remove_edge", |g| {
            let e = g.edges().next().unwrap().0;
            g.remove_edge(e).unwrap();
        }),
        ("remove_edges", |g| {
            let e = g.edges().next().unwrap().0;
            assert_eq!(g.remove_edges([e]).len(), 1);
        }),
        ("set_shuffle_seed", |g| g.set_shuffle_seed(Some(1))),
        ("apply", |g| {
            g.apply(Op::SetNodeAttr { id: "a".into(), key: "k".into(), value: Some(Value::from(1)) }).unwrap();
        }),
    ];
    for (name, change) in changes {
        let mut g = graph();
        let before = g.revision();
        change(&mut g);
        assert!(g.revision() > before, "{name}");
    }
}

#[test]
fn nothing_else_counts() {
    let mut g = graph();
    let before = g.revision();
    let (a, b) = (g.node_ix("a").unwrap(), g.node_ix("b").unwrap());
    let e = g.edges().next().unwrap().0;
    assert!(!g.add_label(a, "L").unwrap());
    assert!(!g.remove_label(b, "L").unwrap());
    g.set_edge_type(e, Some("x")).unwrap();
    g.rename_node(a, "a").unwrap();
    assert!(g.rename_node(a, "b").is_err());
    assert!(g.add_node("a", Record::default()).is_err());
    assert!(g.remove_edges([]).is_empty());
    g.remove_nodes([]);
    g.set_shuffle_seed(None);
    g.create_index::<GraphError>(&["k".to_string()]).unwrap();
    g.flush_indexes().unwrap();
    g.count_payloads();
    g.intern("new name");
    assert_eq!(g.revision(), before);
    // A copy has the same contents, so the same revision
    assert_eq!(g.clone().revision(), before);
}
