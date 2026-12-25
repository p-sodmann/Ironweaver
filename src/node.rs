// node.rs

use ironweaver_core::traversal::{self, Visit};
use ironweaver_core::{Budget, Direction, Expr, NodeIx};
use pyo3::class::basic::CompareOp;
use pyo3::exceptions::{PyRuntimeError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyList, PySet, PyString};
use pyo3::{PyTraverseError, PyVisit};
use std::hash::{Hash, Hasher};

use crate::data::{node_value, AttrMap, EdgeData, NodeData, PyAttrs, PyGraph, PyObjects};
use crate::errors::{graph_error, Error};
use crate::expr::PyExpr;
use crate::interrupt;
use crate::vertex::callbacks::{fire_update, value_changed};
use crate::vertex::query::to_expr;
use crate::vertex::subgraph::build_subgraph;
use crate::{Edge, Vertex};

/// A graph node: an `id`, an `attr` dict, outgoing `edges` and incoming
/// `inverse_edges`.
///
/// A `Node` is a handle to a node stored in its `vertex`; two handles to the
/// same node compare equal. Create nodes with `Vertex.add_node`. The `attr`,
/// `meta`, `edges` and `inverse_edges` properties return copies:
/// `node.attr["k"] = v` has no effect. Use `attr_set` / `attr_get` (which
/// fire the owning Vertex's update callbacks) or assign a whole dict
/// (`node.attr = {...}`).
///
/// Traversals start here: `bfs`, `traverse` (DFS) and `bfs_search`.
#[pyclass(frozen)]
pub struct Node {
    pub(crate) vertex: Py<Vertex>,
    pub(crate) ix: NodeIx,
}

/// Options of `bfs` / `traverse` besides the edge filters: which nodes'
/// edges to follow and which nodes to list (`Expr`s), and the direction.
struct NodeRules<'a, 'py> {
    expand: Option<&'a Bound<'py, PyAny>>,
    emit: Option<&'a Bound<'py, PyAny>>,
    direction: Option<&'a str>,
}

fn stale() -> PyErr {
    PyRuntimeError::new_err("node was removed from its graph")
}

impl Node {
    pub fn handle(py: Python<'_>, vertex: &Py<Vertex>, ix: NodeIx) -> PyResult<Py<Node>> {
        Py::new(py, Node { vertex: vertex.clone_ref(py), ix })
    }

    /// Run `f` on the node's data (the vertex is borrowed meanwhile).
    fn read<R>(&self, py: Python<'_>, f: impl FnOnce(&ironweaver_core::Node<NodeData>) -> R) -> PyResult<R> {
        let v = self.vertex.try_borrow(py)?;
        let node = v.graph.node(self.ix).ok_or_else(stale)?;
        Ok(f(node))
    }

    /// Run `f` on the node's data mutably.
    fn write<R>(&self, py: Python<'_>, f: impl FnOnce(&mut ironweaver_core::Node<NodeData>) -> R) -> PyResult<R> {
        let mut v = self.vertex.try_borrow_mut(py)?;
        let node = v.graph.node_mut(self.ix).ok_or_else(stale)?;
        Ok(f(node))
    }

    /// The node's `attr` dict (created if missing), for changing it without
    /// holding a borrow of the vertex while Python code runs.
    fn attr_dict(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        {
            let v = self.vertex.try_borrow(py)?;
            let node = v.graph.node(self.ix).ok_or_else(stale)?;
            if let Some(d) = node.data.attr.unique_now(py) {
                v.note_attr_edit();
                return Ok(d.clone_ref(py));
            }
        }
        self.write(py, |n| n.data.attr.unique(py).map(|d| d.clone_ref(py)))?
    }

    fn edge_handles(&self, py: Python<'_>, incoming: bool) -> PyResult<Vec<Py<Edge>>> {
        let edges = self.read(py, |n| if incoming { n.in_edges().to_vec() } else { n.out_edges().to_vec() })?;
        edges.into_iter().map(|e| Edge::handle(py, &self.vertex, e)).collect()
    }

