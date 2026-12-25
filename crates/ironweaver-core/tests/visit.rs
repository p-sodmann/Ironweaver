//! `bfs_visit_limited` / `dfs_visit_limited`: separate rules for following
//! edges, listing nodes and following a node's edges.
use std::collections::{HashSet, VecDeque};

use ironweaver_core::traversal::{bfs_limited, bfs_visit_limited, dfs_limited, dfs_visit_limited, Visit};
use ironweaver_core::{Budget, Direction, Edge, EdgeIx, Graph, GraphError, Node, NodeIx};
use rand::{rngs::StdRng, RngExt, SeedableRng};

type G = Graph<Visit, bool>;

fn edge_ok(_: EdgeIx, e: &Edge<bool>) -> Result<bool, GraphError> {
    Ok(e.data)
}

fn rule(_: NodeIx, n: &Node<Visit>) -> Result<Visit, GraphError> {
    Ok(n.data)
}

fn steps(g: &G, ix: NodeIx, direction: Direction) -> Vec<NodeIx> {
    g.neighbors(ix, direction).filter(|&(e, _)| g.edge(e).unwrap().data).map(|(_, n)| n).collect()
}

fn reference_bfs(g: &G, start: NodeIx, depth: usize, direction: Direction) -> Vec<NodeIx> {
    let (mut seen, mut queue, mut out) = (HashSet::from([start]), VecDeque::from([(start, 0)]), Vec::new());
    // Emitted on discovery, which for a queue is the same order
    while let Some((ix, d)) = queue.pop_front() {
        let visit = g.node(ix).unwrap().data;
        if visit.emit {
            out.push(ix);
        }
        if visit.expand && d < depth {
            for n in steps(g, ix, direction) {
                if seen.insert(n) {
                    queue.push_back((n, d + 1));
                }
            }
        }
    }
    out
}

fn reference_dfs(
    g: &G,
    ix: NodeIx,
    depth: usize,
    direction: Direction,
    seen: &mut HashSet<NodeIx>,
    out: &mut Vec<NodeIx>,
) {
    if !seen.insert(ix) {
        return;
    }
    let visit = g.node(ix).unwrap().data;
    if visit.emit {
        out.push(ix);
    }
    if visit.expand && depth > 0 {
        for n in steps(g, ix, direction) {
            reference_dfs(g, n, depth - 1, direction, seen, out);
        }
    }
}

#[test]
fn match_reference_traversals() {
    let mut rng = StdRng::seed_from_u64(3);
    for round in 0..40 {
        let mut g = G::new();
        let nodes: Vec<_> = (0..20)
            .map(|i| {
                let visit = Visit { emit: rng.random_bool(0.5), expand: round % 4 == 0 || rng.random_bool(0.8) };
                g.add_node(i.to_string(), visit).unwrap()
            })
            .collect();
        for _ in 0..[20, 40, 90][round % 3] {
            let (a, b) = (nodes[rng.random_range(0..20)], nodes[rng.random_range(0..20)]);
            g.add_edge(a, b, rng.random_bool(0.8)).unwrap();
        }
        for direction in [Direction::Out, Direction::In, Direction::Both] {
            for depth in [None, Some(0), Some(1), Some(3)] {
                let max = depth.unwrap_or(usize::MAX);
                for &start in &nodes {
                    let b = bfs_visit_limited(&g, start, depth, direction, Budget::UNLIMITED, edge_ok, rule).unwrap();
                    assert_eq!(b.value, reference_bfs(&g, start, max, direction));
                    let d = dfs_visit_limited(&g, start, depth, direction, Budget::UNLIMITED, edge_ok, rule).unwrap();
                    let mut expected = Vec::new();
                    reference_dfs(&g, start, max, direction, &mut HashSet::new(), &mut expected);
                    assert_eq!(d.value, expected);

                    // Without rules: the plain traversals
                    let all = |_: NodeIx, _: &Node<Visit>| Ok::<_, GraphError>(Visit::ALL);
                    assert_eq!(
                        bfs_visit_limited(&g, start, depth, direction, Budget::UNLIMITED, edge_ok, all).unwrap(),
                        bfs_limited(&g, start, depth, direction, Budget::UNLIMITED, edge_ok).unwrap()
                    );
                    assert_eq!(
                        dfs_visit_limited(&g, start, depth, direction, Budget::UNLIMITED, edge_ok, all).unwrap(),
                        dfs_limited(&g, start, depth, direction, Budget::UNLIMITED, edge_ok).unwrap()
                    );
                }
            }
        }
    }
}

#[test]
fn budgets_count_listed_nodes_and_errors_pass_through() {
    let mut g = G::new();
    let hidden = Visit { emit: false, expand: true };
    let nodes: Vec<_> =
        (0..10).map(|i| g.add_node(i.to_string(), if i % 2 == 0 { Visit::ALL } else { hidden }).unwrap()).collect();
    for w in nodes.windows(2) {
        g.add_edge(w[0], w[1], true).unwrap();
    }
    let budget = Budget::default().max_results(2).truncate();
    let expected = [nodes[0], nodes[2]];
    let b = bfs_visit_limited(&g, nodes[0], None, Direction::Out, budget, edge_ok, rule).unwrap();
    assert!(b.truncated && b.value == expected);
    let d = dfs_visit_limited(&g, nodes[0], None, Direction::Out, budget, edge_ok, rule).unwrap();
    assert!(d.truncated && d.value == expected);

    let fail = |_: NodeIx, _: &Node<Visit>| Err::<Visit, _>(GraphError::Stale);
    let unlimited = Budget::UNLIMITED;
    assert_eq!(bfs_visit_limited(&g, nodes[0], None, Direction::Out, unlimited, edge_ok, fail), Err(GraphError::Stale));
    assert_eq!(dfs_visit_limited(&g, nodes[0], None, Direction::Out, unlimited, edge_ok, fail), Err(GraphError::Stale));
}
