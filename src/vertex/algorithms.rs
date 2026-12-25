// vertex/algorithms.rs
//
// Python front ends of the core algorithms that return new graphs or walks.

use ironweaver_core::graph::IxMap;
use ironweaver_core::random_walks::{plan, WalkOptions};
use ironweaver_core::traversal;
use ironweaver_core::{Direction, NodeIx, Symbol};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};
use std::collections::HashSet;

use super::query::one_or_many;
use super::subgraph::build_subgraph;
use super::Vertex;
use crate::data::AttrMap;
use crate::errors::{graph_error, Error};
use crate::expr::PyExpr;
use crate::gc_pause::GcPause;
use crate::interrupt;

/// `Vertex.expand`: the source's nodes within `depth` edges of this
/// vertex's nodes (one multi-source BFS over `source`).
pub fn expand(
    vertex: &Vertex,
    py: Python<'_>,
    source: &Vertex,
    depth: Option<usize>,
    direction: Option<&str>,
) -> PyResult<Py<Vertex>> {
    let direction = Direction::parse(direction).map_err(graph_error)?;
    let seeds = vertex.graph.nodes().filter_map(|(_, n)| source.graph.node_ix(n.id()));
    let found = interrupt::polling(py, || traversal::expand(&source.graph, seeds, depth.unwrap_or(1), direction))?;
    build_subgraph(py, source, found, PyDict::new(py).unbind(), false)
}

/// `Vertex.ancestors`: for each target, the ids of the nodes it can be
/// reached from. Each id is one Python string, shared by all the lists.
pub fn ancestors(
    vertex: &Vertex,
    py: Python<'_>,
    targets: &Bound<'_, PyAny>,
    depth: Option<usize>,
    types: Option<&Bound<'_, PyAny>>,
    labels: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyDict>> {
    let g = &vertex.graph;
    let targets = by_ids(vertex, one_or_many(targets)?)?;
    let symbols = |names: Option<&Bound<'_, PyAny>>| -> PyResult<Option<Vec<Symbol>>> {
        let names = names.map(one_or_many).transpose()?;
        Ok(names.map(|names| names.iter().filter_map(|name| g.symbol(name)).collect()))
    };
    let (types, labels) = (symbols(types)?, symbols(labels)?);
    let found = interrupt::polling(py, || {
        traversal::reach_each(
            g,
            &targets,
            depth,
            Direction::In,
            |_, edge| Ok::<_, Error>(types.as_ref().is_none_or(|w| edge.edge_type().is_some_and(|t| w.contains(&t)))),
            |_, node| labels.as_ref().is_none_or(|w| w.iter().any(|&l| node.has_label(l))),
        )
    })??;

    let _gc = GcPause::new(py);
    let mut ids: IxMap<NodeIx, Bound<'_, PyString>> = IxMap::default();
    let mut id = |ix: NodeIx| {
        ids.entry(ix).or_insert_with(|| PyString::new(py, g.node(ix).expect("reached nodes are live").id())).clone()
    };
    let out = PyDict::new(py);
    for (target, reached) in targets.into_iter().zip(found) {
        py.check_signals()?;
        out.set_item(id(target), PyList::new(py, reached.into_iter().map(&mut id))?)?;
    }
    Ok(out.unbind())
}

/// `Vertex.filter(ids=..., id=..., where=Expr, **attr)`: the selected nodes
/// and the edges between them. The result shares `meta` and the callback
/// lists.
pub fn filter(vertex: &Vertex, py: Python<'_>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<Py<Vertex>> {
    let no_criteria = || PyValueError::new_err("Must specify ids, id, where, or attribute filters");
    let mut filters: AttrMap = kwargs.ok_or_else(no_criteria)?.extract()?;

    let keep = if let Some(expr) = filters.remove("where") {
        let expr = expr
            .bind(py)
            .cast::<PyExpr>()
            .map_err(|_| pyo3::exceptions::PyTypeError::new_err("where= takes an Expr (attr(...) > 1, label(...))"))?
            .get()
            .inner
            .clone();
        super::index::select_nodes(vertex, &expr)?
    } else if let Some(ids) = filters.remove("ids") {
        by_ids(vertex, ids.extract(py)?)?
    } else if let Some(id) = filters.remove("id") {
        by_ids(vertex, vec![id.extract(py)?])?
    } else if !filters.is_empty() {
        let mut matches = Vec::new();
        'nodes: for (ix, node) in vertex.graph.nodes() {
            for (key, expected) in &filters {
                match node.data.attr.get(py, key)? {
                    Some(value) if value.eq(expected.bind(py))? => {}
                    _ => continue 'nodes,
                }
            }
            matches.push(ix);
        }
        matches
    } else {
        return Err(no_criteria());
    };
    build_subgraph(py, vertex, keep, vertex.meta.clone_ref(py), true)
}

fn by_ids(vertex: &Vertex, ids: Vec<String>) -> PyResult<Vec<NodeIx>> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let ix = vertex
            .graph
            .node_ix(&id)
            .ok_or_else(|| PyValueError::new_err(format!("Node with id '{}' not found in vertex", id)))?;
        if seen.insert(ix) {
            out.push(ix);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub fn random_walks(
    vertex: &Vertex,
    py: Python<'_>,
    start_node_id: Option<String>,
    max_length: usize,
    min_length: Option<usize>,
    num_attempts: usize,
    allow_revisit: Option<bool>,
    include_edge_types: Option<bool>,
    edge_type_field: Option<String>,
    stratified: Option<bool>,
    seed: Option<u64>,
) -> PyResult<Py<PyList>> {
    let mut opts = WalkOptions::new(max_length, num_attempts);
    opts.min_length = min_length.unwrap_or(1);
    opts.allow_revisit = allow_revisit.unwrap_or(false);
    opts.include_edge_types = include_edge_types.unwrap_or(false);
    if let Some(field) = edge_type_field {
        opts.edge_type_field = field;
    }
    opts.stratified = stratified.unwrap_or(false);
    opts.seed = seed;

    let plan = plan::<_, _, Error>(&vertex.graph, start_node_id.as_deref(), opts)?;
    // The walks run on a detached index, so the GIL is released meanwhile
    // (always interruptible: the plan doesn't tell how long they take).
    let walks = interrupt::released(py, usize::MAX, || plan.run())?;

    let _gc = GcPause::new(py);
    let result = PyList::empty(py);
    for walk in &walks {
        let items: Vec<&str> = plan.items(walk).collect();
        result.append(PyList::new(py, items)?)?;
    }
    Ok(result.unbind())
}
