//! Sandbox values flowing OUT to the host: [`DecodedArena`] turns one
//! message's node arena into Python objects.

use std::{
    collections::{HashMap, hash_map::Entry},
    mem,
    sync::{Arc, OnceLock},
};

use monty_types::{
    BuiltinsFunctions, MontyException, MontyObject,
    unstable::{self, ClassEq, ClassHash, ClassTypeNode, MontyGraph, MontyNode, NodeId},
};
use pyo3::{
    exceptions::{PyRecursionError, PyValueError},
    prelude::*,
    sync::PyOnceLock,
    types::{PyBool, PyBytes, PyComplex, PyDate, PyDelta, PyDict, PyFrozenSet, PyList, PySet, PyString, PyTuple},
};

use super::{
    class_instance::{ClassHeader, InstanceStore, PyMontyClassProxy, PyMontyClassTypeProxy},
    convert::{
        PyMontyFileHandle, get_decimal_type, get_pure_posix_path, host_type_object, import_builtins,
        monty_datetime_to_py, monty_time_to_py, monty_timezone_to_py,
    },
    exceptions::exc_monty_to_py,
    external_module::PyExternalModule,
    named_tuple::monty_named_tuple_type,
    proxy_hash::hash_reachable_proxies,
    std_type_proxy::{PyMontyStdTypeProxy, StdTypeRef},
};

/// The most key comparison work CPython may do while one arena's dicts and sets
/// are built, about 10 ms of colliding `int` keys.
///
/// The sandbox hashes `int`s by their bits but CPython reduces them modulo
/// `2**61 - 1`, so keys like `k * (2**61 - 1)` are free to build in the sandbox
/// yet all collide on the host, where inserting n of them costs O(n²).
/// Each comparison is weighted by the key's [`KeySize::compare`].
const MAX_KEY_COLLISIONS: u64 = 1 << 20;

/// The expanded key size every arena may hash, whatever its size (about 100 ms).
///
/// The arena keeps sharing, so `a = (a, a)` nested 40 deep is 41 tuple nodes, but
/// CPython before 3.14 does not cache tuple hashes and walks all 2⁴⁰ leaves.
const MIN_KEY_HASH_BUDGET: u64 = 1 << 24;

/// Expanded key size each unit of the arena's own size (see [`own_size`]) adds to
/// [`MIN_KEY_HASH_BUDGET`], so unshared keys, which expand to no more than the
/// arena itself, always fit.
const KEY_HASH_BUDGET_PER_UNIT: u64 = 4;

/// How deeply a dict or set key may nest tuples and namedtuples.
///
/// CPython's tuple hash recurses once per level, with no guard before 3.15, at around 100 bytes of native stack
/// each: this limit keeps a key to a few tens of KiB, whatever stack the converting thread has.
/// The sandbox caches tuple hashes, and a leaf-first list exports each level before the next, so it can send a
/// tuple nested far deeper. Dataclass instances do not count: their hashes are computed without recursion.
const MAX_KEY_HASH_DEPTH: u32 = 200;

/// How deeply two dict or set keys that share a hash may nest values that `==` recurses through.
///
/// Inserting the second runs `==`, which recurses once per level through tuples, lists, dicts, sets and compared
/// dataclass fields, bounded before CPython 3.14 by a call count and not by the stack the converting thread has.
/// Keys with distinct hashes are never compared, so they may nest to any depth.
const MAX_KEY_COMPARE_DEPTH: u32 = 100;

/// Converts one value to a native Python object. A class instance found in
/// `store` resolves to the ORIGINAL wrapped object (identity preserved);
/// otherwise it becomes a read-only `MontyClassProxy`.
pub fn monty_to_py(py: Python<'_>, value: &MontyObject, store: &InstanceStore) -> PyResult<Py<PyAny>> {
    let (graph, root) = unstable::graph_parts(value);
    Ok(DecodedArena::new(py, graph, store)?.get(py, root))
}

/// One message's arena as Python objects.
///
/// Every node is converted once, in arena order (a loop, not a recursion, so
/// nesting depth costs no native stack), so a node referenced twice (a shared
/// sub-object, an argument passed twice) is one Python object. A class node
/// resolves to the registered class or one `MontyClassTypeProxy` shared by
/// every instance of it.
pub struct DecodedArena {
    built: Built,
}

