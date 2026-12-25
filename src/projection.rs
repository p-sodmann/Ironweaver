// projection.rs
//
// The Python `Projection` class (a core `Projection`: compact, read-only
// copy of a graph for analytics) and the helpers `Vertex.project`,
// `Vertex.shortest_paths` and `Vertex.distances` share.
//
// Building reads attribute values and may call Python filters, so it runs
// with the GIL held (and the Vertex borrowed); sorting and every query then
// run with the GIL released. A Projection owns its data, so it stays valid
// (a snapshot) when the graph changes afterwards.

use ironweaver_core::algo;
use ironweaver_core::batch;
use ironweaver_core::pathfinding::{resolve, Coords, EdgeCost, MethodKind, Metric, PathMethod};
use ironweaver_core::projection::RawProjection;
use ironweaver_core::{Direction, NodeIx};
use pyo3::buffer::{Element, PyBuffer};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};
use pyo3::{PyTraverseError, PyVisit};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod indices;
pub(crate) mod results;

use self::results::{distances_to_py, groups_to_py, paths_to_py, per_node, rows_to_py};
use crate::data::PyAttrs;
use crate::errors::{graph_error, Error};
use crate::expr::PyExpr;
use crate::gc_pause::GcPause;
use crate::interrupt;
use crate::{Edge, Node, Vertex};

/// A node or edge filter: attribute equality (a dict), an `Expr`
/// (evaluated in Rust) or a callable taking the `Node` / `Edge` (Python's
/// `project` wrapper passes views).
pub(crate) enum Filter {
    All,
    Attributes(Vec<(Py<PyString>, Py<PyAny>)>),
    Expr(ironweaver_core::Expr),
    Callable(Py<PyAny>),
}

impl Filter {
    /// `None`, a dict (attribute equality), an `Expr` or a callable.
    pub(crate) fn parse(py: Python<'_>, spec: Option<&Bound<'_, PyAny>>, what: &str) -> PyResult<Self> {
        match spec {
            None => Ok(Self::All),
            Some(s) if s.is_none() => Ok(Self::All),
            Some(s) => {
                if let Ok(d) = s.cast::<PyDict>() {
                    let mut wanted = Vec::new();
                    for (k, v) in d.iter() {
                        let key: String = k.extract()?;
                        wanted.push((PyString::intern(py, &key).unbind(), v.unbind()));
                    }
                    Ok(Self::Attributes(wanted))
                } else if let Ok(e) = s.cast::<PyExpr>() {
                    Ok(Self::Expr(e.get().inner.clone()))
                } else if s.is_callable() {
                    Ok(Self::Callable(s.clone().unbind()))
                } else {
                    Err(pyo3::exceptions::PyTypeError::new_err(format!(
                        "{} must be a dict of attribute values, an Expr or a callable",
                        what
                    )))
                }
            }
        }
    }

    fn needs_handle(&self) -> bool {
        matches!(self, Self::Callable(_))
    }

    fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Self::All => Self::All,
            Self::Attributes(wanted) => {
                Self::Attributes(wanted.iter().map(|(k, v)| (k.clone_ref(py), v.clone_ref(py))).collect())
            }
            Self::Expr(e) => Self::Expr(e.clone()),
            Self::Callable(f) => Self::Callable(f.clone_ref(py)),
        }
    }

    fn traverse(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        match self {
            Self::All | Self::Expr(_) => Ok(()),
            Self::Attributes(wanted) => wanted.iter().try_for_each(|(_, v)| visit.call(v)),
            Self::Callable(f) => visit.call(f),
        }
    }
}