    /// Visiting order of a DFS or BFS from this node, as a new Vertex (copies
    /// of the reached nodes and the edges between them).
    fn walk(
        &self,
        py: Python<'_>,
        depth: Option<usize>,
        filter: Option<AttrMap>,
        edge_filter: Option<Py<PyAny>>,
        rules: NodeRules<'_, '_>,
        breadth_first: bool,
    ) -> PyResult<Py<Vertex>> {
        let direction = Direction::parse(rules.direction).map_err(graph_error)?;
        let expand = rules.expand.map(|e| to_expr(e, "expand")).transpose()?;
        let emit = rules.emit.map(|e| to_expr(e, "emit")).transpose()?;
        let v = self.vertex.try_borrow(py)?;
        let g = &v.graph;
        g.node(self.ix).ok_or_else(stale)?;
        let ok = edge_predicate(py, &self.vertex, &filter, &edge_filter);
        let matches = |rule: &Option<Expr>, ix| rule.as_ref().map_or(Ok(true), |e| e.matches_node(g, ix));
        let visit = |ix: NodeIx, _: &ironweaver_core::Node<NodeData>| {
            // The start is always expanded
            let expand = ix == self.ix || matches(&expand, ix)?;
            Ok(Visit { emit: matches(&emit, ix)?, expand })
        };
        let all = Budget::UNLIMITED;
        let order = if breadth_first {
            interrupt::polling(py, || traversal::bfs_visit_limited(g, self.ix, depth, direction, all, ok, visit))??
        } else {
            interrupt::polling(py, || traversal::dfs_visit_limited(g, self.ix, depth, direction, all, ok, visit))??
        }
        .value;
        let meta = PyDict::new(py);
        let ids: Vec<&str> = order.iter().map(|&n| v.graph.node(n).expect("visited nodes are live").id()).collect();
        meta.set_item("nodelist", ids)?;
        build_subgraph(py, &v, order, meta.unbind(), false)
    }
}