/// The objects built for an arena's nodes, by index, released last node first.
///
/// A node's children have lower indices, so in that order each release frees at most one object.
/// Released first node first, the last reference to the top of a deep chain would free the whole chain in one
/// recursive deallocation: after a failed conversion, or for nodes that no root reaches.
struct Built(Vec<Py<PyAny>>);

impl Drop for Built {
    fn drop(&mut self) {
        while self.0.pop().is_some() {}
    }
}

impl DecodedArena {
    /// Decodes every node of `graph`.
    pub fn new(py: Python<'_>, graph: &MontyGraph, store: &InstanceStore) -> PyResult<Self> {
        let mut decoder = Decoder {
            py,
            graph,
            store,
            built: Built(Vec::with_capacity(graph.len())),
            namedtuple_headers: HashMap::new(),
            classes: HashMap::new(),
            host_objects: Vec::with_capacity(graph.len()),
            from_store: false,
            key_sizes: Vec::with_capacity(graph.len()),
            key_collisions: 0,
            key_hash_work: 0,
            key_hash_budget: MIN_KEY_HASH_BUDGET.max(KEY_HASH_BUDGET_PER_UNIT.saturating_mul(arena_size(graph))),
        };
        for node in graph.nodes() {
            let obj = decoder.decode(node)?;
            decoder.built.0.push(obj);
            let holds = decoder.holds_host_objects(node);
            decoder.host_objects.push(holds);
            let size = KeySize::of(node, graph, &decoder.key_sizes, &decoder.host_objects);
            decoder.key_sizes.push(size);
        }
        Ok(Self { built: decoder.built })
    }

    /// The object for `id`, which the arena's validation put in range.
    #[must_use]
    pub fn get(&self, py: Python<'_>, id: NodeId) -> Py<PyAny> {
        self.built.0[id.index()].clone_ref(py)
    }
}

/// The forward pass over one arena.
struct Decoder<'a, 'py> {
    py: Python<'py>,
    graph: &'a MontyGraph,
    store: &'a InstanceStore,
    /// The type name and field names as Python objects, built once per distinct
    /// pair so every instance of a type in this arena shares them.
    namedtuple_headers: HashMap<(&'a str, &'a [String]), NamedTupleHeader>,
    /// Each class node's header and eager attrs, built once and shared by
    /// its proxies so their cost does not scale with the instance count.
    classes: HashMap<NodeId, (Arc<ClassHeader>, Py<PyDict>)>,
    /// Whether each decoded node reaches a host object; see
    /// [`holds_host_objects`](Self::holds_host_objects).
    host_objects: Vec<bool>,
    /// Set by `decode` when the node resolved to a registered host object.
    from_store: bool,
    /// Each decoded node's [`KeySize`], by index.
    key_sizes: Vec<KeySize>,
    /// Key comparison work charged so far against [`MAX_KEY_COLLISIONS`].
    key_collisions: u64,
    /// Expanded size of the keys hashed so far, charged against `key_hash_budget`.
    key_hash_work: u64,
    /// The expanded key size this arena may hash: see [`MIN_KEY_HASH_BUDGET`].
    key_hash_budget: u64,
    /// Objects built so far, one per node decoded. The last field, so that the class attrs above, which hold
    /// built objects, are released before it.
    built: Built,
}

/// A namedtuple's type name and field names, as passed to `MontyNamedTuple`.
type NamedTupleHeader = (Py<PyString>, Py<PyTuple>);

