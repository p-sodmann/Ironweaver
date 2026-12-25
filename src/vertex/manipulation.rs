// vertex/manipulation.rs

use ironweaver_core::{EdgeIx, NodeIx};
use pyo3::exceptions::{PyKeyError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyString;

use super::bulk::{attrs, node_id, parts};
use super::Vertex;
use crate::data::{AttrMap, PyGraph};
use crate::Node;

/// Remove a node and every edge attached to it. Returns a detached copy of
/// the node, in a new one-node Vertex.
pub fn remove_node(slf: &Bound<'_, Vertex>, id: &str) -> PyResult<Py<Node>> {
    let py = slf.py();
    let (id, data) = {
        let mut v = slf.try_borrow_mut()?;
        let ix = v.graph.node_ix(id).ok_or_else(|| PyKeyError::new_err(format!("Node with id '{}' not found", id)))?;
        v.graph.remove_node(ix).expect("looked up above")
    };
    let mut graph = PyGraph::new();
    let ix = graph.add_node(id, data).expect("empty graph");
    let detached = Py::new(py, Vertex::with_graph(py, graph))?;
    Node::handle(py, &detached, ix)
}

/// The edges from `from` to `to` whose attributes equal every pair in `attr`
/// ("type" matches the edge's type), in `from`'s order or `to`'s.
fn matching(v: &Vertex, py: Python<'_>, from: NodeIx, to: NodeIx, attr: Option<&AttrMap>) -> PyResult<Vec<EdgeIx>> {
    let g = &v.graph;
    let out = g.node(from).expect("looked up by the caller").out_edges();
    let inc = g.node(to).expect("looked up by the caller").in_edges();
    let mut found = Vec::new();
    'edges: for &e in if out.len() <= inc.len() { out } else { inc } {
        let edge = g.edge(e).expect("listed edges are live");
        if edge.source() != from || edge.target() != to {
            continue;
        }
        for (key, expected) in attr.into_iter().flatten() {
            match crate::data::edge_value(py, g, e, key)? {
                Some(value) if value.eq(expected.bind(py))? => {}
                _ => continue 'edges,
            }
        }
        found.push(e);
    }
    Ok(found)
}

fn unknown_endpoint(id: &str) -> PyErr {
    PyValueError::new_err(format!("Node with id '{}' not found", id))
}

/// Remove edges from `from_id` to `to_id`. If `attr` is given, only edges
/// whose attributes equal every given key/value pair are removed ("type"
/// matches the edge's type).
/// Returns the number of edges removed.
pub fn remove_edge(slf: &Bound<'_, Vertex>, from_id: &str, to_id: &str, attr: Option<AttrMap>) -> PyResult<usize> {
    let doomed = {
        let v = slf.try_borrow()?;
        let lookup = |id: &str| v.graph.node_ix(id).ok_or_else(|| unknown_endpoint(id));
        matching(&v, slf.py(), lookup(from_id)?, lookup(to_id)?, attr.as_ref())?
    };
    // Dropped after the borrow ends: a value's __del__ may use the graph
    let removed = slf.try_borrow_mut()?.graph.remove_edges(doomed);
    Ok(removed.len())
}

/// `Vertex.remove_nodes(ids, *, strict=True)`: returns the number of nodes
/// removed. All ids are read and looked up before anything changes.
pub fn remove_nodes(slf: &Bound<'_, Vertex>, ids: &Bound<'_, PyAny>, strict: bool) -> PyResult<usize> {
    if ids.is_instance_of::<PyString>() {
        return Err(PyTypeError::new_err("remove_nodes takes a list of ids; use remove_node for a single one"));
    }
    // Reading the iterable may run Python code, so look the ids up after it
    let ids: Vec<String> = ids.try_iter()?.map(|id| node_id(&id?)).collect::<PyResult<_>>()?;
    let removed = {
        let mut v = slf.try_borrow_mut()?;
        let mut doomed = Vec::with_capacity(ids.len());
        for id in &ids {
            match v.graph.node_ix(id) {
                Some(ix) => doomed.push(ix),
                None if strict => return Err(PyKeyError::new_err(format!("Node with id '{}' not found", id))),
                None => {}
            }
        }
        v.graph.remove_nodes(doomed)
    };
    // `removed` is dropped after the borrow ends (see `remove_edge`)
    Ok(removed.0.len())
}

/// `Vertex.remove_edges(edges, *, strict=True)`: each item is `(from_id,
/// to_id)` or `(from_id, to_id, attr)`, matched like `remove_edge`. Returns
/// the number of edges removed. Every match is found before anything changes.
pub fn remove_edges(slf: &Bound<'_, Vertex>, edges: &Bound<'_, PyAny>, strict: bool) -> PyResult<usize> {
    let py = slf.py();
    let mut selectors: Vec<(String, String, Option<AttrMap>)> = Vec::new();
    for item in edges.try_iter()? {
        let p = parts(&item?, "edge", 2, 3)?;
        let attr = attrs(p.get(2))?.map(|d| d.extract()).transpose()?;
        selectors.push((node_id(&p[0])?, node_id(&p[1])?, attr));
    }
    let doomed = {
        let v = slf.try_borrow()?;
        let mut doomed = Vec::with_capacity(selectors.len());
        for (from_id, to_id, attr) in &selectors {
            match (v.graph.node_ix(from_id), v.graph.node_ix(to_id)) {
                (Some(from), Some(to)) => doomed.extend(matching(&v, py, from, to, attr.as_ref())?),
                _ if !strict => {}
                (None, _) => return Err(unknown_endpoint(from_id)),
                _ => return Err(unknown_endpoint(to_id)),
            }
        }
        doomed
    };
    let removed = slf.try_borrow_mut()?.graph.remove_edges(doomed);
    Ok(removed.len())
}