/// Whether every wanted attribute equals the value in `attrs`; the key
/// `reserved` ("labels" / "type") is answered by `field` instead.
fn attrs_match<'py>(
    py: Python<'py>,
    wanted: &[(Py<PyString>, Py<PyAny>)],
    attrs: &PyAttrs,
    reserved: &str,
    field: impl Fn() -> PyResult<Option<Bound<'py, PyAny>>>,
) -> PyResult<bool> {
    for (key, expected) in wanted {
        let key = key.bind(py);
        let value = if key.to_str()? == reserved {
            field()?
        } else {
            match attrs.dict(py) {
                Some(d) => d.get_item(key)?,
                None => None,
            }
        };
        match value {
            Some(value) if value.eq(expected.bind(py))? => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Everything `Vertex.project` takes besides the vertex.
pub(crate) struct Spec {
    pub direction: Direction,
    pub cost: EdgeCost,
    pub nodes: Option<Arc<[String]>>,
    pub node_filter: Filter,
    pub edge_filter: Filter,
    /// Node coordinates to compile in (for A*).
    pub coords: Option<Coords>,
}

impl Spec {
    /// A copy with its own references to the Python objects (sharing one
    /// `Spec` would let the garbage collector count them twice).
    fn clone_ref(&self, py: Python<'_>) -> Self {
        Spec {
            direction: self.direction,
            cost: self.cost.clone(),
            nodes: self.nodes.clone(),
            node_filter: self.node_filter.clone_ref(py),
            edge_filter: self.edge_filter.clone_ref(py),
            coords: self.coords.clone(),
        }
    }
}

/// Where a projection came from: the Vertex (by its token, which keeps
/// neither it nor its graph alive), its revision then, and the options.
pub(crate) struct Source {
    identity: Arc<()>,
    revision: u64,
    spec: Spec,
}

/// The weight options of `project`: unweighted unless `weight` or
/// `default_weight` is given.
pub(crate) fn edge_cost(weight: Option<String>, default_weight: Option<f64>) -> EdgeCost {
    if weight.is_none() && default_weight.is_none() {
        EdgeCost::Unit
    } else {
        EdgeCost::weighted(weight, default_weight)
    }
}

/// Read the projected part of the vertex (GIL held, vertex borrowed).
/// `handle` is needed only for callable filters.
pub(crate) fn collect(
    py: Python<'_>,
    vertex: &Vertex,
    handle: Option<&Py<Vertex>>,
    spec: &Spec,
) -> PyResult<RawProjection> {
    let keep: Option<HashSet<NodeIx>> = match &spec.nodes {
        None => None,
        Some(ids) => Some(
            ids.iter()
                .map(|id| {
                    vertex
                        .graph
                        .node_ix(id)
                        .ok_or_else(|| PyValueError::new_err(format!("Node with id '{}' not found", id)))
                })
                .collect::<PyResult<_>>()?,
        ),
    };
    let needs_handle = spec.node_filter.needs_handle() || spec.edge_filter.needs_handle();
    let handle = match handle {
        Some(h) => Some(h),
        None if needs_handle => {
            return Err(PyValueError::new_err("callable filters need the Vertex"));
        }
        None => None,
    };
    let (nf, ef) = (&spec.node_filter, &spec.edge_filter);
    let raw = ironweaver_core::Projection::collect::<_, _, Error>(
        &vertex.graph,
        spec.direction,
        &spec.cost,
        |ix, node| {
            if keep.as_ref().is_some_and(|k| !k.contains(&ix)) {
                return Ok(false);
            }
            match nf {
                Filter::All => Ok(true),
                Filter::Attributes(wanted) => Ok(attrs_match(py, wanted, &node.data.attr, "labels", || {
                    crate::data::node_value(py, &vertex.graph, ix, "labels")
                })?),
                Filter::Expr(x) => Ok(x.matches_node(&vertex.graph, ix)?),
                Filter::Callable(f) => {
                    let h = handle.expect("callable filters have a Vertex handle");
                    Ok(f.bind(py).call1((Node::handle(py, h, ix)?,))?.is_truthy()?)
                }
            }
        },
        |e, edge| match ef {
            Filter::All => Ok(true),
            Filter::Attributes(wanted) => Ok(attrs_match(py, wanted, &edge.data.attr, "type", || {
                crate::data::edge_value(py, &vertex.graph, e, "type")
            })?),
            Filter::Expr(x) => Ok(x.matches_edge(&vertex.graph, e)?),
            Filter::Callable(f) => {
                let h = handle.expect("callable filters have a Vertex handle");
                Ok(f.bind(py).call1((Edge::handle(py, h, e)?,))?.is_truthy()?)
            }
        },
    )?;
    match &spec.coords {
        Some(coords) => raw.with_graph_coords::<_, _, Error>(&vertex.graph, coords).map_err(PyErr::from),
        None => Ok(raw),
    }
}

/// The items of a buffer (a numpy array) of `T` with `ndim` dimensions, in
/// C order, and its shape; `None` if `obj` has no buffer or another item
/// type.
fn buffer_of<T: Element + Copy>(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    name: &str,
    ndim: usize,
) -> PyResult<Option<(Vec<T>, Vec<usize>)>> {
    let Ok(buf) = PyBuffer::<T>::get(obj) else { return Ok(None) };
    if buf.dimensions() != ndim {
        return Err(PyValueError::new_err(format!(
            "{} must have {} dimension{}, got {}",
            name,
            ndim,
            if ndim == 1 { "" } else { "s" },
            buf.dimensions()
        )));
    }
    Ok(Some((buf.to_vec(py)?, buf.shape().to_vec())))
}

/// Node indices: a 1-D int64 / int32 array (copied without a Python call
/// per item) or any sequence of ints.
fn index_array(py: Python<'_>, obj: &Bound<'_, PyAny>, name: &str) -> PyResult<Vec<i64>> {
    if let Some((v, _)) = buffer_of::<i64>(py, obj, name, 1)? {
        return Ok(v);
    }
    if let Some((v, _)) = buffer_of::<i32>(py, obj, name, 1)? {
        return Ok(v.into_iter().map(i64::from).collect());
    }
    obj.extract().map_err(|_| {
        pyo3::exceptions::PyTypeError::new_err(format!("{} must be an integer array or a sequence of ints", name))
    })
}

/// Edge weights (argument `name`): a 1-D float64 / float32 array or any
/// sequence of numbers.
fn weight_array(py: Python<'_>, obj: &Bound<'_, PyAny>, name: &str) -> PyResult<Vec<f64>> {
    if let Some((v, _)) = buffer_of::<f64>(py, obj, name, 1)? {
        return Ok(v);
    }
    if let Some((v, _)) = buffer_of::<f32>(py, obj, name, 1)? {
        return Ok(v.into_iter().map(f64::from).collect());
    }
    obj.extract().map_err(|_| {
        pyo3::exceptions::PyTypeError::new_err(format!("{} must be a float array or a sequence of numbers", name))
    })
}

/// Coordinates: an (n, d) float64 / float32 array or a sequence of equally
/// long sequences of numbers; returns d and the numbers row after row.
fn coord_array(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<(usize, Vec<f64>)> {
    if let Some((v, shape)) = buffer_of::<f64>(py, obj, "coords", 2)? {
        return Ok((shape[1], v));
    }
    if let Some((v, shape)) = buffer_of::<f32>(py, obj, "coords", 2)? {
        return Ok((shape[1], v.into_iter().map(f64::from).collect()));
    }
    let rows: Vec<Vec<f64>> = obj.extract().map_err(|_| {
        pyo3::exceptions::PyTypeError::new_err("coords must be a 2-D float array or a sequence of sequences of numbers")
    })?;
    let dim = rows.first().map_or(1, Vec::len);
    if let Some(i) = rows.iter().position(|r| r.len() != dim) {
        return Err(PyValueError::new_err(format!(
            "coords rows must be equally long: row 0 has {} numbers, row {} has {}",
            dim,
            i,
            rows[i].len()
        )));
    }
    Ok((dim, rows.concat()))
}

/// A compact, read-only copy of (part of) a graph for analytics, made by
/// `Vertex.project(...)` or `Projection.from_arrays(...)`.
///
/// It keeps the structure (sorted neighbour lists, in both directions), at
/// most one edge weight per edge and the node ids, but no attributes. It is
/// a snapshot: later changes to the graph don't affect it. Queries run on all
/// cores with the GIL released; build a projection once and run many
/// queries on it. Weights can change in place (`set_weights`).
///
/// Not frozen, so that `set_weights` can take it exclusively: every query
/// holds a shared borrow while it runs (also with the GIL released), and
/// `set_weights` refuses to run meanwhile instead of waiting.
#[pyclass(module = "ironweaver")]
pub struct Projection {
    pub(crate) inner: ironweaver_core::Projection,
    /// None without a Vertex (`from_arrays`).
    source: Option<Source>,
    /// `set_weights` changed weights: they may differ from the graph's.
    reweighted: bool,
}

impl Projection {
    /// Project `vertex` as `spec` says (sorting with the GIL released).
    pub(crate) fn build(vertex: &Bound<'_, Vertex>, spec: Spec) -> PyResult<Self> {
        let py = vertex.py();
        let handle = vertex.clone().unbind();
        let (raw, identity, revision) = {
            let v = vertex.try_borrow()?;
            // Read first: if a filter changes attributes, the projection is
            // out of date right away
            let (identity, revision) = (v.identity.clone(), v.revision());
            (collect(py, &v, Some(&handle), &spec)?, identity, revision)
        };
        let source = Some(Source { identity, revision, spec });
        Ok(Projection { inner: py.detach(|| raw.finish()), source, reweighted: false })
    }

    /// Whether a distance-based algorithm uses weights: `weighted`, or the
    /// projection's weights if it has them when `None`.
    fn weights(&self, weighted: Option<bool>) -> bool {
        weighted.unwrap_or(self.inner.is_weighted())
    }

    fn indices(&self, ids: &[String], what: &str) -> PyResult<Vec<u32>> {
        ids.iter().map(|id| self.index(id, what)).collect()
    }

    /// Dense index of `id`; `what` names the node in the error ("Root node").
    fn index(&self, id: &str, what: &str) -> PyResult<u32> {
        self.inner
            .index_of_id(id)
            .ok_or_else(|| PyValueError::new_err(format!("{} with id '{}' not found in the projection", what, id)))
    }

    /// `method=None` picks dijkstra on a weighted projection, bfs otherwise.
    fn uses_weights(&self, method: Option<&str>, query: Query) -> PyResult<bool> {
        Ok(resolve_batch_method(method, self.inner.is_weighted(), query, AStarArgs::default())?.method.weighted)
    }
}

/// What a batch query is for: A* needs one target per query.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Query {
    /// `shortest_paths`: A* allowed.
    Pairs,
    /// `distances` (one source to every node): no A*.
    Distances,
    /// Other path-based algorithms (k shortest paths): no A*.
    Other,
}

/// A* options as given: `heuristic`, `heuristic_scale` and whether
/// `coords` was (Vertex queries only).
#[derive(Clone, Copy, Default)]
pub(crate) struct AStarArgs<'a> {
    pub heuristic: Option<&'a str>,
    pub scale: Option<f64>,
    pub coords: bool,
}

impl AStarArgs<'_> {
    fn names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.heuristic.is_some() || self.scale.is_some() {
            names.push("heuristic");
        }
        if self.coords {
            names.push("coords");
        }
        names
    }
}