impl<'a> Decoder<'a, '_> {
    /// Converts one node; every child id is lower, so already built.
    fn decode(&mut self, node: &'a MontyNode) -> PyResult<Py<PyAny>> {
        let py = self.py;
        match node {
            MontyNode::None => Ok(py.None()),
            MontyNode::Ellipsis => Ok(py.Ellipsis()),
            MontyNode::NotImplemented => Ok(import_builtins(py)?.getattr(py, "NotImplemented")?),
            MontyNode::Bool(b) => Ok(PyBool::new(py, *b).to_owned().into_any().unbind()),
            MontyNode::Int(i) => Ok(i.into_pyobject(py)?.clone().into_any().unbind()),
            MontyNode::BigInt(bi) => Ok(bi.into_pyobject(py)?.clone().into_any().unbind()),
            MontyNode::Float(f) => Ok(f.into_pyobject(py)?.clone().into_any().unbind()),
            MontyNode::Complex(c) => Ok(PyComplex::from_doubles(py, c.real, c.imag).into_any().unbind()),
            MontyNode::String(s) => Ok(PyString::new(py, s).into_any().unbind()),
            MontyNode::Bytes(b) => Ok(PyBytes::new(py, b).into_any().unbind()),
            MontyNode::List(items) => Ok(PyList::new(py, self.children(items))?.into_any().unbind()),
            MontyNode::Tuple(items) => Ok(PyTuple::new(py, self.children(items))?.into_any().unbind()),
            MontyNode::NamedTuple {
                type_name,
                field_names,
                values,
            } => {
                // one shared `MontyNamedTuple` class rather than a class per
                // type, so the sandbox cannot make the host build classes
                let (type_name, field_names) = self.namedtuple_header(type_name, field_names)?;
                let values = PyTuple::new(py, self.children(values))?;
                let instance = monty_named_tuple_type(py)?.call1((type_name, field_names, values))?;
                Ok(instance.unbind())
            }
            MontyNode::Dict(pairs) => {
                self.charge_key_collisions(pairs.iter().map(|(key, _)| *key))?;
                let dict = PyDict::new(py);
                for (key, value) in pairs {
                    dict.set_item(self.child(*key), self.child(*value))?;
                }
                Ok(dict.into_any().unbind())
            }
            MontyNode::Set(items) => {
                self.charge_key_collisions(items.iter().copied())?;
                let set = PySet::empty(py)?;
                for item in items {
                    set.add(self.child(*item))?;
                }
                Ok(set.into_any().unbind())
            }
            MontyNode::FrozenSet(items) => {
                self.charge_key_collisions(items.iter().copied())?;
                Ok(PyFrozenSet::new(py, self.children(items))?.into_any().unbind())
            }
            // the exception instance as a value (not raised)
            MontyNode::Exception { exc_type, arg } => {
                let exc = exc_monty_to_py(py, MontyException::new(*exc_type, arg.clone()));
                Ok(exc.into_value(py).into_any())
            }
            MontyNode::Date(date) => PyDate::new(py, date.year, date.month, date.day)
                .map(Bound::into_any)
                .map(Bound::unbind),
            MontyNode::DateTime(datetime) => monty_datetime_to_py(py, datetime),
            MontyNode::Time(time) => monty_time_to_py(py, time),
            MontyNode::TimeDelta(delta) => PyDelta::new(py, delta.days, delta.seconds, delta.microseconds, true)
                .map(Bound::into_any)
                .map(Bound::unbind),
            MontyNode::TimeZone(timezone) => monty_timezone_to_py(py, timezone),
            // a data type resolves to the host class; anything else is a proxy
            MontyNode::Type(t) => match host_type_object(py, *t)? {
                Some(ty) => Ok(ty),
                None => std_type_proxy(py, StdTypeRef::Type(*t)),
            },
            // `type` is the one builtin function on the host-class allowlist; every
            // other one crosses as a proxy carrying its name, never the host's callable
            MontyNode::BuiltinFunction(BuiltinsFunctions::Type) => import_builtins(py)?.getattr(py, "type"),
            MontyNode::BuiltinFunction(f) => std_type_proxy(py, StdTypeRef::Function(*f)),
            // a registered host class resolves to the original class object,
            // anything else to a read-only `MontyClassTypeProxy`
            MontyNode::ClassType(class) => {
                if let Some(class) = self.store.get_class(py, &class.id)? {
                    self.from_store = true;
                    Ok(class)
                } else {
                    // this node's id: nodes decode in order
                    let id = NodeId(u32::try_from(self.built.0.len()).expect("arena node ids fit in u32"));
                    let (class_type, attributes) = self.class_parts(id)?;
                    let proxy = PyMontyClassTypeProxy { class_type, attributes };
                    Ok(Py::new(py, proxy)?.into_any())
                }
            }
            // the original object when its id is registered, else a
            // read-only proxy keeping the ids so it can cross back
            MontyNode::ClassInstance {
                class_type,
                instance_id,
                attrs,
            } => {
                if let Some(wrapper) = self.store.get(py, instance_id)? {
                    self.from_store = true;
                    wrapper.bind(py).getattr("value").map(Bound::unbind)
                } else {
                    let (class_type, class_attributes) = self.class_parts(*class_type)?;
                    let proxy = PyMontyClassProxy {
                        class_type,
                        instance_id: *instance_id,
                        attributes: self.attrs_dict(attrs)?,
                        class_attributes,
                        hash: OnceLock::new(),
                        holds_host_objects: attrs.iter().any(|(_, value)| self.host_objects[value.index()]),
                    };
                    Ok(Py::new(py, proxy)?.into_any())
                }
            }
            // a host module comes back as an `ExternalModule` with the id it imported with
            MontyNode::Module { id, attrs, .. } => {
                let attrs = self.attrs_dict(attrs)?;
                let module = PyExternalModule::new(py, attrs.bind(py), None, *id)?;
                Ok(Py::new(py, module)?.into_any())
            }
            MontyNode::Path(p) => Ok(get_pure_posix_path(py)?.call1((p,))?.into_any().unbind()),
            // The worker's text is untrusted; a malformed one raises from the
            // host's own `Decimal()` rather than panicking here.
            MontyNode::Decimal(d) => Ok(get_decimal_type(py)?.call1((d,))?.into_any().unbind()),
            // a sandbox file is not an OS file, so it decodes to a
            // `MontyFileHandle` exposing `path`, `mode` and `position`
            MontyNode::FileHandle(handle) => Ok(Py::new(py, PyMontyFileHandle::from_inner(handle.clone()))?.into_any()),
            // output-only nodes become their text
            MontyNode::Repr(s) | MontyNode::Cycle(s) => Ok(PyString::new(py, s).into_any().unbind()),
            // function nodes belong to the name-lookup protocol; one reaching
            // an output value decodes to its name
            MontyNode::Function { name, .. } => Ok(PyString::new(py, name).into_any().unbind()),
        }
    }

    /// Whether the node just decoded reaches a registered host object, whose
    /// `__eq__` and `__hash__` are host code. Containers inherit it from their
    /// children; class proxies stop it, since they compare by id when holding one.
    fn holds_host_objects(&mut self, node: &MontyNode) -> bool {
        let from_store = mem::take(&mut self.from_store);
        let mut holds = from_store;
        if !from_store && !matches!(node, MontyNode::ClassInstance { .. } | MontyNode::ClassType(_)) {
            node.for_each_child(|id| holds |= self.host_objects[id.index()]);
        }
        holds
    }

    /// The object built for a child node.
    fn child(&self, id: NodeId) -> Py<PyAny> {
        self.built.0[id.index()].clone_ref(self.py)
    }

    /// The objects built for a node's children, in order.
    fn children(&self, ids: &[NodeId]) -> Vec<Py<PyAny>> {
        ids.iter().map(|id| self.child(*id)).collect()
    }

    /// Charges the work CPython does hashing `keys` and inserting them into one
    /// dict or set, failing once the arena exceeds its budgets.
    ///
    /// A key nested past [`MAX_KEY_HASH_DEPTH`] is rejected before it is hashed, and one nested past
    /// [`MAX_KEY_COMPARE_DEPTH`] before it is compared with a key of the same hash.
    /// Hashing a key is charged its [`KeySize::hash`], before it is hashed. The
    /// dataclass proxies it holds are hashed first, without recursion. Each
    /// key is compared with every earlier key of the same hash, which costs at
    /// most its [`KeySize::compare`], charged per earlier key. Each key is hashed
    /// once more than the insertion does. Attr dicts are not charged: their keys
    /// are `str`, whose hash is salted.
    fn charge_key_collisions(&mut self, keys: impl Iterator<Item = NodeId>) -> PyResult<()> {
        let mut seen: HashMap<isize, u64> = HashMap::new();
        for key in keys {
            let size = self.key_sizes[key.index()];
            if size.hash_depth > MAX_KEY_HASH_DEPTH {
                return Err(PyRecursionError::new_err(
                    "maximum recursion depth exceeded while hashing a dict or set key",
                ));
            }
            self.key_hash_work = self.key_hash_work.saturating_add(size.hash);
            if self.key_hash_work > self.key_hash_budget {
                return Err(PyValueError::new_err(
                    "dict or set keys nest too many shared values to hash",
                ));
            }
            let key = self.built.0[key.index()].bind(self.py);
            hash_reachable_proxies(key)?;
            // an unhashable key is left for the insertion to reject with its own message
            let Ok(hash) = key.hash() else {
                continue;
            };
            let earlier = seen.entry(hash).or_default();
            // the insertion compares this key with the earlier ones, to its full depth if they are equal that far
            if *earlier > 0 && size.compare_depth > MAX_KEY_COMPARE_DEPTH {
                return Err(PyRecursionError::new_err(
                    "maximum recursion depth exceeded while comparing dict or set keys",
                ));
            }
            self.key_collisions = self.key_collisions.saturating_add(earlier.saturating_mul(size.compare));
            *earlier += 1;
            if self.key_collisions > MAX_KEY_COLLISIONS {
                return Err(PyValueError::new_err("too many hash collisions among dict or set keys"));
            }
        }
        Ok(())
    }

    /// Attr pairs as a Python dict, skipping non-string keys: hosts and the
    /// sandbox only produce string attr names, so anything else is not
    /// representable.
    fn attrs_dict(&self, attrs: &[(NodeId, NodeId)]) -> PyResult<Py<PyDict>> {
        let dict = PyDict::new(self.py);
        for (key, value) in attrs {
            if let MontyNode::String(name) = self.graph.node(*key) {
                dict.set_item(name, self.child(*value))?;
            }
        }
        Ok(dict.unbind())
    }

    /// The shared header and eager attrs of class node `id`, built on first use.
    fn class_parts(&mut self, id: NodeId) -> PyResult<(Arc<ClassHeader>, Py<PyDict>)> {
        let py = self.py;
        if let Some((header, attrs)) = self.classes.get(&id) {
            return Ok((Arc::clone(header), attrs.clone_ref(py)));
        }
        let MontyNode::ClassType(class) = self.graph.node(id) else {
            unreachable!("the arena's validation makes class_type a ClassType node")
        };
        let header = Arc::new(class_header(class));
        let attrs = self.attrs_dict(&class.attrs)?;
        self.classes.insert(id, (Arc::clone(&header), attrs.clone_ref(py)));
        Ok((header, attrs))
    }

    /// The type name and field names of a namedtuple as Python objects, shared
    /// by every instance with the same pair in this arena.
    fn namedtuple_header(&mut self, type_name: &'a str, field_names: &'a [String]) -> PyResult<NamedTupleHeader> {
        let py = self.py;
        let (name, fields) = match self.namedtuple_headers.entry((type_name, field_names)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert((
                PyString::new(py, type_name).unbind(),
                PyTuple::new(py, field_names)?.unbind(),
            )),
        };
        Ok((name.clone_ref(py), fields.clone_ref(py)))
    }
}

