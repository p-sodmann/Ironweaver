use std::cell::Cell;
use std::collections::{HashMap, VecDeque};

use ironweaver_core::traversal::reach_each;
use ironweaver_core::{cancel, Direction, Edge, EdgeIx, Graph, GraphError, NodeIx};

/// One BFS per seed: reached nodes by (distance, handle), the seed excluded.
fn independent(g: &Graph<bool, bool>, seed: NodeIx, depth: Option<usize>, direction: Direction) -> Vec<NodeIx> {
    let mut distance = HashMap::from([(seed, 0)]);
    let mut queue = VecDeque::from([seed]);
    while let Some(u) = queue.pop_front() {
        if depth.is_some_and(|max| distance[&u] >= max) {
            continue;
        }
        for (e, v) in g.neighbors(u, direction) {
            if g.edge(e).unwrap().data && !distance.contains_key(&v) {
                distance.insert(v, distance[&u] + 1);
                queue.push_back(v);
            }
        }
    }
    let mut found: Vec<_> = distance.into_iter().filter(|&(n, _)| n != seed && g.node(n).unwrap().data).collect();
    found.sort_by_key(|&(n, d)| (d, n));
    found.into_iter().map(|(n, _)| n).collect()
}

#[test]
fn matches_independent_searches_across_batches() {
    let mut seed = 99_u64;
    let mut random = move |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) as usize % n
    };
    for edges in [60, 150, 400] {
        let mut g = Graph::new();
        let mut nodes: Vec<_> = (0..150).map(|i| g.add_node(i.to_string(), i % 3 != 0).unwrap()).collect();
        g.remove_node(nodes[3]).unwrap();
        nodes[3] = g.add_node("replacement", true).unwrap();
        for _ in 0..edges {
            let (a, b) = (nodes[random(nodes.len())], nodes[random(nodes.len())]);
            g.add_edge(a, b, random(4) != 0).unwrap();
        }
        // More than two batches of 64, with a repeated seed
        let mut seeds = nodes.clone();
        seeds.push(nodes[0]);
        for direction in [Direction::Out, Direction::In, Direction::Both] {
            for depth in [None, Some(0), Some(1), Some(3)] {
                let found = reach_each(&g, &seeds, depth, direction, |_, e| Ok::<_, GraphError>(e.data), |_, n| n.data)
                    .unwrap();
                assert_eq!(found.len(), seeds.len());
                for (&s, found) in seeds.iter().zip(found) {
                    assert_eq!(found, independent(&g, s, depth, direction));
                }
            }
        }
    }
}

#[test]
fn shared_branches_are_examined_once() {
    let mut g = Graph::new();
    let hub = g.add_node("hub", ()).unwrap();
    let seeds: Vec<_> = (0..64).map(|i| g.add_node(format!("s{i}"), ()).unwrap()).collect();
    for &s in &seeds {
        g.add_edge(hub, s, ()).unwrap();
    }
    for i in 0..100 {
        let a = g.add_node(format!("a{i}"), ()).unwrap();
        g.add_edge(a, hub, ()).unwrap();
    }
    let asked = Cell::new(0);
    let count = |_: EdgeIx, _: &Edge<()>| {
        asked.set(asked.get() + 1);
        Ok::<_, GraphError>(true)
    };
    let found = reach_each(&g, &seeds, None, Direction::In, count, |_, _| true).unwrap();
    assert!(found.iter().all(|f| f.len() == 101));
    assert_eq!(asked.get(), 64 + 100);
}

#[test]
fn stale_seeds_errors_and_cancellation() {
    let mut g = Graph::new();
    let a = g.add_node("a", ()).unwrap();
    let b = g.add_node("b", ()).unwrap();
    let gone = g.add_node("gone", ()).unwrap();
    g.add_edge(a, b, ()).unwrap();
    g.remove_node(gone).unwrap();
    let all = |_: EdgeIx, _: &Edge<()>| Ok::<_, GraphError>(true);
    assert_eq!(reach_each(&g, &[gone, b], None, Direction::In, all, |_, _| true), Ok(vec![vec![], vec![a]]));
    assert_eq!(reach_each(&g, &[], None, Direction::In, all, |_, _| true), Ok(vec![]));
    let fail = |_: EdgeIx, _: &Edge<()>| Err::<bool, _>(GraphError::Stale);
    assert_eq!(reach_each(&g, &[b], None, Direction::In, fail, |_, _| true), Err(GraphError::Stale));

    let token = cancel::Token::new();
    let cancelling = |_: EdgeIx, _: &Edge<()>| {
        token.cancel();
        Ok::<_, GraphError>(true)
    };
    let out = cancel::run(&token, || reach_each(&g, &[b], None, Direction::In, cancelling, |_, _| true));
    assert_eq!(out, Err(GraphError::Interrupted));
}