/// Edge filter for traversals: every `filter` pair must equal the edge's
/// attribute (Python `==`), and `edge_filter` must match (an `Expr`,
/// evaluated without calling Python) or return True (a callable).
pub(crate) fn edge_predicate<'a>(
    py: Python<'a>,
    vertex: &'a Py<Vertex>,
    filter: &'a Option<AttrMap>,
    edge_filter: &'a Option<Py<PyAny>>,
) -> impl FnMut(ironweaver_core::EdgeIx, &ironweaver_core::Edge<EdgeData>) -> Result<bool, Error> + 'a {
    // Interned keys: every lookup then hits the dict's pointer fast path.
    let wanted: Vec<(Bound<'a, PyString>, Bound<'a, PyAny>)> =
        filter.iter().flatten().map(|(k, v)| (PyString::intern(py, k), v.bind(py).clone())).collect();
    let (expr, edge_filter) = match edge_filter.as_ref().map(|f| f.bind(py).cast::<PyExpr>()) {
        Some(Ok(expr)) => (Some(expr.get()), &None),
        _ => (None, edge_filter),
    };
    move |e, edge| {
        if let Some(expr) = expr {
            let v = vertex.bind(py).try_borrow().map_err(PyErr::from)?;
            if !expr.inner.matches_edge(&v.graph, e)? {
                return Ok(false);
            }
        }
        if !wanted.is_empty() {
            for (key, expected) in &wanted {
                // "type" is the edge's type field
                let value = if key.to_str()? == "type" {
                    let v = vertex.bind(py).try_borrow().map_err(PyErr::from)?;
                    v.graph.edge_type_name(e).map(|t| PyString::new(py, t).into_any())
                } else {
                    match edge.data.attr.dict(py) {
                        Some(d) => d.get_item(key)?,
                        None => None,
                    }
                };
                match value {
                    Some(value) if value.eq(expected)? => {}
                    _ => return Ok(false),
                }
            }
        }
        if let Some(callable) = edge_filter {
            let result = callable.call1(py, (Edge::handle(py, vertex, e)?,))?;
            if !result.extract::<bool>(py)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[pymethods]
impl Node {
    /// A standalone node, in a new one-node Vertex (`node.vertex`). Edges
    /// are made with `Vertex.add_edge`.
    #[new]
    #[pyo3(signature = (id, attr=None, edges=None))]
    fn new(
        py: Python<'_>,
        id: String,
        attr: Option<Bound<'_, PyDict>>,
        edges: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        if let Some(edges) = edges
            && !edges.is_none()
            && edges.len()? > 0
        {
            return Err(PyTypeError::new_err("Node edges are created with Vertex.add_edge(from_id, to_id, attr)"));
        }
        let mut graph = PyGraph::new();
        let data = NodeData::new(PyAttrs::from_user(attr.as_ref())?, PyAttrs::default());
        let ix = graph.add_node(id, data).expect("empty graph");
        let vertex = Py::new(py, Vertex::with_graph(py, graph))?;
        Ok(Node { vertex, ix })
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        self.read(py, |n| n.id().to_string()).unwrap_or_else(|_| "<removed node>".to_string())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> Py<PyAny> {
        let py = other.py();
        let same = match other.cast::<Node>() {
            Ok(o) => {
                let o = o.get();
                o.vertex.is(&self.vertex) && o.ix == self.ix
            }
            Err(_) => return py.NotImplemented(),
        };
        match op {
            CompareOp::Eq => same.into_pyobject(py).unwrap().to_owned().into_any().unbind(),
            CompareOp::Ne => (!same).into_pyobject(py).unwrap().to_owned().into_any().unbind(),
            _ => py.NotImplemented(),
        }
    }

    fn __hash__(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.vertex.as_ptr() as usize, self.ix).hash(&mut h);
        h.finish()
    }

    // Garbage-collector support: a node keeps its Vertex alive.
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.vertex)
    }

    /// The node id (unique within its vertex). Assigning renames the node.
    #[getter]
    fn id(&self, py: Python<'_>) -> PyResult<String> {
        self.read(py, |n| n.id().to_string())
    }

    #[setter]
    fn set_id(&self, py: Python<'_>, id: String) -> PyResult<()> {
        let mut v = self.vertex.try_borrow_mut(py)?;
        v.graph.rename_node(self.ix, id).map_err(crate::errors::graph_error)
    }

    /// A copy of the attributes, with the node's labels under "labels" (if
    /// it has any).
    #[getter]
    fn attr<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = self.read(py, |n| n.data.attr.to_dict(py))??;
        let labels = self.labels(py)?;
        if !labels.is_empty() {
            d.set_item("labels", labels)?;
        }
        Ok(d)
    }

    /// The node's labels (a new list). Assigning replaces them.
    #[getter]
    fn labels(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        let v = self.vertex.try_borrow(py)?;
        let labels = v.graph.label_names(self.ix).ok_or_else(stale)?;
        Ok(labels.into_iter().map(str::to_owned).collect())
    }

    #[setter]
    fn set_labels(&self, py: Python<'_>, labels: Vec<String>) -> PyResult<()> {
        let mut v = self.vertex.try_borrow_mut(py)?;
        let old: Vec<String> = v.graph.label_names(self.ix).ok_or_else(stale)?.into_iter().map(str::to_owned).collect();
        for l in old.iter().filter(|l| !labels.contains(l)) {
            v.graph.remove_label(self.ix, l).map_err(crate::errors::graph_error)?;
        }
        for l in &labels {
            v.graph.add_label(self.ix, l).map_err(crate::errors::graph_error)?;
        }
        Ok(())
    }

    /// Add a label; returns False if the node already had it.
    fn add_label(&self, py: Python<'_>, label: &str) -> PyResult<bool> {
        let mut v = self.vertex.try_borrow_mut(py)?;
        v.graph.add_label(self.ix, label).map_err(crate::errors::graph_error)
    }

    /// Remove a label; returns False if the node didn't have it.
    fn remove_label(&self, py: Python<'_>, label: &str) -> PyResult<bool> {
        let mut v = self.vertex.try_borrow_mut(py)?;
        v.graph.remove_label(self.ix, label).map_err(crate::errors::graph_error)
    }

    fn has_label(&self, py: Python<'_>, label: &str) -> PyResult<bool> {
        let v = self.vertex.try_borrow(py)?;
        let node = v.graph.node(self.ix).ok_or_else(stale)?;
        Ok(v.graph.symbol(label).is_some_and(|s| node.has_label(s)))
    }

    /// Replace the attributes; a list of str under "labels" sets the node's
    /// labels (no "labels" clears them).
    #[setter]
    fn set_attr(&self, py: Python<'_>, attr: Bound<'_, PyDict>) -> PyResult<()> {
        let (attr, labels) = crate::data::split_reserved(Some(&attr), "labels")?;
        let labels: Vec<String> = labels.map(|l| l.extract()).transpose()?.unwrap_or_default();
        let old = self.write(py, |n| std::mem::replace(&mut n.data.attr, attr))?;
        drop(old); // after the borrow ends, in case a value's __del__ touches the graph
        crate::vertex::index::reindex(py, &self.vertex, &[self.ix])?;
        self.set_labels(py, labels)
    }

    /// A copy of the node's metadata.
    #[getter]
    fn meta<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.read(py, |n| n.data.meta.to_dict(py))?
    }

    #[setter]
    fn set_meta(&self, py: Python<'_>, meta: Bound<'_, PyDict>) -> PyResult<()> {
        let meta = PyAttrs::from_user(Some(&meta))?;
        let old = self.write(py, |n| std::mem::replace(&mut n.data.meta, meta))?;
        drop(old);
        Ok(())
    }

    /// Outgoing edges (a new list).
    #[getter]
    fn edges(&self, py: Python<'_>) -> PyResult<Vec<Py<Edge>>> {
        self.edge_handles(py, false)
    }

    /// Incoming edges (a new list).
    #[getter]
    fn inverse_edges(&self, py: Python<'_>) -> PyResult<Vec<Py<Edge>>> {
        self.edge_handles(py, true)
    }

    /// The edges at this node (a new list), filtered in Rust: only matching
    /// edges become `Edge` objects.
    ///
    /// `types`: edge type(s) to keep; None (default) keeps every edge, an
    /// empty list none. Untyped edges are only returned without `types`.
    /// `direction`: "out" (default), "in" or "both" (outgoing edges first,
    /// a self-loop once).
    #[pyo3(signature = (types=None, *, direction=None))]
    fn incident_edges(
        &self,
        py: Python<'_>,
        types: Option<Bound<'_, PyAny>>,
        direction: Option<&str>,
    ) -> PyResult<Vec<Py<Edge>>> {
        self.read(py, |_| ())?;
        crate::vertex::query::incident_edges(py, &self.vertex, self.ix, types.as_ref(), direction)
    }

    /// Counts adjacency entries, including parallel edges and self-loops.
    #[pyo3(signature = (incoming=false))]
    fn _degree(&self, py: Python<'_>, incoming: bool) -> PyResult<usize> {
        self.read(py, |n| if incoming { n.in_edges().len() } else { n.out_edges().len() })
    }

    /// Inspect native adjacency without allocating Python edge/node handles.
    #[pyo3(signature = (id, incoming=false))]
    fn _has_neighbor(&self, py: Python<'_>, id: &str, incoming: bool) -> PyResult<bool> {
        let v = self.vertex.try_borrow(py)?;
        let g = &v.graph;
        g.node(self.ix).ok_or_else(stale)?;
        let Some(target) = g.node_ix(id) else { return Ok(false) };
        let direction = if incoming { Direction::In } else { Direction::Out };
        for (i, (_, neighbor)) in g.neighbors(self.ix, direction).enumerate() {
            if i % 4096 == 0 {
                py.check_signals()?;
            }
            if neighbor == target {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Outgoing neighbor IDs, deduplicated as in the Python set comprehension.
    fn _neighbor_ids<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PySet>> {
        let v = self.vertex.try_borrow(py)?;
        let g = &v.graph;
        g.node(self.ix).ok_or_else(stale)?;
        let out = PySet::empty(py)?;
        for (i, (_, neighbor)) in g.neighbors(self.ix, Direction::Out).enumerate() {
            if i % 4096 == 0 {
                py.check_signals()?;
            }
            out.add(g.node(neighbor).expect("adjacent nodes are live").id())?;
        }
        Ok(out)
    }

    #[getter]
    fn on_edge_add_callbacks(&self, py: Python<'_>) -> PyResult<Vec<Py<PyAny>>> {
        self.read(py, |n| n.data.on_edge_add_callbacks.to_vec(py))
    }

    #[setter]
    fn set_on_edge_add_callbacks(&self, py: Python<'_>, callbacks: Vec<Py<PyAny>>) -> PyResult<()> {
        let callbacks = PyObjects::from_vec(callbacks);
        let old = self.write(py, |n| std::mem::replace(&mut n.data.on_edge_add_callbacks, callbacks))?;
        drop(old);
        Ok(())
    }

    /// The owning Vertex's `on_node_update_callbacks` (a live list).
    #[getter]
    fn on_update_callbacks(&self, py: Python<'_>) -> PyResult<Py<PyList>> {
        Ok(self.vertex.try_borrow(py)?.on_node_update_callbacks.clone_ref(py))
    }

    /// The Vertex this node belongs to.
    #[getter]
    fn vertex(&self, py: Python<'_>) -> Py<Vertex> {
        self.vertex.clone_ref(py)
    }

    /// Depth-first traversal (exposed as `_traverse`, wrapped as `traverse`
    /// in `ironweaver/__init__.py`).
    #[pyo3(name = "_traverse", signature = (depth=None, filter=None, edge_filter=None, *, expand=None, emit=None, direction=None))]
    #[allow(clippy::too_many_arguments)]
    fn traverse_nodes(
        &self,
        py: Python<'_>,
        depth: Option<usize>,
        filter: Option<AttrMap>,
        edge_filter: Option<Py<PyAny>>,
        expand: Option<Bound<'_, PyAny>>,
        emit: Option<Bound<'_, PyAny>>,
        direction: Option<&str>,
    ) -> PyResult<Py<Vertex>> {
        let rules = NodeRules { expand: expand.as_ref(), emit: emit.as_ref(), direction };
        self.walk(py, depth, filter, edge_filter, rules, false)
    }

    /// Every path from this node with `min_hops..=max_hops` edges, as `Path`
    /// objects (`path.nodes`, `path.edges`), depth first.
    ///
    /// `direction`: "out" (default), "in" or "both". `types`: edge type(s)
    /// to follow; `where`: an Expr every edge must match. `uniqueness`:
    /// "trail" (default: no edge twice), "path" (no node twice) or "walk"
    /// (anything; needs `max_hops`). `limit` stops after that many paths.
    #[pyo3(signature = (
        min_hops=1,
        max_hops=None,
        *,
        direction=None,
        types=None,
        r#where=None,
        uniqueness="trail",
        limit=None
    ))]
    #[allow(clippy::too_many_arguments)]
    fn paths<'py>(
        &self,
        py: Python<'py>,
        min_hops: usize,
        max_hops: Option<usize>,
        direction: Option<&'py str>,
        types: Option<Bound<'py, PyAny>>,
        r#where: Option<Bound<'py, PyAny>>,
        uniqueness: &'py str,
        limit: Option<usize>,
    ) -> PyResult<Py<pyo3::types::PyList>> {
        self.read(py, |_| ())?;
        let opts =
            crate::vertex::query::PathOptions { min_hops, max_hops, direction, types, r#where, uniqueness, limit };
        crate::vertex::query::node_paths(py, &self.vertex, self.ix, opts)
    }

    /// Breadth-first traversal of reachable nodes. Returns a new Vertex with
    /// copies of the reached nodes (and the edges between them); the visiting
    /// order is in `meta["nodelist"]`.
    ///
    /// `edge_filter` can be an Expr (which edges to follow). `expand` and
    /// `emit` are Exprs on nodes: whose edges to follow (the start's always)
    /// and which to list. `direction`: "out" (default), "in" or "both".
    #[pyo3(signature = (depth=None, filter=None, edge_filter=None, *, expand=None, emit=None, direction=None))]
    #[allow(clippy::too_many_arguments)]
    fn bfs(
        &self,
        py: Python<'_>,
        depth: Option<usize>,
        filter: Option<AttrMap>,
        edge_filter: Option<Py<PyAny>>,
        expand: Option<Bound<'_, PyAny>>,
        emit: Option<Bound<'_, PyAny>>,
        direction: Option<&str>,
    ) -> PyResult<Py<Vertex>> {
        let rules = NodeRules { expand: expand.as_ref(), emit: emit.as_ref(), direction };
        self.walk(py, depth, filter, edge_filter, rules, true)
    }

    /// Search for the node `target_id` (bidirectional BFS). Returns the
    /// node if it is reachable within `depth` edges, None otherwise.
    #[pyo3(signature = (target_id, depth=None, filter=None, edge_filter=None))]
    fn bfs_search(
        &self,
        py: Python<'_>,
        target_id: String,
        depth: Option<usize>,
        filter: Option<AttrMap>,
        edge_filter: Option<Py<PyAny>>,
    ) -> PyResult<Option<Py<Node>>> {
        let v = self.vertex.try_borrow(py)?;
        v.graph.node(self.ix).ok_or_else(stale)?;
        let target = match v.graph.node_ix(&target_id) {
            Some(t) => t,
            None => return Ok(None),
        };
        let ok = edge_predicate(py, &self.vertex, &filter, &edge_filter);
        let path = interrupt::polling(py, || {
            traversal::bidirectional_reachable(&v.graph, self.ix, target, depth, Direction::Out, ok)
        })??;
        path.then(|| Node::handle(py, &self.vertex, target)).transpose()
    }

    /// Internal snapshot-compatible lookup for the Python view wrappers.
    #[pyo3(signature = (key, default=None))]
    fn _attr_get(&self, py: Python<'_>, key: &str, default: Option<Py<PyAny>>) -> PyResult<Py<PyAny>> {
        let v = self.vertex.try_borrow(py)?;
        v.graph.node(self.ix).ok_or_else(stale)?;
        Ok(crate::data::node_attr_value(py, &v.graph, self.ix, key)?
            .map(Bound::unbind)
            .or(default)
            .unwrap_or_else(|| py.None()))
    }

    /// Internal membership lookup: stored None still counts as present.
    fn _has_attr(&self, py: Python<'_>, key: &str) -> PyResult<bool> {
        let v = self.vertex.try_borrow(py)?;
        v.graph.node(self.ix).ok_or_else(stale)?;
        Ok(crate::data::node_attr_value(py, &v.graph, self.ix, key)?.is_some())
    }

    /// Retrieve a value from ``attr`` by key ("labels" gives the labels).
    /// Returns ``None`` if the key does not exist.
    fn attr_get(&self, py: Python<'_>, key: &str) -> PyResult<Option<Py<PyAny>>> {
        let v = self.vertex.try_borrow(py)?;
        v.graph.node(self.ix).ok_or_else(stale)?;
        Ok(node_value(py, &v.graph, self.ix, key)?.map(Bound::unbind))
    }

    /// Set a value in ``attr`` under ``key``.
    /// Fires the vertex's ``on_node_update_callbacks`` if the value changed.
    fn attr_set(slf: &Bound<'_, Self>, key: String, value: Py<PyAny>) -> PyResult<()> {
        let py = slf.py();
        let this = slf.get();
        let old = {
            let v = this.vertex.try_borrow(py)?;
            v.graph.node(this.ix).ok_or_else(stale)?;
            node_value(py, &v.graph, this.ix, &key)?
        };
        let changed = value_changed(old.as_ref(), value.bind(py))?;
        if key == "labels" {
            let labels: Vec<String> = value
                .extract(py)
                .map_err(|_| pyo3::exceptions::PyTypeError::new_err("a node's \"labels\" must be a list of str"))?;
            this.set_labels(py, labels)?;
        } else {
            // Fetch the (unshared) dict only now: the comparison above may
            // have run Python code that derived a graph sharing it.
            this.attr_dict(py)?.bind(py).set_item(&key, &value)?;
            crate::vertex::index::reindex(py, &this.vertex, &[this.ix])?;
        }
        let old = old.map(Bound::unbind);

        if changed {
            let callbacks = this.vertex.try_borrow(py)?.on_node_update_callbacks.clone_ref(py);
            fire_update(callbacks.bind(py), &this.vertex, slf.clone().into_any().unbind(), key, value, old)?;
        }
        Ok(())
    }

    /// Append ``value`` to a list stored at ``key`` in ``attr``.
    /// If the list does not exist, it will be created.
    #[pyo3(signature = (key, value))]
    fn attr_list_append(&self, py: Python<'_>, key: &str, value: Py<PyAny>) -> PyResult<()> {
        let dict = self.attr_dict(py)?;
        let dict = dict.bind(py);
        if let Some(existing) = dict.get_item(key)? {
            existing.cast::<PyList>()?.append(value)?;
            return Ok(());
        }
        dict.set_item(key, PyList::new(py, [value])?)?;
        // Creating the dict may have marked the node dirty for the indexes
        crate::vertex::index::reindex(py, &self.vertex, &[self.ix])
    }
}