/// The [`own_size`] of every node in `graph`: an unshared key expands to no more.
fn arena_size(graph: &MontyGraph) -> u64 {
    graph
        .nodes()
        .iter()
        .fold(0, |size, node| size.saturating_add(own_size(node)))
}

/// How much CPython may walk to hash a key or to compare it with another, both
/// counted with sharing undone (see [`own_size`] for each node's share).
#[derive(Debug, Clone, Copy)]
struct KeySize {
    /// What hashing walks: tuples, frozensets and instance attrs. Hashing stops
    /// at a list, dict or set, which are unhashable.
    hash: u64,
    /// What `==` walks, lists, dicts and sets included: a dataclass proxy's
    /// `==` compares every field, while its hash may skip the unhashable ones.
    compare: u64,
    /// How deeply CPython's tuple hash recurses, checked against [`MAX_KEY_HASH_DEPTH`].
    /// A frozenset hashes its items' stored hashes and an instance returns its cached hash, so neither recurses.
    hash_depth: u32,
    /// How deeply `==` recurses natively, checked against [`MAX_KEY_COMPARE_DEPTH`]: through every container and
    /// through the fields of an instance compared by them.
    compare_depth: u32,
}

impl KeySize {
    /// The size of `node`, given `sizes` of the nodes before it and
    /// `host_objects` up to and including it. Class and module attrs are not
    /// counted: their proxies compare and hash by id, as do instances whose
    /// fields are not compared.
    fn of(node: &MontyNode, graph: &MontyGraph, sizes: &[Self], host_objects: &[bool]) -> Self {
        let own = own_size(node);
        let leaf = Self {
            hash: own,
            compare: own,
            hash_depth: 1,
            compare_depth: 1,
        };
        let add = |size: Self, id: &NodeId| {
            let child = sizes[id.index()];
            Self {
                hash: size.hash.saturating_add(child.hash),
                compare: size.compare.saturating_add(child.compare),
                hash_depth: size.hash_depth.max(child.hash_depth.saturating_add(1)),
                compare_depth: size.compare_depth.max(child.compare_depth.saturating_add(1)),
            }
        };
        match node {
            MontyNode::Tuple(items) => items.iter().fold(leaf, add),
            MontyNode::FrozenSet(items) => Self {
                hash_depth: 1,
                ..items.iter().fold(leaf, add)
            },
            MontyNode::NamedTuple { values, .. } => values.iter().fold(leaf, add),
            MontyNode::ClassInstance { class_type, attrs, .. } => {
                let MontyNode::ClassType(class) = graph.node(*class_type) else {
                    unreachable!("the arena's validation makes class_type a ClassType node")
                };
                // mirrors `PyMontyClassProxy`: only a field-compared instance
                // without host objects walks its fields, and only a hashable one hashes them
                let holds_host_objects =
                    host_objects[sizes.len()] || attrs.iter().any(|(_, value)| host_objects[value.index()]);
                if holds_host_objects || !matches!(class.eq, ClassEq::Fields(_)) {
                    leaf
                } else {
                    let fields = attrs.iter().fold(leaf, |size, (_, value)| add(size, value));
                    if class.hash == ClassHash::Unhashable {
                        Self {
                            compare: fields.compare,
                            compare_depth: fields.compare_depth,
                            ..leaf
                        }
                    } else {
                        Self {
                            hash_depth: 1,
                            ..fields
                        }
                    }
                }
            }
            MontyNode::List(items) | MontyNode::Set(items) => {
                let compared = items.iter().fold(leaf, add);
                Self {
                    compare: compared.compare,
                    compare_depth: compared.compare_depth,
                    ..leaf
                }
            }
            MontyNode::Dict(pairs) => {
                let compared = pairs.iter().fold(leaf, |size, (key, value)| add(add(size, key), value));
                Self {
                    compare: compared.compare,
                    compare_depth: compared.compare_depth,
                    ..leaf
                }
            }
            _ => leaf,
        }
    }
}