/// A resolved batch method, with A*'s options for "astar".
pub(crate) struct BatchMethod {
    pub method: &'static PathMethod,
    pub astar: Option<batch::AStar>,
}

/// Resolve a batch method. `None` picks A* if an A* option is given,
/// Dijkstra when `weighted`, BFS otherwise. Vertex queries pass whether a
/// weight attribute was given; Projection queries pass whether the snapshot
/// has weights. A* is only for `Query::Pairs`; its options only for A*.
pub(crate) fn resolve_batch_method(
    method: Option<&str>,
    weighted: bool,
    query: Query,
    args: AStarArgs<'_>,
) -> PyResult<BatchMethod> {
    let m = resolve(method, weighted, &args.names()).map_err(graph_error)?;
    if m.kind != MethodKind::AStar {
        if !args.names().is_empty() {
            return Err(PyValueError::new_err(format!(
                "heuristic, heuristic_scale and coords are options of method 'astar', not '{}'",
                m.name
            )));
        }
        return Ok(BatchMethod { method: m, astar: None });
    }
    match query {
        Query::Pairs => {}
        Query::Distances => {
            return Err(PyValueError::new_err(
                "method 'astar' needs a target per query, so distances (one source to every node) \
                 can't use it; use shortest_paths(...) for pairs, or 'dijkstra' / 'bfs' here",
            ))
        }
        Query::Other => {
            return Err(PyValueError::new_err("method 'astar' is not available here; use 'bfs' or 'dijkstra'"))
        }
    }
    let metric = match args.heuristic {
        None | Some("euclidean" | "manhattan") => Metric::parse(args.heuristic).map_err(graph_error)?,
        Some(other) => {
            return Err(PyValueError::new_err(format!("unknown heuristic '{}'; use 'euclidean' or 'manhattan'", other)))
        }
    };
    let astar = batch::AStar::new(metric, args.scale.unwrap_or(1.0)).map_err(graph_error)?;
    Ok(BatchMethod { method: m, astar: Some(astar) })
}

/// Run a batch of shortest-path queries with `method` (GIL released).
pub(crate) fn run_shortest_paths(
    py: Python<'_>,
    p: &ironweaver_core::Projection,
    pairs: &[(u32, u32)],
    method: &BatchMethod,
    max_cost: Option<f64>,
    stats: bool,
) -> PyResult<Py<PyList>> {
    let weighted = method.method.weighted;
    let results = interrupt::released(py, interrupt::size(p), || match &method.astar {
        Some(astar) => batch::shortest_paths_astar(p, pairs, astar, max_cost),
        None => batch::shortest_paths(p, pairs, weighted, max_cost),
    })?
    .map_err(graph_error)?;
    paths_to_py(py, p, results, weighted, stats)
}

fn parse_side(direction: Option<&str>) -> PyResult<bool> {
    match direction.unwrap_or("out") {
        "out" => Ok(true),
        "in" => Ok(false),
        other => Err(PyValueError::new_err(format!("direction must be 'out' or 'in', got '{}'", other))),
    }
}

