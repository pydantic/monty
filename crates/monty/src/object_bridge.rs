//! Interpreter-side bridge for the boundary value types in `monty-types`:
//! export of VM `Value`s into a [`MontyGraph`] arena, import of an arena
//! back into heap values, and the [`MontyType`] ↔ [`Type`] mirror. The
//! types themselves (and their pure methods) are defined in `monty-types`.
//!
//! Export memoizes heap objects per message, so a sub-object reachable twice
//! is one node referenced twice and the arena is O(heap objects) rather than
//! O(paths). Import is one forward pass because a node's children precede it.

use std::mem;

use ahash::{AHashMap, AHashSet};
use monty_types::{
    CallArgs, InvalidInputError, MontyComplex, MontyDateTime, MontyFileHandle, MontyObject, MontyTime, MontyTimeZone,
    MontyType, MontyUuid,
    unstable::{self, ClassEq, ClassHash, ClassTypeNode, MontyGraph, MontyNode, NodeId},
};

use crate::{
    builtins::Builtins,
    bytecode::VM,
    defer_drop,
    exception_private::{PyException, RunError, RunResult, SimpleException},
    heap::{DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput, HeapReader},
    intern::StringId,
    modules::dataclasses,
    types::{
        Complex, HostClass, HostClassType, LongInt, Module, NamedTuple, OpenFile, Path, PyTrait, TimeZone, Tuple,
        TupleVec, Type,
        bytes::Bytes,
        date as date_type, datetime as datetime_type, decimal as decimal_type,
        decimal::py as py_decimal,
        dict::Dict,
        instance::{class_defines, class_defines_not_none, class_name},
        list::List,
        set::{FrozenSet, Set},
        time as time_type, timedelta as timedelta_type,
    },
    value::{EitherStr, Value},
};