/// One for the node plus one per 8 bytes of payload, since CPython hashes and
/// compares a big `int` digit by digit and compares text byte by byte.
fn own_size(node: &MontyNode) -> u64 {
    let payload_bytes = match node {
        MontyNode::BigInt(bi) => bi.bits().div_ceil(8),
        MontyNode::String(s) | MontyNode::Decimal(s) | MontyNode::Path(s) => s.len() as u64,
        MontyNode::Bytes(b) => b.len() as u64,
        _ => 0,
    };
    1 + payload_bytes / 8
}

/// A [`PyMontyStdTypeProxy`] standing for `inner`, as a Python object.
fn std_type_proxy(py: Python<'_>, inner: StdTypeRef) -> PyResult<Py<PyAny>> {
    Ok(Py::new(py, PyMontyStdTypeProxy { inner })?.into_any())
}

/// The class as a proxy records it: the node's header without its attrs,
/// which the proxy keeps as a Python dict.
fn class_header(class: &ClassTypeNode) -> ClassHeader {
    ClassHeader {
        name: class.name.clone(),
        id: class.id,
        host_defined: class.host_defined,
        is_dataclass: class.is_dataclass,
        eq: class.eq.clone(),
        hash: class.hash.clone(),
        unhashable_message: PyOnceLock::new(),
    }
}