#[pymethods]
impl Projection {
    /// Build a projection from arrays, without a Vertex: node `i` has id
    /// `ids[i]`, edge `k` goes from `ids[src[k]]` to `ids[dst[k]]` with
    /// weight `weight[k]` (unweighted if None). Edges keep the order given
    /// (parallel edges in it), so the result is the same as projecting a
    /// Vertex with these nodes and edges, added in this order. `coords`
    /// ((n, d) numbers) are node coordinates, kept for A*. Arrays are numpy
    /// arrays (int64 / int32 indices, float64 / float32 numbers, read
    /// without a Python call per item) or sequences.
    #[staticmethod]
    #[pyo3(signature = (ids, src, dst, weight=None, coords=None, *, direction=None))]
    fn from_arrays(
        py: Python<'_>,
        ids: Vec<String>,
        src: &Bound<'_, PyAny>,
        dst: &Bound<'_, PyAny>,
        weight: Option<&Bound<'_, PyAny>>,
        coords: Option<&Bound<'_, PyAny>>,
        direction: Option<&str>,
    ) -> PyResult<Self> {
        let direction = Direction::parse(direction).map_err(graph_error)?;
        let src = index_array(py, src, "src")?;
        let dst = index_array(py, dst, "dst")?;
        let weight = weight.filter(|w| !w.is_none()).map(|w| weight_array(py, w, "weight")).transpose()?;
        let coords = coords.filter(|c| !c.is_none()).map(|c| coord_array(py, c)).transpose()?;
        let inner = py
            .detach(|| {
                let raw = ironweaver_core::Projection::from_edges(ids, direction, &src, &dst, weight.as_deref())?;
                let raw = match coords {
                    Some((dim, values)) => raw.with_coords(dim, values)?,
                    None => raw,
                };
                Ok(raw.finish())
            })
            .map_err(graph_error)?;
        Ok(Projection { inner, source: None, reweighted: false })
    }

    /// Change the weights of some edges in place: edge `edges[i]` gets
    /// `weights[i]`. Edges are numbered in projected order: the order given
    /// to `from_arrays`, or for `Vertex.project` the graph's edge order
    /// among the projected edges (`edge_index(edge)` finds an edge's
    /// number). The structure stays; `inf` makes an edge impassable (every
    /// search skips it), a finite weight makes it passable again. Every
    /// result is then the same as for a projection built with the new
    /// weights. Cost is proportional to the number of edges changed.
    fn set_weights(slf: &Bound<'_, Self>, edges: &Bound<'_, PyAny>, weights: &Bound<'_, PyAny>) -> PyResult<()> {
        let py = slf.py();
        let edges = index_array(py, edges, "edges")?;
        let weights = weight_array(py, weights, "weights")?;
        let mut this = slf.try_borrow_mut().map_err(|_| {
            pyo3::exceptions::PyRuntimeError::new_err(
                "set_weights: the projection is in use by another call (a query running in another thread); \
                 change weights between queries",
            )
        })?;
        this.inner.set_weights(&edges, &weights).map_err(graph_error)?;
        this.reweighted |= !edges.is_empty();
        Ok(())
    }

    /// Whether this projection is what projecting `vertex` with the same
    /// options would give now: `vertex` is the Vertex it was made from (not
    /// a copy), nothing in it changed since, and `set_weights` was not used.
    /// O(1), and conservative: any change to the graph counts, also to parts
    /// the projection leaves out. Not noticed: lists or dicts changed inside
    /// an attribute value, and outside state a callable filter reads.
    fn is_current(&self, vertex: &Bound<'_, Vertex>) -> PyResult<bool> {
        let Some(source) = &self.source else { return Ok(false) };
        let v = vertex.try_borrow()?;
        Ok(!self.reweighted && Arc::ptr_eq(&source.identity, &v.identity) && source.revision == v.revision())
    }

    /// This projection if it `is_current`, else a new one of `vertex` with
    /// the same options (weights changed with `set_weights` are read from
    /// the graph again). This projection never changes.
    fn refresh(slf: &Bound<'_, Self>, vertex: &Bound<'_, Vertex>) -> PyResult<Py<Self>> {
        let py = slf.py();
        let spec = {
            let this = slf.try_borrow()?;
            if this.is_current(vertex)? {
                return Ok(slf.clone().unbind());
            }
            let source = this.source.as_ref().ok_or_else(|| {
                PyValueError::new_err("refresh needs a projection made by Vertex.project, not from_arrays")
            })?;
            source.spec.clone_ref(py)
        };
        Py::new(py, Self::build(vertex, spec)?)
    }