/// Crate-internal conversions between a single [`MontyObject`] and a VM `Value`.
///
/// `MontyObject` is defined in `monty-types`; building one from a heap `Value`
/// (and back) requires the VM, so the conversions stay here as a `pub(crate)`
/// extension trait. Multi-value messages use [`GraphExporter`] and
/// [`MontyGraphExt::to_values`] directly so their values share one arena.
pub(crate) trait MontyObjectExt: Sized {
    /// Exports a `Value` into its own arena, taking ownership of the `Value`
    /// and dropping it via `drop_with`. Fails only with a resource limit hit
    /// during export, where a user `__repr__` can run (see [`GraphExporter::finish`]);
    /// callers outside the run loop wrap it in [`VM::export_on_clock`].
    fn export(value: Value, vm: &mut VM<'_>) -> RunResult<Self>;

    /// Imports this value into the heap. Fails with `InvalidInputError` on
    /// output-only nodes (`Repr`, `Cycle`), on a sandbox class or instance
    /// whose sandbox object no longer exists, and on malformed input; a
    /// memory overshoot is caught at the next soft-limit checkpoint, not here.
    fn to_value(self, vm: &mut VM<'_>) -> Result<Value, InvalidInputError>;
}

impl MontyObjectExt for MontyObject {
    fn export(value: Value, vm: &mut VM<'_>) -> RunResult<Self> {
        let mut exporter = GraphExporter::new();
        let root = exporter.push_owned(value, vm);
        let graph = exporter.finish(vm)?;
        Ok(unstable::object_from_graph(graph, root).expect("exported root is valid"))
    }

    fn to_value(self, vm: &mut VM<'_>) -> Result<Value, InvalidInputError> {
        let (graph, root) = unstable::into_graph_parts(self);
        let mut values = graph.to_values(vm)?;
        // `None` is an immediate, so swapping it in leaves nothing to release.
        let root = mem::replace(&mut values[root.index()], Value::None);
        values.drop_with(vm);
        Ok(root)
    }
}

/// Crate-internal import of a whole arena.
pub(crate) trait MontyGraphExt {
    /// Imports every node into the heap, in order, returning one owned
    /// `Value` per node (so a root is `values[id.index()]`). The caller owns
    /// the vector and must `drop_with` it. Fails as
    /// [`MontyObjectExt::to_value`] does, releasing everything built so far.
    fn to_values(self, vm: &mut VM<'_>) -> Result<Vec<Value>, InvalidInputError>;
}

impl MontyGraphExt for MontyGraph {
    fn to_values(self, vm: &mut VM<'_>) -> Result<Vec<Value>, InvalidInputError> {
        let nodes = self.into_nodes();
        // A host-defined class node imports as a type object; a `ClassInstance`
        // of it needs the node's data to build a `HostClass`, so keep it by id.
        let host_classes: AHashMap<NodeId, Box<ClassTypeNode>> = nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| match node {
                MontyNode::ClassType(class) if class.host_defined => {
                    Some((NodeId(u32::try_from(index).expect("arena ids fit u32")), class.clone()))
                }
                _ => None,
            })
            .collect();
        let mut guard = DropGuard::new(Vec::with_capacity(nodes.len()), vm);
        let (values, vm) = guard.as_parts_mut();
        for node in nodes {
            let value = import_node(node, values, &host_classes, vm)?;
            values.push(value);
        }
        Ok(guard.into_inner())
    }
}

/// Builds the arena for one outgoing message: the final value, or every
/// argument of a call. One exporter per message is what lets an object
/// reachable from two arguments cross once.
pub(crate) struct GraphExporter {
    /// The arena under construction.
    graph: MontyGraph,
    /// The node of every finished heap object, reused on a second reference.
    memo: AHashMap<HeapId, NodeId>,
    /// Objects on the current descent; a reference back to one becomes a
    /// [`MontyNode::Cycle`] leaf rather than infinite recursion.
    in_progress: AHashSet<HeapId>,
    /// A reference to every memoized object, released by [`finish`](Self::finish):
    /// a user `__repr__` run by [`repr_node`](Self::repr_node) can free an exported object
    /// mid-message, and a new object in the reused slot would inherit its node.
    pinned: Vec<Value>,
    /// The first resource error from a buffer copy or user `__repr__`.
    /// Once set, no more user code runs and `finish` returns it after releasing pinned references.
    error: Option<RunError>,
}

impl GraphExporter {
    pub(crate) fn new() -> Self {
        Self {
            graph: MontyGraph::new(),
            memo: AHashMap::new(),
            in_progress: AHashSet::new(),
            pinned: Vec::new(),
            error: None,
        }
    }

    /// Exports an owned value, dropping it, and returns its node.
    pub(crate) fn push_owned(&mut self, value: Value, vm: &mut VM<'_>) -> NodeId {
        let id = self.push(&value, vm);
        value.drop_with(vm);
        id
    }

    /// Appends a node the caller built; nothing is memoized.
    pub(crate) fn push_node(&mut self, node: MontyNode) -> NodeId {
        self.graph.push(node)
    }

    /// The finished arena, releasing the pins on the memoized objects.
    ///
    /// Propagates resource failures from copying buffers or running user `__repr__`,
    /// so a resource limit ends the run rather than becoming a repr string.
    pub(crate) fn finish(self, vm: &mut VM<'_>) -> RunResult<MontyGraph> {
        self.pinned.drop_with(vm);
        match self.error {
            Some(err) => Err(err),
            None => Ok(self.graph),
        }
    }

    /// Records `id`'s node in the memo and pins the object until `finish`.
    fn memoize(&mut self, id: HeapId, node_id: NodeId, vm: &VM<'_>) {
        vm.heap.inc_ref(id);
        self.pinned.push(Value::Ref(id));
        self.memo.insert(id, node_id);
    }

    /// Exports a borrowed value and returns its node. Non-`Ref` values need
    /// only the interner; heap objects go through [`push_ref`](Self::push_ref).
    pub(crate) fn push(&mut self, value: &Value, vm: &mut VM<'_>) -> NodeId {
        // `finish` discards the graph after an uncatchable error, so skip the rest of the walk.
        if self.error.is_some() {
            return self.push_node(MontyNode::Repr(String::new()));
        }
        // Check depth limit before processing
        let Ok(mut guard) = vm.recursion_guard() else {
            return self.push_node(MontyNode::Repr("<deeply nested>".to_owned()));
        };
        let vm = &mut *guard;

        let interns = vm.interns;
        let node = match value {
            Value::Undefined => panic!("Undefined found while exporting a value"),
            Value::Ellipsis => MontyNode::Ellipsis,
            Value::NotImplemented => MontyNode::NotImplemented,
            Value::None => MontyNode::None,
            Value::Bool(b) => MontyNode::Bool(*b),
            Value::Int(i) => MontyNode::Int(*i),
            Value::Float(f) => MontyNode::Float(*f),
            Value::InternString(string_id) => MontyNode::String(interns.get_str(*string_id).to_owned()),
            Value::InlineString(text) => MontyNode::String(text.as_str().to_owned()),
            Value::InternBytes(bytes_id) => MontyNode::Bytes(interns.get_bytes(*bytes_id).to_owned()),
            Value::InternLongInt(li_id) => MontyNode::BigInt(interns.get_long_int(*li_id).clone()),
            Value::Ref(id) => return self.push_ref(*id, value, vm),
            Value::Builtin(Builtins::Type(t)) => match MontyType::from_internal_static(*t) {
                Some(ty) => MontyNode::Type(ty),
                None => self.repr_node(value, vm),
            },
            Value::Builtin(Builtins::Function(f)) => MontyNode::BuiltinFunction(*f),
            #[cfg(feature = "memory-model-checks")]
            Value::Dereferenced => panic!("Dereferenced found while exporting a value"),
            _ => self.repr_node(value, vm),
        };
        self.push_node(node)
    }

    /// Exports a heap object through the memo: a finished object is reused, one
    /// still being exported is a cycle, anything else is converted then recorded.
    /// `vm.heap.read(id)` yields a `HeapRead` that keeps the entry alive without
    /// borrowing `vm.heap`, so the conversion can recurse.
    fn push_ref(&mut self, id: HeapId, value: &Value, vm: &mut VM<'_>) -> NodeId {
        if let Some(node_id) = self.memo.get(&id) {
            return *node_id;
        }
        // Instances and the class object itself share one class node.
        match vm.heap.get(id) {
            HeapData::Class(_) => return self.sandbox_class_node(id, vm),
            HeapData::HostClassType(_) => return self.host_class_node(id, vm),
            _ => {}
        }
        if self.in_progress.contains(&id) {
            let placeholder = match vm.heap.get(id) {
                // A deque exports as a list, so it takes a list's placeholder
                // (as its repr does too).
                HeapData::List(_) | HeapData::Deque(_) => "[...]",
                HeapData::Tuple(_) | HeapData::NamedTuple(_) => "(...)",
                // A proxy exports as the dict it reads, so it takes a dict's placeholder.
                HeapData::Dict(_) | HeapData::MappingProxy(_) => "{...}",
                _ => "...",
            };
            return self.push_node(MontyNode::Cycle(placeholder.to_owned()));
        }
        self.in_progress.insert(id);
        let node_id = match vm.heap.read(id) {
            // Cells are internal closure implementation details — export the
            // contents directly without a wrapper node.
            HeapReadOutput::Cell(cell) => {
                let inner = cell.get(vm.heap).0.clone_with_heap(vm.heap);
                defer_drop!(inner, vm);
                self.push(inner, vm)
            }
            output => {
                let node = self.convert_heap_object(id, output, value, vm);
                self.push_node(node)
            }
        };
        self.in_progress.remove(&id);
        self.memoize(id, node_id, vm);
        node_id
    }

    /// Converts one heap object into its node, pushing container children first.
    /// Recursing can run a user `__repr__` ([`repr_node`](Self::repr_node) on e.g. a
    /// `functools.partial` bound to an instance), so mutable containers clone
    /// every child before recursing: the clones keep the children alive and the
    /// iteration valid if that `__repr__` mutates the container. Immutable
    /// containers (tuple, namedtuple, frozenset) cannot change length, so they
    /// clone per item.
    fn convert_heap_object<'h>(
        &mut self,
        id: HeapId,
        output: HeapReadOutput<'h>,
        value: &Value,
        vm: &mut VM<'h>,
    ) -> MontyNode {
        match output {
            HeapReadOutput::Str(heap_string) => MontyNode::String(heap_string.get(vm.heap).as_str().to_owned()),
            HeapReadOutput::Bytes(b) => MontyNode::Bytes(b.get(vm.heap).as_slice().to_owned()),
            HeapReadOutput::ByteArray(b) => {
                let bytes = b.get(vm.heap).as_slice();
                // As with bytes(a), budget the immutable snapshot while the mutable source is still live.
                // Exporting an existing bytes object keeps its historical soft-limit behavior.
                if let Err(err) = vm.heap.tracker().check_allocation(bytes.len()) {
                    // Export errors are returned by `finish`, after releasing its pinned references.
                    // drop-lint: ignore drop std::option::Option<exception_private::RunError> -- TODO: triage
                    self.error = Some(err.into());
                    MontyNode::Repr(String::new())
                } else {
                    MontyNode::Bytes(bytes.to_owned())
                }
            }
            HeapReadOutput::List(list) => {
                // Snapshot before recursing: a nested `__repr__` may mutate this list.
                let children: Vec<Value> = list.get(vm.heap).items().cloned(vm.heap).collect();
                defer_drop!(children, vm);
                MontyNode::List(self.push_all(children, vm))
            }
            // A deque exports as a host list: there is no host-side deque
            // *value* type, so it degrades to the nearest structural one
            // rather than to a repr string, matching how defaultdict and
            // Counter degrade to `dict`. `maxlen` does not survive, and the
            // host cannot round-trip it back into a deque.
            HeapReadOutput::Deque(deque) => {
                // Snapshot before recursing: a deque is mutable, so a nested
                // `__repr__` may shorten it and invalidate index-based access.
                let children: Vec<Value> = deque
                    .get(vm.heap)
                    .iter()
                    .map(|item| item.clone_with_heap(vm.heap))
                    .collect();
                defer_drop!(children, vm);
                MontyNode::List(self.push_all(children, vm))
            }
            HeapReadOutput::Tuple(tuple) => {
                let len = tuple.get(vm.heap).as_slice().len();
                let mut items = Vec::with_capacity(len);
                for i in 0..len {
                    let item = tuple.get(vm.heap).as_slice()[i].clone_with_heap(vm.heap);
                    defer_drop!(item, vm);
                    items.push(self.push(item, vm));
                }
                MontyNode::Tuple(items)
            }
            HeapReadOutput::NamedTuple(nt) => {
                let type_name = nt.get(vm.heap).name(vm.heap, vm.interns).to_owned();
                let field_names = nt
                    .get(vm.heap)
                    .field_names()
                    .iter()
                    .map(|fname| fname.as_str(vm.heap, vm.interns).to_owned())
                    .collect::<Vec<_>>();
                let len = nt.get(vm.heap).len();
                let mut values = Vec::with_capacity(len);
                for i in 0..len {
                    let item = nt.get(vm.heap).as_vec()[i].clone_with_heap(vm.heap);
                    defer_drop!(item, vm);
                    values.push(self.push(item, vm));
                }
                MontyNode::NamedTuple {
                    type_name,
                    field_names,
                    values,
                }
            }
            HeapReadOutput::Dict(dict) => {
                // Snapshot before recursing: a nested `__repr__` may mutate this dict.
                let children = snapshot_dict_pairs(dict.get(vm.heap), vm.heap);
                defer_drop!(children, vm);
                MontyNode::Dict(self.push_pairs(children, vm))
            }
            // There is no host-side mappingproxy, so a proxy exports as the dict it reads.
            HeapReadOutput::MappingProxy(proxy) => match proxy.backing_dict(vm) {
                Ok(backing) => {
                    defer_drop!(backing, vm);
                    let Some(dict) = backing.get_as::<Dict>(vm.heap) else {
                        unreachable!("a proxy's backing mapping is a dict")
                    };
                    let children = snapshot_dict_pairs(dict, vm.heap);
                    defer_drop!(children, vm);
                    MontyNode::Dict(self.push_pairs(children, vm))
                }
                Err(err) => {
                    // Export errors are returned by `finish`, after releasing its pinned references.
                    // drop-lint: ignore drop std::option::Option<exception_private::RunError> -- TODO: triage
                    self.error = Some(err);
                    MontyNode::Repr(String::new())
                }
            },
            HeapReadOutput::Set(set) => {
                // Snapshot before recursing: a nested `__repr__` may mutate this set.
                let children: Vec<Value> = {
                    let set_ref = set.get(vm.heap);
                    set_ref.iter().map(|v| v.clone_with_heap(vm.heap)).collect()
                };
                defer_drop!(children, vm);
                MontyNode::Set(self.push_all(children, vm))
            }
            HeapReadOutput::FrozenSet(fs) => {
                // Snapshot like the set branch, so the walk never holds a position.
                let children: Vec<Value> = {
                    let storage = fs.get(vm.heap).storage();
                    storage.iter().map(|v| v.clone_with_heap(vm.heap)).collect()
                };
                defer_drop!(children, vm);
                MontyNode::FrozenSet(self.push_all(children, vm))
            }
            HeapReadOutput::BuiltinDescriptor(_) => self.repr_node(value, vm),
            HeapReadOutput::Cell(_) | HeapReadOutput::Class(_) | HeapReadOutput::HostClassType(_) => {
                unreachable!("cells and class types are routed by push_ref")
            }
            HeapReadOutput::Date(d) => MontyNode::Date(date_type::to_monty_date(*d.get(vm.heap))),
            HeapReadOutput::DateTime(dt) => match datetime_type::to_monty_datetime(dt.get(vm.heap)) {
                Some(datetime) => MontyNode::DateTime(datetime),
                None => self.repr_node(value, vm),
            },
            HeapReadOutput::Time(t) => MontyNode::Time(time_type::to_monty_time(t.get(vm.heap), vm.heap)),
            HeapReadOutput::TimeDelta(td) => MontyNode::TimeDelta(timedelta_type::to_monty_timedelta(td.get(vm.heap))),
            // The canonical string, with an upper-case exponent whatever the context's
            // `capitals`, so the host parses back the exact value.
            HeapReadOutput::Decimal(d) => MontyNode::Decimal(d.get(vm.heap).to_sci_string(false, true)),
            HeapReadOutput::TimeZone(tz) => {
                let tz_ref = tz.get(vm.heap);
                MontyNode::TimeZone(MontyTimeZone {
                    offset_seconds: tz_ref.offset_seconds,
                    name: tz_ref.name.clone(),
                })
            }
            HeapReadOutput::Exception(exc) => {
                let (exc_type, args_copy) = {
                    let exc_ref = exc.get(vm.heap);
                    let args = exc_ref.args.clone_with_heap(vm.heap);
                    (exc_ref.exc_type(), args)
                };
                let args = args_copy;
                let arg = if self.error.is_some() {
                    None
                } else {
                    match args.format_arg(exc_type, vm) {
                        Ok(s) => s,
                        Err(err @ (RunError::UncatchableExc(_) | RunError::Internal(_))) => {
                            // drop-lint: ignore drop std::option::Option<exception_private::RunError> -- self.error is None before first error
                            self.error = Some(err);
                            None
                        }
                        Err(RunError::Exc(exc)) => {
                            exc.drop_with(vm);
                            Some("<exception str() failed>".to_owned())
                        }
                    }
                };
                args.drop_with(vm);
                MontyNode::Exception { exc_type, arg }
            }
            HeapReadOutput::HostClass(hc) => {
                let (class_id, instance_id) = {
                    let hc_ref = hc.get(vm.heap);
                    (hc_ref.class_id(), hc_ref.instance_id())
                };
                let class_type = self.host_class_node(class_id, vm);
                // Snapshot before recursing: attrs are mutable via `setattr`.
                let children = snapshot_dict_pairs(hc.get(vm.heap).attrs(), vm.heap);
                defer_drop!(children, vm);
                MontyNode::ClassInstance {
                    class_type,
                    instance_id,
                    attrs: self.push_pairs(children, vm),
                }
            }
            // Sandbox-defined class instances cross out structured rather
            // than as a repr string, so hosts get name + attrs + dataclass-ness,
            // plus worker-generated uuids (stored on the heap objects, so
            // stable across crossings and dump/restore).
            HeapReadOutput::Instance(inst) => {
                let class_id = inst.get(vm.heap).class();
                let instance_id = vm.heap.boundary_uuid(id);
                let class_type = self.sandbox_class_node(class_id, vm);
                // Snapshot before recursing: attrs are mutable via `setattr`.
                let children = snapshot_dict_pairs(inst.get(vm.heap).attrs(), vm.heap);
                defer_drop!(children, vm);
                MontyNode::ClassInstance {
                    class_type,
                    instance_id,
                    attrs: self.push_pairs(children, vm),
                }
            }
            // Iterators are internal objects — represent as a fixed type
            // string rather than recursing.
            HeapReadOutput::ListIterator(_) => MontyNode::Repr("<list_iterator object>".to_owned()),
            HeapReadOutput::TupleIterator(_) => MontyNode::Repr("<tuple_iterator object>".to_owned()),
            HeapReadOutput::StringIterator(iter) => {
                MontyNode::Repr(format!("<{} object>", iter.py_type(vm).name(vm.heap, vm.interns)))
            }
            HeapReadOutput::BytesIterator(iterator) => {
                MontyNode::Repr(format!("<{} object>", iterator.get(vm.heap).py_type().name()))
            }
            HeapReadOutput::RangeIterator(_) => MontyNode::Repr("<range_iterator object>".to_owned()),
            HeapReadOutput::DictKeyIterator(_) => MontyNode::Repr("<dict_keyiterator object>".to_owned()),
            HeapReadOutput::DictItemIterator(_) => MontyNode::Repr("<dict_itemiterator object>".to_owned()),
            HeapReadOutput::DictValueIterator(_) => MontyNode::Repr("<dict_valueiterator object>".to_owned()),
            HeapReadOutput::SetIterator(_) => MontyNode::Repr("<set_iterator object>".to_owned()),
            HeapReadOutput::SequenceIterator(_) => MontyNode::Repr("<iterator object>".to_owned()),
            HeapReadOutput::CallableIterator(_) => MontyNode::Repr("<callable_iterator object>".to_owned()),
            HeapReadOutput::MapFilter(iter) => {
                MontyNode::Repr(format!("<{} object>", iter.py_type(vm).name(vm.heap, vm.interns)))
            }
            HeapReadOutput::Generator(generator) => MontyNode::Repr(generator.get(vm.heap).boundary_repr(vm.interns)),
            HeapReadOutput::DirScan(scan) => MontyNode::Repr(scan.get(vm.heap).boundary_repr()),
            // A placeholder despite the real in-sandbox repr (`count(0)`),
            // which would recurse into `repeat`'s arbitrary object.
            HeapReadOutput::Itertools(iter) => {
                MontyNode::Repr(format!("<{} object>", iter.py_type(vm).name(vm.heap, vm.interns)))
            }
            HeapReadOutput::LongInt(li) => MontyNode::BigInt(li.get(vm.heap).inner().clone()),
            HeapReadOutput::Complex(c) => {
                let c = c.get(vm.heap);
                MontyNode::Complex(MontyComplex {
                    real: c.real,
                    imag: c.imag,
                })
            }
            // A host module crosses back with its id and attrs; a bundled or
            // file one has no host identity and crosses as its repr.
            HeapReadOutput::Module(m) => {
                if let Some(id) = m.get(vm.heap).id() {
                    let name = m.get(vm.heap).name_str(vm.interns).to_owned();
                    let children = snapshot_dict_pairs(m.get(vm.heap).attrs(), vm.heap);
                    defer_drop!(children, vm);
                    MontyNode::Module {
                        name,
                        id,
                        attrs: self.push_pairs(children, vm),
                    }
                } else {
                    MontyNode::Repr(m.get(vm.heap).repr(vm.interns))
                }
            }
            HeapReadOutput::Coroutine(coro) => {
                let func_id = coro.get(vm.heap).func_id;
                let func = vm.interns.get_function(func_id);
                // The sandbox `repr` without its address, as for generators.
                let name = func.qualname().render(vm.interns);
                MontyNode::Repr(format!("<coroutine object {name}>"))
            }
            HeapReadOutput::GatherFuture(gather) => {
                MontyNode::Repr(format!("<gather({})>", gather.get(vm.heap).item_count()))
            }
            HeapReadOutput::Path(path) => MontyNode::Path(path.get(vm.heap).as_str().to_owned()),
            // File objects carry no heap refs (leaf type) — no recursion.
            // This is how `file.read()`/`write()` deliver the open file
            // to the host as the first OS-call argument.
            HeapReadOutput::OpenFile(file) => {
                let file = file.get(vm.heap);
                MontyNode::FileHandle(MontyFileHandle {
                    path: file.path().to_owned(),
                    mode: *file.file_mode(),
                    position: file.position(),
                })
            }
            HeapReadOutput::ExtFunction(function) => {
                let function = function.get(vm.heap);
                MontyNode::Function {
                    name: function.as_str().to_owned(),
                    docstring: None,
                    is_async: function.is_async(),
                }
            }
            _ => self.repr_node(value, vm),
        }
    }

    /// Converts a value to its repr node, falling back to a descriptive error
    /// message if `py_repr` fails (e.g. INT_MAX_STR_DIGITS). An uncatchable
    /// error is stashed for [`finish`](Self::finish) instead, and after one no
    /// further `__repr__` runs.
    fn repr_node(&mut self, value: &Value, vm: &mut VM<'_>) -> MontyNode {
        if self.error.is_some() {
            MontyNode::Repr(String::new())
        } else {
            match value.py_repr(vm) {
                Ok(s) => {
                    // `py_repr` yields a heap `str` `Value`; extract its text and drop it.
                    defer_drop!(s, vm);
                    // drop-lint: ignore call std::result::Result<&str, exception_private::RunError> -- TODO: triage
                    MontyNode::Repr(s.try_as_str(vm).map_or_default(str::to_owned))
                }
                Err(err @ RunError::UncatchableExc(_)) => {
                    self.error = Some(err);
                    MontyNode::Repr(String::new())
                }
                Err(RunError::Internal(msg)) => {
                    let ty = value.py_type_name(vm);
                    MontyNode::Repr(format!("<{ty} object, error on repr(): {msg}>"))
                }
                Err(RunError::Exc(mut exc)) => {
                    if let Err(err) = vm.resolve_exception_instance(&mut exc) {
                        exc.drop_with(vm);
                        self.error = Some(err);
                        return MontyNode::Repr(String::new());
                    }
                    let ty = value.py_type_name(vm);
                    let repr = format!("<{ty} object, error on repr(): {}>", exc.exc);
                    exc.drop_with(vm);
                    MontyNode::Repr(repr)
                }
            }
        }
        // drop-lint: ignore drop std::result::Result<value::Value, exception_private::RunError> --
        // The value and catchable error are released; an uncatchable error is stored in self.error.
    }

    /// The class node of a sandbox-defined class, generating and storing its
    /// boundary uuid on first crossing so repeated crossings (and dump/restore)
    /// observe the same id. Sandbox classes never send attrs, so the node has
    /// no children and is memoized by `class_id`.
    ///
    /// # Panics
    /// If `class_id` does not refer to a `Class` heap entry — every producer of a
    /// class id guarantees it does, so this is a programmer-error tripwire.
    fn sandbox_class_node(&mut self, class_id: HeapId, vm: &mut VM<'_>) -> NodeId {
        if let Some(node_id) = self.memo.get(&class_id) {
            return *node_id;
        }
        let node = MontyNode::ClassType(Box::new(ClassTypeNode {
            name: class_name(class_id, vm.heap, vm.interns).into_owned(),
            id: vm.heap.boundary_uuid(class_id),
            host_defined: false,
            is_dataclass: dataclasses::is_dataclass_class(class_id, vm),
            attrs: Vec::new(),
            eq: class_eq(class_id, vm),
            hash: class_hash(class_id, vm),
        }));
        let node_id = self.push_node(node);
        self.memoize(class_id, node_id, vm);
        node_id
    }

    /// The class node of a host-defined class (`type_id` is its `HostClassType`
    /// entry), with its eager class attrs so an echoed type round-trips.
    /// Memoized so every instance of the class and the type object itself share
    /// one node; a class reached again while its own attrs are still being
    /// exported gets an attr-less duplicate, since a `ClassInstance` must point
    /// at a class node, never a `Cycle` leaf.
    fn host_class_node(&mut self, type_id: HeapId, vm: &mut VM<'_>) -> NodeId {
        if let Some(node_id) = self.memo.get(&type_id) {
            return *node_id;
        }
        let HeapReadOutput::HostClassType(ty) = vm.heap.read(type_id) else {
            unreachable!("host class ids always point at a HostClassType entry");
        };
        let class_type = ty.get(vm.heap).class_type(vm.heap, vm.interns);
        let attrs = if self.in_progress.insert(type_id) {
            let children = snapshot_dict_pairs(ty.get(vm.heap).attrs(), vm.heap);
            defer_drop!(children, vm);
            let attrs = self.push_pairs(children, vm);
            self.in_progress.remove(&type_id);
            attrs
        } else {
            Vec::new()
        };
        let node_id = self.push_node(MontyNode::ClassType(Box::new(ClassTypeNode {
            name: class_type.name,
            id: class_type.id,
            host_defined: true,
            is_dataclass: class_type.is_dataclass,
            attrs,
            eq: class_type.eq,
            hash: class_type.hash,
        })));
        if !self.in_progress.contains(&type_id) {
            self.memoize(type_id, node_id, vm);
        }
        node_id
    }

    /// Exports a snapshot of container children, cloned and guarded by the
    /// caller (see [`convert_heap_object`](Self::convert_heap_object)).
    fn push_all(&mut self, children: &[Value], vm: &mut VM<'_>) -> Vec<NodeId> {
        children.iter().map(|child| self.push(child, vm)).collect()
    }

    /// Exports a guarded snapshot of dict entries — the pair-wise counterpart
    /// of [`push_all`](Self::push_all).
    fn push_pairs(&mut self, children: &[(Value, Value)], vm: &mut VM<'_>) -> Vec<(NodeId, NodeId)> {
        children
            .iter()
            .map(|(key, value)| {
                let key = self.push(key, vm);
                let value = self.push(value, vm);
                (key, value)
            })
            .collect()
    }
}

/// How instances of sandbox class `class_id` compare, read the way
/// `instance_user_eq` dispatches: a generated `__eq__` names its fields, any
/// other `__eq__` is user code the host cannot replay.
fn class_eq(class_id: HeapId, vm: &VM<'_>) -> ClassEq {
    if let Some(fields) = dataclasses::generated_fields(class_id, "__eq__", vm) {
        ClassEq::Fields(field_strings(&fields, vm))
    } else if class_defines(class_id, "__eq__", vm) {
        ClassEq::Custom
    } else {
        ClassEq::Identity
    }
}

/// How instances of sandbox class `class_id` hash, following the precedence of
/// `Instance::py_hash`: generated `__hash__`, then `__hash__`, then the
/// implicit opt-out a defined `__eq__` makes, then identity.
fn class_hash(class_id: HeapId, vm: &VM<'_>) -> ClassHash {
    if let Some(fields) = dataclasses::generated_fields(class_id, "__hash__", vm) {
        ClassHash::Fields(field_strings(&fields, vm))
    } else if class_defines_not_none(class_id, "__hash__", vm) {
        ClassHash::Custom
    } else if class_defines(class_id, "__hash__", vm) || class_defines(class_id, "__eq__", vm) {
        ClassHash::Unhashable
    } else {
        ClassHash::Identity
    }
}

/// Resolves interned field names to the strings the wire carries.
fn field_strings(fields: &[StringId], vm: &VM<'_>) -> Vec<String> {
    fields.iter().map(|name| vm.interns.get_str(*name).to_owned()).collect()
}

/// Crate-internal export of call arguments: one arena for every argument.
pub(crate) trait CallArgsExt {
    /// Appends an owned positional argument.
    fn export_arg(&mut self, exporter: &mut GraphExporter, value: Value, vm: &mut VM<'_>);
    /// Appends an owned keyword argument.
    fn export_kwarg(&mut self, exporter: &mut GraphExporter, key: Value, value: Value, vm: &mut VM<'_>);
}

impl CallArgsExt for CallArgs {
    fn export_arg(&mut self, exporter: &mut GraphExporter, value: Value, vm: &mut VM<'_>) {
        let id = exporter.push_owned(value, vm);
        unstable::call_args_parts_mut(self).1.push(id);
    }

    fn export_kwarg(&mut self, exporter: &mut GraphExporter, key: Value, value: Value, vm: &mut VM<'_>) {
        let key = exporter.push_owned(key, vm);
        let value = exporter.push_owned(value, vm);
        unstable::call_args_parts_mut(self).2.push((key, value));
    }
}

/// Crate-internal bridge between [`MontyType`] and the runtime [`Type`].
///
/// `MontyType` lives in `monty-types` (it is pure data), but mapping it to and
/// from the runtime `Type` needs heap/intern access, so the conversions stay
/// here as a `pub(crate)` extension trait.
pub(crate) trait MontyTypeExt: Sized {
    fn to_internal(&self) -> Type;

    fn from_internal_static(ty: Type) -> Option<Self>;
}

impl MontyTypeExt for MontyType {
    /// The internal runtime [`Type`] this variant mirrors. Every variant has
    /// one: a class is never a `MontyType` (it crosses as a `ClassType` node),
    /// so a `Type` leaf always names a builtin.
    ///
    /// Keep in lockstep with [`from_internal_static`](Self::from_internal_static);
    /// both matches are exhaustive so the compiler enforces totality.
    fn to_internal(&self) -> Type {
        match self {
            Self::Ellipsis => Type::Ellipsis,
            Self::NotImplementedType => Type::NotImplementedType,
            Self::Type => Type::Type,
            Self::NoneType => Type::NoneType,
            Self::Bool => Type::Bool,
            Self::Int => Type::Int,
            Self::Float => Type::Float,
            Self::Complex => Type::Complex,
            Self::Range => Type::Range,
            Self::Slice => Type::Slice,
            Self::Date => Type::Date,
            Self::DateTime => Type::DateTime,
            Self::Time => Type::Time,
            Self::TimeDelta => Type::TimeDelta,
            Self::TimeZone => Type::TimeZone,
            Self::Str => Type::Str,
            Self::Bytes => Type::Bytes,
            Self::List => Type::List,
            Self::Deque => Type::Deque,
            Self::ListIterator => Type::ListIterator,
            Self::TupleIterator => Type::TupleIterator,
            Self::StrAsciiIterator => Type::StrAsciiIterator,
            Self::StrIterator => Type::StrIterator,
            Self::BytesIterator => Type::BytesIterator,
            Self::RangeIterator => Type::RangeIterator,
            Self::DictKeyIterator => Type::DictKeyIterator,
            Self::DictItemIterator => Type::DictItemIterator,
            Self::DictValueIterator => Type::DictValueIterator,
            Self::SetIterator => Type::SetIterator,
            Self::CallableIterator => Type::CallableIterator,
            Self::Map => Type::Map,
            Self::Filter => Type::Filter,
            Self::ItertoolsPairwise => Type::ItertoolsPairwise,
            Self::ItertoolsCompress => Type::ItertoolsCompress,
            Self::ItertoolsIslice => Type::ItertoolsIslice,
            Self::ItertoolsChain => Type::ItertoolsChain,
            Self::ItertoolsCycle => Type::ItertoolsCycle,
            Self::ItertoolsTakeWhile => Type::ItertoolsTakeWhile,
            Self::ItertoolsDropWhile => Type::ItertoolsDropWhile,
            Self::ItertoolsFilterFalse => Type::ItertoolsFilterFalse,
            Self::ItertoolsStarMap => Type::ItertoolsStarMap,
            Self::ItertoolsAccumulate => Type::ItertoolsAccumulate,
            Self::ItertoolsBatched => Type::ItertoolsBatched,
            Self::ItertoolsZipLongest => Type::ItertoolsZipLongest,
            Self::ItertoolsCombinations => Type::ItertoolsCombinations,
            Self::ItertoolsCombinationsWithReplacement => Type::ItertoolsCombinationsWithReplacement,
            Self::ItertoolsPermutations => Type::ItertoolsPermutations,
            Self::ItertoolsProduct => Type::ItertoolsProduct,
            Self::ItertoolsGroupBy => Type::ItertoolsGroupBy,
            Self::ItertoolsGrouper => Type::ItertoolsGrouper,
            Self::ItertoolsTee => Type::ItertoolsTee,
            Self::ItertoolsTeeDataObject => Type::ItertoolsTeeDataObject,
            Self::ItertoolsCount => Type::ItertoolsCount,
            Self::ItertoolsRepeat => Type::ItertoolsRepeat,
            Self::Partial => Type::Partial,
            Self::GenericAlias => Type::GenericAlias,
            Self::Union => Type::Union,
            Self::LruCacheWrapper => Type::LruCacheWrapper,
            Self::Tuple => Type::Tuple,
            Self::NamedTuple => Type::NamedTuple,
            Self::Dict => Type::Dict,
            Self::DictKeys => Type::DictKeys,
            Self::DictItems => Type::DictItems,
            Self::DictValues => Type::DictValues,
            Self::Set => Type::Set,
            Self::FrozenSet => Type::FrozenSet,
            Self::Exception(exc_type) => Type::from(*exc_type),
            Self::Function => Type::Function,
            Self::BuiltinFunction => Type::BuiltinFunction,
            Self::Cell => Type::Cell,
            Self::Iterator => Type::Iterator,
            Self::Coroutine => Type::Coroutine,
            Self::Module => Type::Module,
            Self::TextIOWrapper => Type::TextIOWrapper,
            Self::BufferedReader => Type::BufferedReader,
            Self::BufferedWriter => Type::BufferedWriter,
            Self::BufferedRandom => Type::BufferedRandom,
            Self::SpecialForm => Type::SpecialForm,
            Self::Path => Type::Path,
            Self::Property => Type::Property,
            Self::Object => Type::Object,
            Self::RePattern => Type::RePattern,
            Self::ReMatch => Type::ReMatch,
            Self::Field => Type::DataclassField,
            Self::DataclassParams => Type::DataclassParams,
            Self::Decimal => Type::Decimal,
        }
    }

    /// Mirrors a runtime [`Type`] without heap access; a type with no boundary
    /// form returns `None` and crosses as a repr.
    fn from_internal_static(ty: Type) -> Option<Self> {
        if let Some(exc_type) = ty.exc_type() {
            return Some(Self::Exception(exc_type));
        }
        Some(match ty {
            Type::Ellipsis => Self::Ellipsis,
            Type::NotImplementedType => Self::NotImplementedType,
            Type::Type => Self::Type,
            Type::NoneType => Self::NoneType,
            Type::Bool => Self::Bool,
            Type::Int => Self::Int,
            Type::Float => Self::Float,
            Type::Complex => Self::Complex,
            Type::Range => Self::Range,
            Type::Slice => Self::Slice,
            Type::Date => Self::Date,
            Type::DateTime => Self::DateTime,
            Type::Time => Self::Time,
            Type::TimeDelta => Self::TimeDelta,
            Type::TimeZone => Self::TimeZone,
            Type::Str => Self::Str,
            Type::Bytes => Self::Bytes,
            Type::List => Self::List,
            Type::Deque => Self::Deque,
            // The host uses the generic iterator type for both sequence and deque iterators.
            Type::SequenceIterator | Type::DequeIterator => Self::Iterator,
            Type::ListIterator => Self::ListIterator,
            Type::TupleIterator => Self::TupleIterator,
            Type::StrAsciiIterator => Self::StrAsciiIterator,
            Type::StrIterator => Self::StrIterator,
            Type::BytesIterator => Self::BytesIterator,
            Type::RangeIterator => Self::RangeIterator,
            Type::DictKeyIterator => Self::DictKeyIterator,
            Type::DictItemIterator => Self::DictItemIterator,
            Type::DictValueIterator => Self::DictValueIterator,
            Type::SetIterator => Self::SetIterator,
            Type::CallableIterator => Self::CallableIterator,
            Type::Map => Self::Map,
            Type::Filter => Self::Filter,
            Type::ItertoolsPairwise => Self::ItertoolsPairwise,
            Type::ItertoolsCompress => Self::ItertoolsCompress,
            Type::ItertoolsIslice => Self::ItertoolsIslice,
            Type::ItertoolsChain => Self::ItertoolsChain,
            Type::ItertoolsCycle => Self::ItertoolsCycle,
            Type::ItertoolsTakeWhile => Self::ItertoolsTakeWhile,
            Type::ItertoolsDropWhile => Self::ItertoolsDropWhile,
            Type::ItertoolsFilterFalse => Self::ItertoolsFilterFalse,
            Type::ItertoolsStarMap => Self::ItertoolsStarMap,
            Type::ItertoolsAccumulate => Self::ItertoolsAccumulate,
            Type::ItertoolsBatched => Self::ItertoolsBatched,
            Type::ItertoolsZipLongest => Self::ItertoolsZipLongest,
            Type::ItertoolsCombinations => Self::ItertoolsCombinations,
            Type::ItertoolsCombinationsWithReplacement => Self::ItertoolsCombinationsWithReplacement,
            Type::ItertoolsPermutations => Self::ItertoolsPermutations,
            Type::ItertoolsProduct => Self::ItertoolsProduct,
            Type::ItertoolsGroupBy => Self::ItertoolsGroupBy,
            Type::ItertoolsGrouper => Self::ItertoolsGrouper,
            Type::ItertoolsTee => Self::ItertoolsTee,
            Type::ItertoolsTeeDataObject => Self::ItertoolsTeeDataObject,
            Type::ItertoolsCount => Self::ItertoolsCount,
            Type::ItertoolsRepeat => Self::ItertoolsRepeat,
            Type::Partial => Self::Partial,
            Type::GenericAlias => Self::GenericAlias,
            Type::Union => Self::Union,
            Type::LruCacheWrapper => Self::LruCacheWrapper,
            Type::Random
            | Type::HashlibHash
            | Type::HashlibHashXof
            | Type::Blake2b
            | Type::Blake2s
            | Type::MissingType
            | Type::TypeAdapter
            | Type::DirEntry
            | Type::ScandirIterator
            | Type::WalkGenerator
            | Type::CsvReader
            | Type::CsvWriter
            | Type::CsvDictReader
            | Type::CsvDictWriter
            | Type::CsvDialect
            | Type::DecimalContext
            | Type::DecimalSignalDict
            | Type::DecimalContextManager
            | Type::ForwardRef
            | Type::ByteArray
            | Type::ByteArrayIterator
            | Type::Task => return None,
            Type::Decimal => Self::Decimal,
            Type::Tuple => Self::Tuple,
            Type::NamedTuple => Self::NamedTuple,
            Type::Dict => Self::Dict,
            // No host-side defaultdict/Counter type; both degrade to `dict`,
            // consistent with their values crossing as `MontyNode::Dict`.
            Type::DefaultDict | Type::Counter => Self::Dict,
            Type::DictKeys => Self::DictKeys,
            Type::DictItems => Self::DictItems,
            Type::DictValues => Self::DictValues,
            Type::Set => Self::Set,
            Type::FrozenSet => Self::FrozenSet,
            Type::Function => Self::Function,
            Type::BuiltinFunction => Self::BuiltinFunction,
            Type::Cell => Self::Cell,
            Type::Iterator => Self::Iterator,
            Type::Coroutine => Self::Coroutine,
            Type::Module => Self::Module,
            Type::TextIOWrapper => Self::TextIOWrapper,
            Type::BufferedReader => Self::BufferedReader,
            Type::BufferedWriter => Self::BufferedWriter,
            Type::BufferedRandom => Self::BufferedRandom,
            Type::SpecialForm => Self::SpecialForm,
            Type::Path => Self::Path,
            Type::Property => Self::Property,
            Type::ClassMethod | Type::StaticMethod | Type::MethodDescriptor => return None,
            Type::Object => Self::Object,
            Type::RePattern => Self::RePattern,
            Type::ReMatch => Self::ReMatch,
            Type::DataclassField => Self::Field,
            Type::DataclassParams => Self::DataclassParams,
            // Exception classes were mirrored above.
            _ => return None,
        })
    }
}

/// Imports one node whose children are already in `built` (every child id is
/// lower, so they always are). A child used twice becomes a shared heap
/// object: the sandbox sees the identity the host sent. `host_classes` holds
/// the host-defined class nodes, by id, for instances of them.
fn import_node(
    node: MontyNode,
    built: &[Value],
    host_classes: &AHashMap<NodeId, Box<ClassTypeNode>>,
    vm: &mut VM<'_>,
) -> Result<Value, InvalidInputError> {
    match node {
        MontyNode::Ellipsis => Ok(Value::Ellipsis),
        MontyNode::NotImplemented => Ok(Value::NotImplemented),
        MontyNode::None => Ok(Value::None),
        MontyNode::Bool(b) => Ok(Value::Bool(b)),
        MontyNode::Int(i) => Ok(Value::Int(i)),
        MontyNode::BigInt(bi) => Ok(LongInt::new(bi).into_value(vm.heap)),
        MontyNode::Float(f) => Ok(Value::Float(f)),
        MontyNode::Complex(c) => Ok(Complex::new(c.real, c.imag).into_value(vm.heap)),
        MontyNode::String(s) => Ok(Value::from_str(s, vm.heap)),
        MontyNode::Bytes(b) => Ok(Bytes::allocate(b, vm.heap)),
        MontyNode::List(ids) => {
            let values = clone_children(&ids, built, vm.heap).collect();
            Ok(List::allocate(values, vm.heap))
        }
        MontyNode::Tuple(ids) => {
            let mut values = TupleVec::with_capacity(ids.len());
            values.extend(clone_children(&ids, built, vm.heap));
            Ok(Tuple::allocate(values, vm.heap))
        }
        MontyNode::NamedTuple {
            type_name,
            field_names,
            values,
        } => {
            // `NamedTuple::new` asserts equal lengths; malformed host input
            // (e.g. untrusted serialized data) must error, not panic.
            if field_names.len() != values.len() {
                return Err(InvalidInputError::invalid_type(
                    "NamedTuple field_names and values must have the same length",
                ));
            }
            let values = clone_children(&values, built, vm.heap).collect();
            let field_name_strs = field_names
                .into_iter()
                .map(|name| EitherStr::new(name, vm.heap))
                .collect();
            let nt = NamedTuple::new(EitherStr::new(type_name, vm.heap), field_name_strs, values);
            Ok(Value::allocate(nt, vm.heap))
        }
        MontyNode::Dict(pairs) => {
            let pairs = clone_pairs(&pairs, built, vm);
            // drop-lint: ignore drop RunError -- TODO: triage
            Dict::allocate_from_pairs(pairs, vm).map_err(|_| InvalidInputError::invalid_type("unhashable dict keys"))
        }
        MontyNode::Set(ids) => {
            let set = import_set(&ids, built, vm, "unhashable set element")?;
            Ok(Value::allocate(set, vm.heap))
        }
        MontyNode::FrozenSet(ids) => {
            let set = import_set(&ids, built, vm, "unhashable frozenset element")?;
            let frozenset = FrozenSet::from_set(set);
            Ok(Value::allocate(frozenset, vm.heap))
        }
        MontyNode::Date(date) => {
            let value = date_type::from_ymd(date.year, i32::from(date.month), i32::from(date.day))
                // drop-lint: ignore drop RunError -- TODO: triage
                .map_err(|_| InvalidInputError::invalid_type("date"))?;
            Ok(Value::allocate(value, vm.heap))
        }
        MontyNode::DateTime(datetime) => {
            let MontyDateTime {
                year,
                month,
                day,
                hour,
                minute,
                second,
                microsecond,
                offset_seconds,
                timezone_name,
            } = datetime;
            if offset_seconds.is_none() && timezone_name.is_some() {
                return Err(InvalidInputError::invalid_type("datetime"));
            }
            let tzinfo = offset_seconds
                .map(|offset| TimeZone::new(offset, timezone_name))
                .transpose()
                // drop-lint: ignore drop RunError -- TODO: triage
                .map_err(|_| InvalidInputError::invalid_type("datetime"))?;
            let value = datetime_type::from_components(
                year,
                i32::from(month),
                i32::from(day),
                i32::from(hour),
                i32::from(minute),
                i32::from(second),
                i32::try_from(microsecond).map_err(|_| InvalidInputError::invalid_type("datetime"))?,
                tzinfo,
                None,
                vm.heap,
            )
            // drop-lint: ignore drop RunError -- TODO: triage
            .map_err(|_| InvalidInputError::invalid_type("datetime"))?;
            Ok(Value::allocate(value, vm.heap))
        }
        MontyNode::Time(time) => {
            let MontyTime {
                hour,
                minute,
                second,
                microsecond,
                offset_seconds,
                timezone_name,
                fold,
            } = time;
            if offset_seconds.is_none() && timezone_name.is_some() {
                return Err(InvalidInputError::invalid_type("time"));
            }
            let tzinfo = offset_seconds
                .map(|offset| TimeZone::new(offset, timezone_name))
                .transpose()
                // drop-lint: ignore drop RunError -- TODO: triage
                .map_err(|_| InvalidInputError::invalid_type("time"))?;
            let value = time_type::from_boundary_components(
                i32::from(hour),
                i32::from(minute),
                i32::from(second),
                i32::try_from(microsecond).map_err(|_| InvalidInputError::invalid_type("time"))?,
                i32::from(fold),
                tzinfo,
                vm.heap,
            )
            // drop-lint: ignore drop RunError -- TODO: triage
            .map_err(|_| InvalidInputError::invalid_type("time"))?;
            Ok(Value::allocate(value, vm.heap))
        }
        MontyNode::TimeDelta(delta) => {
            let delta = timedelta_type::new(delta.days, delta.seconds, delta.microseconds)
                // drop-lint: ignore drop RunError -- TODO: triage
                .map_err(|_| InvalidInputError::invalid_type("timedelta"))?;
            Ok(Value::allocate(delta, vm.heap))
        }
        // The host's text is untrusted: it must parse as `Decimal(text)` would,
        // a malformed literal or out-of-range exponent being rejected rather than
        // turned into a NaN.
        MontyNode::Decimal(text) => match decimal_type::parse::parse_str(&text) {
            Ok(Ok(decimal)) => Ok(py_decimal::decimal_value(decimal, vm)),
            Ok(Err(_)) | Err(_) => Err(InvalidInputError::invalid_type("Decimal")),
            // drop-lint: ignore drop std::result::Result<std::result::Result<types::decimal::Decimal, types::decimal::context::Condition>, exception_private::RunError> --
            // TODO: triage
        },
        MontyNode::TimeZone(tz) => {
            if tz.offset_seconds == 0 && tz.name.is_none() {
                Ok(vm.heap.get_timezone_utc())
            } else {
                let tz = TimeZone::new(tz.offset_seconds, tz.name)
                    // drop-lint: ignore drop RunError -- TODO: triage
                    .map_err(|_| InvalidInputError::invalid_type("timezone"))?;
                Ok(Value::allocate(tz, vm.heap))
            }
        }
        MontyNode::Exception { exc_type, arg } => {
            let exc = PyException::from_simple_exception(&SimpleException::new(exc_type, arg), vm);
            Ok(Value::allocate(exc, vm.heap))
        }
        // A sandbox class the host hands back resolves to the class object
        // itself; a host class resolves to its single `HostClassType` entry,
        // and calling it (or a classmethod on it) suspends to the host, whose
        // own policy decides.
        MontyNode::ClassType(class) => match vm.heap.resolve_boundary_uuid(&class.id) {
            Some(class_id) if matches!(vm.heap.get(class_id), HeapData::Class(_)) => {
                vm.heap.inc_ref(class_id);
                Ok(Value::Ref(class_id))
            }
            _ if class.host_defined => {
                let attrs = clone_pairs(&class.attrs, built, vm);
                intern_host_class_type(class.name, class.id, class.is_dataclass, attrs, vm).map(Value::Ref)
            }
            _ => Err(InvalidInputError::invalid_type(format!(
                "sandbox class '{}' (id {}) no longer exists",
                class.name, class.id
            ))),
        },
        // A sandbox instance the host hands back resolves to the original
        // object by uuid (identity survives the round trip); anything else
        // is host-backed, whatever its class id resolved to as a type object.
        MontyNode::ClassInstance {
            class_type,
            instance_id,
            attrs,
        } => match vm.heap.resolve_boundary_uuid(&instance_id) {
            Some(id) if matches!(vm.heap.get(id), HeapData::Instance(_)) => {
                // TODO: apply `attrs` to the instance so host-side edits
                // are visible; for now the payload is ignored.
                vm.heap.inc_ref(id);
                Ok(Value::Ref(id))
            }
            _ if host_classes.contains_key(&class_type) => {
                let class = &host_classes[&class_type];
                let pairs = clone_pairs(&attrs, built, vm);
                let dict = Dict::from_pairs(pairs, vm)
                    // drop-lint: ignore drop RunError -- TODO: triage
                    .map_err(|_| InvalidInputError::invalid_type("unhashable class instance attr keys"))?;
                // Guarded while the class type interns (its attrs can fail
                // too); `HostClass::new` then takes both.
                let mut dict_guard = DropGuard::new(dict, vm);
                let (_, vm) = dict_guard.as_parts_mut();
                let class_attrs = clone_pairs(&class.attrs, built, vm);
                let class_id =
                    intern_host_class_type(class.name.clone(), class.id, class.is_dataclass, class_attrs, vm)?;
                let (dict, vm) = dict_guard.into_parts();
                let hc = HostClass::new(instance_id, class_id, dict);
                Ok(Value::allocate(hc, vm.heap))
            }
            _ => {
                let Value::Ref(class_id) = built[class_type.index()] else {
                    unreachable!("class nodes always import as heap references");
                };
                Err(InvalidInputError::invalid_type(format!(
                    "sandbox instance of '{}' (id {instance_id}) no longer exists",
                    class_name(class_id, vm.heap, vm.interns)
                )))
            }
        },
        // A host module is a real module object: attribute errors are raised
        // in the sandbox, nothing routes back to the host by identity.
        MontyNode::Module { name, id, attrs } => {
            let pairs = clone_pairs(&attrs, built, vm);
            let dict = Dict::from_pairs(pairs, vm)
                // drop-lint: ignore drop RunError -- TODO: triage
                .map_err(|_| InvalidInputError::invalid_type("unhashable module attr keys"))?;
            let module = Module::host(name, id, dict);
            Ok(Value::allocate(module, vm.heap))
        }
        MontyNode::Path(s) => Ok(Path::allocate(s, vm.heap)),
        MontyNode::FileHandle(handle) => {
            let file = OpenFile::with_state(handle.path, handle.mode, handle.position);
            Ok(Value::allocate(file, vm.heap))
        }
        MontyNode::Type(t) => Ok(Value::from(t.to_internal())),
        MontyNode::BuiltinFunction(f) => Ok(Value::from(f)),
        MontyNode::Function { name, is_async, .. } => Ok(vm.heap.get_ext_function(&name, is_async)),
        MontyNode::Repr(_) => Err(InvalidInputError::invalid_type("'Repr' is not a valid input value")),
        MontyNode::Cycle(_) => Err(InvalidInputError::invalid_type("'Cycle' is not a valid input value")),
    }
}

/// Owned clones of already-imported children.
fn clone_children<'a>(
    ids: &'a [NodeId],
    built: &'a [Value],
    heap: &'a HeapReader<'_>,
) -> impl ExactSizeIterator<Item = Value> + 'a {
    ids.iter().map(|id| built[id.index()].clone_with_heap(heap))
}

/// Owned clones of already-imported `(key, value)` children.
fn clone_pairs(pairs: &[(NodeId, NodeId)], built: &[Value], vm: &VM<'_>) -> Vec<(Value, Value)> {
    pairs
        .iter()
        .map(|(key, value)| {
            (
                built[key.index()].clone_with_heap(vm.heap),
                built[value.index()].clone_with_heap(vm.heap),
            )
        })
        .collect()
}

/// Builds a `Set` from already-imported elements, dropping the partially-built
/// set (and every value already added to it) if any element fails to hash.
fn import_set(
    ids: &[NodeId],
    built: &[Value],
    vm: &mut VM<'_>,
    unhashable_msg: &'static str,
) -> Result<Set, InvalidInputError> {
    let mut guard = DropGuard::new(Set::new(), vm);
    let (set, vm) = guard.as_parts_mut();
    for id in ids {
        let value = built[id.index()].clone_with_heap(vm.heap);
        set.add(value, vm)
            // drop-lint: ignore drop RunError -- TODO: triage
            .map_err(|_| InvalidInputError::invalid_type(unhashable_msg))?;
    }
    Ok(guard.into_inner())
}

/// Resolves a host-defined class to the sandbox's single `HostClassType`
/// entry for its uuid, creating it on first sight, and returns an owned
/// reference. A re-send overwrites `name` and `is_dataclass` (the host is
/// authoritative) and, when its eager class attrs are non-empty, replaces
/// them; an empty set leaves them alone.
fn intern_host_class_type(
    name: String,
    type_id: MontyUuid,
    is_dataclass: bool,
    attr_pairs: Vec<(Value, Value)>,
    vm: &mut VM<'_>,
) -> Result<HeapId, InvalidInputError> {
    let attrs =
        // drop-lint: ignore drop RunError -- TODO: triage
        Dict::from_pairs(attr_pairs, vm).map_err(|_| InvalidInputError::invalid_type("unhashable class attr keys"))?;
    let name = EitherStr::new(name, vm.heap);
    match vm.heap.resolve_host_type(&type_id) {
        Some(class_id) => {
            vm.heap.inc_ref(class_id);
            let HeapReadOutput::HostClassType(ty) = vm.heap.read(class_id) else {
                unreachable!("host_type_index points at a non-host-class-type entry");
            };
            // drop-lint: allow bool::then_some types::dict::Dict -- On the false branch attrs is empty
            // and has no default factory: it was built by Dict::from_pairs.
            let replaced = (!attrs.is_empty()).then_some(attrs);
            let old_attrs = ty.update_from_wire(name, is_dataclass, replaced, vm.heap);
            old_attrs.drop_with(vm);
            Ok(class_id)
        }
        None => Ok(vm
            .heap
            .allocate_host_type(HostClassType::new(name, type_id, is_dataclass, attrs))),
    }
}

/// Clones every `(key, value)` pair out of a dict (or dataclass attrs) so
/// recursive conversion cannot be invalidated by user code mutating it.
fn snapshot_dict_pairs(dict: &Dict, heap: &HeapReader<'_>) -> Vec<(Value, Value)> {
    dict.iter()
        .map(|(key, value)| (key.clone_with_heap(heap), value.clone_with_heap(heap)))
        .collect()
}
