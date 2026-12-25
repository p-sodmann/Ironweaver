//! `remove_nodes` / `remove_edges` must leave the same graph as single
//! removals in the same order, down to adjacency order and slot reuse.
use ironweaver_core::{EdgeId, EdgeIx, Graph, NodeIx};
use rand::{rngs::StdRng, RngExt, SeedableRng};

type G = Graph<usize, usize>;
type Edges = Vec<(EdgeIx, EdgeId, NodeIx, NodeIx, Option<String>, usize)>;
type Nodes = Vec<(NodeIx, String, Vec<EdgeIx>, Vec<EdgeIx>, usize)>;

fn contents(g: &G) -> (Nodes, Edges) {
    let nodes = g
        .nodes()
        .map(|(ix, n)| (ix, n.id().to_owned(), n.out_edges().to_vec(), n.in_edges().to_vec(), n.data))
        .collect();
    let edges = g
        .edges()
        .map(|(ix, e)| (ix, e.id(), e.source(), e.target(), g.edge_type_name(ix).map(str::to_owned), e.data))
        .collect();
    (nodes, edges)
}

fn same(batch: &G, single: &G) {
    assert_eq!(contents(batch), contents(single));
    assert_eq!(batch.edge_count(), single.edge_count());
    assert_eq!(batch.labels().collect::<Vec<_>>(), single.labels().collect::<Vec<_>>());
    assert_eq!(batch.edge_types().collect::<Vec<_>>(), single.edge_types().collect::<Vec<_>>());
    assert_eq!(batch.nodes_with_label("L"), single.nodes_with_label("L"));
}

/// Two graphs built the same way (few nodes: long lists, loops, parallels).
fn pair(seed: u64, nodes: usize, edges: usize) -> (G, G) {
    let build = || {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut g = Graph::new();
        let ixs: Vec<_> = (0..nodes).map(|i| g.add_node(i.to_string(), i).unwrap()).collect();
        for &ix in ixs.iter().step_by(2) {
            g.add_label(ix, "L").unwrap();
        }
        for i in 0..edges {
            let (a, b) = (ixs[rng.random_range(0..nodes)], ixs[rng.random_range(0..nodes)]);
            let ty = [None, Some("x"), Some("y")][rng.random_range(0..3)];
            g.insert_edge(a, b, None, ty, i).unwrap();
        }
        g
    };
    (build(), build())
}

/// New nodes and edges land in the same freed slots.
fn refill(g: &mut G) {
    let a = g.add_node("new-a", 0).unwrap();
    let b = g.add_node("new-b", 0).unwrap();
    for i in 0..50 {
        g.add_edge(a, b, i).unwrap();
    }
}

#[test]
fn batches_match_single_removals() {
    let mut rng = StdRng::seed_from_u64(7);
    for seed in 0..40 {
        let (n, m) = [(5, 2000), (12, 300), (60, 200)][seed as usize % 3];
        let (mut batch, mut single) = pair(seed, n, m);

        let all: Vec<EdgeIx> = batch.edges().map(|(e, _)| e).collect();
        // With repeats
        let doomed: Vec<EdgeIx> = (0..m / 2).map(|_| all[rng.random_range(0..m)]).collect();
        let removed: Vec<_> = batch.remove_edges(doomed.iter().copied()).iter().map(|e| e.id()).collect();
        let expected: Vec<_> = doomed.iter().filter_map(|&e| single.remove_edge(e)).map(|e| e.id()).collect();
        assert_eq!(removed, expected);
        same(&batch, &single);

        let all: Vec<NodeIx> = batch.node_indices().collect();
        let doomed: Vec<NodeIx> = (0..n / 3).map(|_| all[rng.random_range(0..n)]).collect();
        let before = batch.edge_count();
        let (nodes, edges) = batch.remove_nodes(doomed.iter().copied());
        assert_eq!(nodes, doomed.iter().filter_map(|&ix| single.remove_node(ix)).collect::<Vec<_>>());
        assert_eq!(edges.len(), before - single.edge_count());
        same(&batch, &single);

        refill(&mut batch);
        refill(&mut single);
        same(&batch, &single);
    }
}

#[test]
fn everything_and_nothing() {
    let (mut g, _) = pair(1, 10, 100);
    let before = contents(&g);
    assert!(g.remove_edges([]).is_empty());
    assert!(g.remove_nodes([]).0.is_empty());
    assert_eq!(contents(&g), before);
    let all: Vec<_> = g.node_indices().collect();
    let (nodes, edges) = g.remove_nodes(all.iter().copied());
    assert_eq!((nodes.len(), edges.len(), g.node_count(), g.edge_count()), (10, 100, 0, 0));
    // Stale handles are skipped
    assert!(g.remove_nodes(all).0.is_empty());
}