    // Garbage-collector support: the saved filters are Python objects.
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        match &self.source {
            Some(s) => {
                s.spec.node_filter.traverse(&visit)?;
                s.spec.edge_filter.traverse(&visit)
            }
            None => Ok(()),
        }
    }

    fn __clear__(&mut self) {
        self.source = None;
    }

    /// The number of `edge` (an Edge of the Vertex this projection was made
    /// from) in projected order, as `set_weights` takes it. ValueError if
    /// the edge was not projected (filtered out, added or removed since);
    /// only weighted projections made by `Vertex.project` keep their edges.
    fn edge_index(&self, edge: &Bound<'_, Edge>) -> PyResult<usize> {
        let py = edge.py();
        let edge = edge.get();
        let source = self.source.as_ref().filter(|_| self.inner.is_weighted()).ok_or_else(|| {
            PyValueError::new_err(
                "edge_index needs a weighted projection made by Vertex.project (from_arrays: edges are numbered \
                 in the order given)",
            )
        })?;
        if !Arc::ptr_eq(&source.identity, &edge.vertex.try_borrow(py)?.identity) {
            return Err(PyValueError::new_err("edge belongs to another Vertex than the one projected"));
        }
        self.inner.edge_index(edge.ix).ok_or_else(|| PyValueError::new_err("edge is not in the projection"))
    }

    /// Number of nodes.
    fn node_count(&self) -> usize {
        self.inner.node_count()
    }

    fn __len__(&self) -> usize {
        self.inner.node_count()
    }

    /// Number of graph edges in the projection.
    fn edge_count(&self) -> usize {
        self.inner.edge_count()
    }

    /// "out", "in" or "both": how edges were followed when projecting
    /// ("in" reverses them, "both" makes them undirected).
    #[getter]
    fn direction(&self) -> &'static str {
        match self.inner.direction() {
            Direction::Out => "out",
            Direction::In => "in",
            Direction::Both => "both",
        }
    }

    /// Whether the projection has edge weights.
    #[getter]
    fn weighted(&self) -> bool {
        self.inner.is_weighted()
    }

    /// Number of coordinates per node (for A*), 0 without coordinates.
    #[getter]
    fn coord_dim(&self) -> usize {
        self.inner.coord_dim()
    }

    /// Node ids, in the projection's order.
    fn ids(&self) -> Vec<&str> {
        self.inner.ids().iter().map(String::as_str).collect()
    }

    fn __contains__(&self, id: &str) -> bool {
        self.inner.index_of_id(id).is_some()
    }

    /// Ids of the nodes one projected edge away: `direction="out"` follows
    /// edges forwards, `"in"` backwards. One entry per edge (parallel edges
    /// repeat a neighbour).
    #[pyo3(signature = (id, direction=None))]
    fn neighbors(&self, id: &str, direction: Option<&str>) -> PyResult<Vec<&str>> {
        let u = self.index(id, "Node")?;
        let list = if parse_side(direction)? { self.inner.out_neighbors(u) } else { self.inner.in_neighbors(u) };
        Ok(list.iter().map(|&v| self.inner.id(v)).collect())
    }

    /// Number of projected edges leaving (`"out"`) or entering (`"in"`) a node.
    #[pyo3(signature = (id, direction=None))]
    fn degree(&self, id: &str, direction: Option<&str>) -> PyResult<usize> {
        let u = self.index(id, "Node")?;
        Ok(if parse_side(direction)? { self.inner.out_degree(u) } else { self.inner.in_degree(u) })
    }

    /// Approximate memory used by the projection, in bytes (with the ids
    /// given as `nodes`, kept for `refresh`; without filter objects).
    fn memory_usage(&self) -> usize {
        let nodes = self.source.as_ref().and_then(|s| s.spec.nodes.as_deref()).unwrap_or_default();
        let kept: usize = nodes.iter().map(|id| std::mem::size_of::<String>() + id.capacity()).sum();
        self.inner.memory_usage() + kept
    }

    /// Shortest path for each (source_id, target_id) pair, in parallel.
    /// With `by_index=True`, pairs and returned nodelists use integer positions
    /// in `ids()` instead of strings. Accepts an (n, 2) integer numpy array.
    ///
    /// `method`: "dijkstra" (weights; needs a weighted projection), "astar"
    /// (weights and node coordinates) or "bfs" (edge count); None picks
    /// astar if `heuristic` or `heuristic_scale` is given, dijkstra on a
    /// weighted projection, bfs otherwise. A* estimates the remaining cost
    /// as `heuristic_scale` (default 1) times the "euclidean" (default) or
    /// "manhattan" distance to the target. Returns one entry per pair:
    /// {"nodelist": [...], "cost": c}, or None if the target is unreachable
    /// within `max_cost`. With `stats=True`, found entries also contain
    /// {"stats": {"settled": n}} (Dijkstra settled, A* expanded, BFS reached).
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (pairs, method=None, *, max_cost=None, heuristic=None, heuristic_scale=None, stats=false, by_index=false))]
    fn shortest_paths(
        &self,
        py: Python<'_>,
        pairs: &Bound<'_, PyAny>,
        method: Option<&str>,
        max_cost: Option<f64>,
        heuristic: Option<&str>,
        heuristic_scale: Option<f64>,
        stats: bool,
        by_index: bool,
    ) -> PyResult<Py<PyList>> {
        let args = AStarArgs { heuristic, scale: heuristic_scale, coords: false };
        let method = resolve_batch_method(method, self.inner.is_weighted(), Query::Pairs, args)?;
        let dense = if by_index {
            indices::pairs(py, pairs, self.inner.node_count())?
        } else {
            pairs
                .extract::<Vec<(String, String)>>()?
                .iter()
                .map(|(s, t)| Ok((self.index(s, "Root node")?, self.index(t, "Target node")?)))
                .collect::<PyResult<Vec<_>>>()?
        };
        if by_index {
            let p = &self.inner;
            let weighted = method.method.weighted;
            let paths = interrupt::released(py, interrupt::size(p), || match &method.astar {
                Some(astar) => batch::shortest_paths_astar(p, &dense, astar, max_cost),
                None => batch::shortest_paths(p, &dense, weighted, max_cost),
            })?
            .map_err(graph_error)?;
            results::paths_to_py_mode(py, p, paths, weighted, stats, true)
        } else {
            run_shortest_paths(py, &self.inner, &dense, &method, max_cost, stats)
        }
    }

    /// One search minimizing entry cost + graph cost + exit cost.
    /// Endpoint lists contain (node id, finite nonnegative cost) pairs.
    /// Duplicate endpoints use their lowest cost; empty endpoints return None.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (sources, targets, method=None, *, max_cost=None, heuristic=None, heuristic_scale=None, goal_coords=None, stats=false))]
    fn shortest_path_multi(
        &self,
        py: Python<'_>,
        sources: Vec<(String, f64)>,
        targets: Vec<(String, f64)>,
        method: Option<&str>,
        max_cost: Option<f64>,
        heuristic: Option<&str>,
        heuristic_scale: Option<f64>,
        goal_coords: Option<Vec<f64>>,
        stats: bool,
    ) -> PyResult<Py<PyAny>> {
        let selected = method.or_else(|| {
            if heuristic.is_some() || heuristic_scale.is_some() || goal_coords.is_some() {
                Some("astar")
            } else {
                Some("dijkstra")
            }
        });
        if !matches!(selected, Some("dijkstra" | "astar")) {
            return Err(PyValueError::new_err("shortest_path_multi method must be 'dijkstra' or 'astar'"));
        }
        // Dijkstra also works on unweighted projections (unit graph costs).
        let resolved = resolve_batch_method(
            selected,
            true,
            Query::Pairs,
            AStarArgs { heuristic, scale: heuristic_scale, coords: false },
        )?;
        let dense = |endpoints: &[(String, f64)], what| -> PyResult<Vec<(u32, f64)>> {
            endpoints.iter().map(|(id, c)| Ok((self.index(id, what)?, *c))).collect()
        };
        let sources = dense(&sources, "Root node")?;
        let targets = dense(&targets, "Target node")?;
        let result = interrupt::released(py, interrupt::size(&self.inner), || {
            ironweaver_core::multi_path::shortest_path_multi(
                &self.inner,
                &sources,
                &targets,
                resolved.astar.as_ref(),
                goal_coords.as_deref(),
                max_cost,
            )
        })?
        .map_err(graph_error)?;
        let Some(result) = result else {
            return Ok(py.None());
        };
        let entry = PyDict::new(py);
        entry.set_item("nodelist", result.path.nodes.iter().map(|&u| self.inner.id(u)).collect::<Vec<_>>())?;
        entry.set_item("cost", result.path.cost)?;
        entry.set_item("source", self.inner.id(result.source))?;
        entry.set_item("target", self.inner.id(result.target))?;
        if stats {
            let counters = PyDict::new(py);
            counters.set_item("settled", result.path.settled)?;
            entry.set_item("stats", counters)?;
        }
        Ok(entry.into_any().unbind())
    }

    /// Cost from each source to every node it reaches within `max_cost`
    /// (only `targets`, if given), in parallel: {source: {node: cost}}.
    #[pyo3(signature = (sources, targets=None, method=None, *, max_cost=None))]
    fn distances(
        &self,
        py: Python<'_>,
        sources: Vec<String>,
        targets: Option<Vec<String>>,
        method: Option<&str>,
        max_cost: Option<f64>,
    ) -> PyResult<Py<PyDict>> {
        let weighted = self.uses_weights(method, Query::Distances)?;
        let sources: Vec<u32> = sources.iter().map(|s| self.index(s, "Root node")).collect::<PyResult<_>>()?;
        let targets: Option<HashSet<u32>> =
            targets.map(|ts| ts.iter().map(|t| self.index(t, "Target node")).collect::<PyResult<_>>()).transpose()?;
        let p = &self.inner;
        let results =
            interrupt::released(py, interrupt::size(p), || batch::distances(p, &sources, weighted, max_cost))?
                .map_err(graph_error)?;
        distances_to_py(py, p, &sources, results, targets.as_ref(), weighted)
    }

    /// Weakly connected components (edges in either direction), as lists of
    /// ids: largest first, members in projection order.
    #[pyo3(signature = (*, by_index=false))]
    fn weakly_connected_components(&self, py: Python<'_>, by_index: bool) -> PyResult<Py<PyList>> {
        let p = &self.inner;
        let groups = interrupt::released(py, interrupt::size(p), || algo::weakly_connected_components(p))?;
        if by_index {
            Ok(PyList::new(py, &groups)?.unbind())
        } else {
            groups_to_py(py, p, &groups)
        }
    }

    /// Strongly connected components along the projection's edges, as
    /// lists of ids: largest first, members in projection order.
    #[pyo3(signature = (*, by_index=false))]
    fn strongly_connected_components(&self, py: Python<'_>, by_index: bool) -> PyResult<Py<PyList>> {
        let p = &self.inner;
        let groups = interrupt::released(py, interrupt::size(p), || algo::strongly_connected_components(p))?;
        if by_index {
            Ok(PyList::new(py, &groups)?.unbind())
        } else {
            groups_to_py(py, p, &groups)
        }
    }

    /// Node ids ordered so that every edge goes from an earlier to a later
    /// node (ties in projection order). Raises ValueError on a cycle.
    fn topological_sort(&self, py: Python<'_>) -> PyResult<Vec<&str>> {
        let p = &self.inner;
        let order = interrupt::released(py, interrupt::size(p), || algo::topological_sort(p))?.map_err(graph_error)?;
        Ok(order.iter().map(|&u| p.id(u)).collect())
    }

    /// One cycle as a list of ids (the last has an edge back to the first),
    /// or None if the projection has no cycle.
    fn find_cycle(&self, py: Python<'_>) -> PyResult<Option<Vec<&str>>> {
        let p = &self.inner;
        Ok(interrupt::released(py, interrupt::size(p), || algo::find_cycle(p))?
            .map(|c| c.iter().map(|&u| p.id(u)).collect()))
    }

    /// {id: degree / (n - 1)}, counting edges leaving ("out") or entering
    /// ("in") each node.
    #[pyo3(signature = (direction=None))]
    fn degree_centrality(&self, py: Python<'_>, direction: Option<&str>) -> PyResult<Py<PyDict>> {
        let incoming = !parse_side(direction)?;
        let p = &self.inner;
        let values = interrupt::released(py, interrupt::size(p), || algo::degree_centrality(p, incoming))?;
        per_node(py, p, &values)
    }

    /// {id: PageRank}, like networkx.pagerank. Uses the projection's
    /// weights if it has them. `personalization` ({id: weight}) biases the
    /// random jumps towards some nodes (personalized PageRank). `tol=0`
    /// runs exactly `max_iter` iterations (as LDBC Graphalytics does).
    #[pyo3(signature = (alpha=0.85, *, personalization=None, max_iter=100, tol=1e-6))]
    fn pagerank(
        &self,
        py: Python<'_>,
        alpha: f64,
        personalization: Option<HashMap<String, f64>>,
        max_iter: usize,
        tol: f64,
    ) -> PyResult<Py<PyDict>> {
        let p = &self.inner;
        let personalization = match personalization {
            None => None,
            Some(map) => {
                let mut v = vec![0.0; p.node_count()];
                for (id, weight) in map {
                    v[self.index(&id, "Node")? as usize] = weight;
                }
                Some(v)
            }
        };
        let opts = algo::PageRank { alpha, personalization, max_iter, tol };
        let ranks = interrupt::released(py, interrupt::size(p), || algo::pagerank(p, &opts))?.map_err(graph_error)?;
        per_node(py, p, &ranks)
    }

    /// {id: number of triangles through the node} (edges as undirected).
    fn triangles(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let p = &self.inner;
        let values = interrupt::released(py, interrupt::size(p), || algo::triangles(p))?;
        per_node(py, p, &values)
    }

    /// {id: local clustering coefficient}: edges as undirected (like
    /// networkx), or with `directed=True` the LDBC Graphalytics definition
    /// (directed edges among a node's in- and out-neighbours).
    #[pyo3(signature = (*, directed=false))]
    fn clustering(&self, py: Python<'_>, directed: bool) -> PyResult<Py<PyDict>> {
        let p = &self.inner;
        let values = interrupt::released(py, interrupt::size(p), || {
            if directed {
                algo::clustering_directed(p)
            } else {
                algo::clustering(p)
            }
        })?;
        per_node(py, p, &values)
    }

    /// {id: core number} (k-core decomposition, edges as undirected).
    fn core_number(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let p = &self.inner;
        let values = interrupt::released(py, interrupt::size(p), || algo::core_number(p))?;
        per_node(py, p, &values)
    }

    /// Communities by synchronous label propagation (the LDBC Graphalytics
    /// CDLP rule; deterministic), as lists of ids, largest first.
    #[pyo3(signature = (max_iter=20))]
    fn label_propagation(&self, py: Python<'_>, max_iter: usize) -> PyResult<Py<PyList>> {
        let p = &self.inner;
        let (groups, _) = interrupt::released(py, interrupt::size(p), || algo::label_propagation(p, max_iter))?;
        groups_to_py(py, p, &groups)
    }

    /// {id: hops from the nearest source} for every node reached (within
    /// `max_depth`), by parallel direction-optimizing BFS.
    #[pyo3(signature = (sources, max_depth=None))]
    fn bfs_levels(&self, py: Python<'_>, sources: Vec<String>, max_depth: Option<u32>) -> PyResult<Py<PyDict>> {
        let dense: Vec<u32> = sources.iter().map(|s| self.index(s, "Root node")).collect::<PyResult<_>>()?;
        let p = &self.inner;
        let levels = interrupt::released(py, interrupt::size(p), || algo::bfs_levels(p, &dense, max_depth))?
            .map_err(graph_error)?;
        let _gc = GcPause::new(py);
        let out = PyDict::new(py);
        for (u, &l) in levels.iter().enumerate() {
            if l != algo::NONE {
                out.set_item(p.id(u as u32), l)?;
            }
        }
        Ok(out.unbind())
    }

    /// {id: betweenness centrality}, like networkx.betweenness_centrality.
    /// `k` estimates it from `k` random sources (`seed` makes it
    /// repeatable). `weighted=None` uses the projection's weights if it has
    /// them; False counts hops.
    #[pyo3(signature = (k=None, *, normalized=true, endpoints=false, weighted=None, seed=None))]
    fn betweenness_centrality(
        &self,
        py: Python<'_>,
        k: Option<usize>,
        normalized: bool,
        endpoints: bool,
        weighted: Option<bool>,
        seed: Option<u64>,
    ) -> PyResult<Py<PyDict>> {
        let p = &self.inner;
        if k == Some(0) {
            return Err(PyValueError::new_err("k must be at least 1"));
        }
        let sources = k.map(|k| algo::sample_sources(p, k, seed.unwrap_or_else(algo::random_seed)));
        let opts = algo::Betweenness { normalized, endpoints, weighted: self.weights(weighted), sources };
        let values = interrupt::released(py, interrupt::size(p), || algo::betweenness_centrality(p, &opts))?
            .map_err(graph_error)?;
        per_node(py, p, &values)
    }

    /// {id: closeness centrality}, like networkx.closeness_centrality
    /// (distances *to* each node on a directed projection).
    #[pyo3(signature = (*, wf_improved=true, weighted=None))]
    fn closeness_centrality(&self, py: Python<'_>, wf_improved: bool, weighted: Option<bool>) -> PyResult<Py<PyDict>> {
        let p = &self.inner;
        let weighted = self.weights(weighted);
        let values =
            interrupt::released(py, interrupt::size(p), || algo::closeness_centrality(p, weighted, wf_improved))?
                .map_err(graph_error)?;
        per_node(py, p, &values)
    }

    /// {id: harmonic centrality}: the sum of 1 / distance from every node
    /// that reaches it, like networkx.harmonic_centrality.
    #[pyo3(signature = (*, weighted=None))]
    fn harmonic_centrality(&self, py: Python<'_>, weighted: Option<bool>) -> PyResult<Py<PyDict>> {
        let p = &self.inner;
        let weighted = self.weights(weighted);
        let values = interrupt::released(py, interrupt::size(p), || algo::harmonic_centrality(p, weighted))?
            .map_err(graph_error)?;
        per_node(py, p, &values)
    }

    /// Similarity of each (id, id) pair by shared neighbours (edges as
    /// undirected): "jaccard", "overlap", "common_neighbors",
    /// "adamic_adar", "resource_allocation" or "preferential_attachment".
    #[pyo3(signature = (pairs, metric="jaccard"))]
    fn similarity(&self, py: Python<'_>, pairs: Vec<(String, String)>, metric: &str) -> PyResult<Vec<f64>> {
        let metric: algo::Similarity = metric.parse().map_err(graph_error)?;
        let dense: Vec<(u32, u32)> =
            pairs.iter().map(|(a, b)| Ok((self.index(a, "Node")?, self.index(b, "Node")?))).collect::<PyResult<_>>()?;
        let p = &self.inner;
        interrupt::released(py, interrupt::size(p), || algo::similarity(p, &dense, metric))?.map_err(graph_error)
    }

    /// The `k` nodes most similar to each node (sharing at least one
    /// neighbour, score above `min_score`), best first:
    /// {id: [(other_id, score), ...]}. `ids` limits the nodes asked about;
    /// a single id returns just its list.
    #[pyo3(signature = (ids=None, k=10, *, metric="jaccard", min_score=0.0))]
    fn most_similar(
        &self,
        py: Python<'_>,
        ids: Option<&Bound<'_, PyAny>>,
        k: usize,
        metric: &str,
        min_score: f64,
    ) -> PyResult<Py<PyAny>> {
        let metric: algo::Similarity = metric.parse().map_err(graph_error)?;
        let (single, sources) = match ids {
            None => (false, None),
            Some(x) if x.is_none() => (false, None),
            Some(x) => match x.extract::<String>() {
                Ok(id) => (true, Some(vec![self.index(&id, "Node")?])),
                Err(_) => (false, Some(self.indices(&x.extract::<Vec<String>>()?, "Node")?)),
            },
        };
        let p = &self.inner;
        let results = interrupt::released(py, interrupt::size(p), || {
            algo::most_similar(p, sources.as_deref(), k, metric, min_score)
        })?
        .map_err(graph_error)?;
        let _gc = GcPause::new(py);
        let to_list = |row: &[(u32, f64)]| -> Vec<(&str, f64)> { row.iter().map(|&(v, s)| (p.id(v), s)).collect() };
        if single {
            return Ok(to_list(&results[0]).into_pyobject(py)?.into_any().unbind());
        }
        let out = PyDict::new(py);
        for (i, row) in results.iter().enumerate() {
            let u = sources.as_ref().map_or(i as u32, |s| s[i]);
            out.set_item(p.id(u), to_list(row))?;
        }
        Ok(out.into_any().unbind())
    }

    /// Communities by the Leiden algorithm (maximising modularity; edges
    /// as undirected, weighted if the projection is), as lists of ids,
    /// largest first. Every community is connected. `seed` makes the
    /// result repeatable. The algorithm runs again from its own result
    /// until that changes nothing, at most `max_iter` times.
    #[pyo3(signature = (resolution=1.0, *, randomness=0.01, max_iter=3, seed=None))]
    fn leiden(
        &self,
        py: Python<'_>,
        resolution: f64,
        randomness: f64,
        max_iter: usize,
        seed: Option<u64>,
    ) -> PyResult<Py<PyList>> {
        let p = &self.inner;
        let seed = seed.unwrap_or_else(algo::random_seed);
        let opts = algo::Leiden { resolution, randomness, max_iter, seed };
        let groups = interrupt::released(py, interrupt::size(p), || algo::leiden(p, &opts))?.map_err(graph_error)?;
        groups_to_py(py, p, &groups)
    }

    /// Modularity of a partition of the nodes into communities (iterables
    /// of ids, e.g. lists or sets; every node exactly once), like networkx.community.modularity.
    #[pyo3(signature = (communities, resolution=1.0))]
    fn modularity(&self, py: Python<'_>, communities: &Bound<'_, PyAny>, resolution: f64) -> PyResult<f64> {
        let p = &self.inner;
        let mut labels = vec![algo::NONE; p.node_count()];
        for (c, members) in communities.try_iter()?.enumerate() {
            for id in members?.try_iter()? {
                let id: String = id?.extract()?;
                let u = self.index(&id, "Node")? as usize;
                if labels[u] != algo::NONE {
                    return Err(PyValueError::new_err(format!("node '{}' is in more than one community", id)));
                }
                labels[u] = c as u32;
            }
        }
        if let Some(u) = labels.iter().position(|&l| l == algo::NONE) {
            return Err(PyValueError::new_err(format!("node '{}' is in no community", p.id(u as u32))));
        }
        interrupt::released(py, interrupt::size(p), || algo::modularity(p, &labels, resolution))?.map_err(graph_error)
    }

    /// Edges of a minimum spanning forest (edges as undirected, weighted
    /// by the projection's weights, 1 if unweighted), as (id, id, weight);
    /// `maximum=True` for the heaviest forest.
    #[pyo3(signature = (*, maximum=false))]
    fn minimum_spanning_tree(&self, py: Python<'_>, maximum: bool) -> PyResult<Vec<(&str, &str, f64)>> {
        let p = &self.inner;
        let edges = interrupt::released(py, interrupt::size(p), || algo::spanning_forest(p, maximum))?;
        Ok(edges.into_iter().map(|(a, b, w)| (p.id(a), p.id(b), w)).collect())
    }

    /// {id: embedding} by FastRP (fast random projection): nodes with
    /// similar neighbourhoods get similar vectors. Follows the
    /// projection's edges (project with direction="both" for undirected).
    #[pyo3(signature = (
        dimension=128,
        *,
        iteration_weights=vec![0.0, 1.0, 1.0],
        self_influence=0.0,
        normalization_strength=0.0,
        seed=None
    ))]
    fn fastrp(
        &self,
        py: Python<'_>,
        dimension: usize,
        iteration_weights: Vec<f64>,
        self_influence: f64,
        normalization_strength: f64,
        seed: Option<u64>,
    ) -> PyResult<Py<PyDict>> {
        let p = &self.inner;
        let opts = algo::FastRP {
            dimension,
            iteration_weights,
            self_influence,
            normalization_strength,
            seed: seed.unwrap_or_else(algo::random_seed),
        };
        let values = interrupt::released(py, interrupt::size(p), || algo::fastrp(p, &opts))?.map_err(graph_error)?;
        rows_to_py(py, p, &values, dimension)
    }

    /// node2vec random walks (lists of ids), `walks_per_node` from each
    /// source (every node by default): `p` > 1 makes going back less
    /// likely, `q` > 1 keeps walks local, `q` < 1 pushes them outwards.
    /// Weighted if the projection is.
    #[pyo3(signature = (walk_length=80, walks_per_node=10, *, p=1.0, q=1.0, sources=None, seed=None))]
    #[allow(clippy::too_many_arguments)]
    fn node2vec_walks(
        &self,
        py: Python<'_>,
        walk_length: usize,
        walks_per_node: usize,
        p: f64,
        q: f64,
        sources: Option<Vec<String>>,
        seed: Option<u64>,
    ) -> PyResult<Py<PyList>> {
        let starts = sources.map(|s| self.indices(&s, "Root node")).transpose()?;
        let opts = algo::Node2Vec { walk_length, walks_per_node, p, q, seed: seed.unwrap_or_else(algo::random_seed) };
        let proj = &self.inner;
        let walks =
            interrupt::released(py, interrupt::size(proj), || algo::node2vec_walks(proj, starts.as_deref(), &opts))?
                .map_err(graph_error)?;
        groups_to_py(py, proj, &walks)
    }

    /// Up to `k` shortest loopless paths from `source` to `target`,
    /// cheapest first: [{"nodelist": [...], "cost": c}, ...]. `method` as
    /// in shortest_paths.
    #[pyo3(signature = (source, target, k, method=None))]
    fn k_shortest_paths(
        &self,
        py: Python<'_>,
        source: &str,
        target: &str,
        k: usize,
        method: Option<&str>,
    ) -> PyResult<Py<PyList>> {
        let weighted = self.uses_weights(method, Query::Other)?;
        let (s, t) = (self.index(source, "Root node")?, self.index(target, "Target node")?);
        let p = &self.inner;
        let paths = interrupt::released(py, interrupt::size(p), || algo::k_shortest_paths(p, s, t, k, weighted))?
            .map_err(graph_error)?;
        paths_to_py(py, p, paths.into_iter().map(Some).collect(), weighted, false)
    }

    fn __repr__(&self) -> String {
        format!(
            "Projection(nodes={}, edges={}, direction='{}', weighted={})",
            self.inner.node_count(),
            self.inner.edge_count(),
            self.direction(),
            if self.inner.is_weighted() { "True" } else { "False" }
        )
    }
}
