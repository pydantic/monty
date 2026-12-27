//! `mappingproxy`: the read-only mapping `cls.__dict__` and `types.MappingProxyType(d)` return.

use std::fmt::Write;

use monty_macros::pyattrs;

use crate::{
    annotations,
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    comparison::RichCompareOp,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    hash::HashValue,
    heap::{DropGuard, HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead, HeapReadOutput},
    intern::StaticStrings,
    py_attrs::PyAttrs,
    types::{Dict, DictItemsView, DictKeysView, DictValuesView, LazyHeapSet, PyTrait, Type, TypeRef},
    value::Value,
};

/// A read-only view of a mapping, as CPython's `mappingproxy`.
///
/// Both variants own a reference to their target. A class namespace is stored inline in the
/// `Class`, so lookups read it live while iteration, views and copies work on a snapshot.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) enum MappingProxy {
    /// `types.MappingProxyType(d)`: every read goes to the live dict.
    Dict(HeapId),
    /// `cls.__dict__`: the namespace of a user class.
    Class(HeapId),
}

impl MappingProxy {
    /// The heap object this proxy reads through and keeps alive.
    #[must_use]
    pub(crate) fn target_id(self) -> HeapId {
        match self {
            Self::Dict(id) | Self::Class(id) => id,
        }
    }
}

/// Arguments of `types.MappingProxyType(mapping)`.
#[derive(FromArgs)]
#[from_args(name = "mappingproxy", style = c_named)]
struct MappingProxyArgs {
    #[from_args(static_string = "MappingArg")]
    mapping: Value,
}

/// `types.MappingProxyType(mapping)`, accepting a `dict` (including `defaultdict` and `Counter`) or
/// another proxy, whose target it shares so nested proxies never lengthen what an operation follows.
pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let MappingProxyArgs { mapping } = MappingProxyArgs::from_args(args, vm)?;
    let proxy = match &mapping {
        Value::Ref(id) => match vm.heap.get(*id) {
            HeapData::Dict(_) => Some(MappingProxy::Dict(*id)),
            HeapData::MappingProxy(inner) => Some(*inner),
            _ => None,
        },
        _ => None,
    };
    if let Some(proxy) = proxy {
        vm.heap.inc_ref(proxy.target_id());
        mapping.drop_with(vm);
        Ok(CallResult::Value(Value::allocate(proxy, vm.heap)))
    } else {
        let type_name = mapping.py_type_name(vm).into_owned();
        mapping.drop_with(vm);
        Err(ExcType::type_error(format!(
            "mappingproxy() argument must be a mapping, not {type_name}"
        )))
    }
}

/// Replaces a `mappingproxy` with an owned reference to the dict it reads, so code that takes a
/// `dict` as a mapping (`dict(p)`, `{**p}`, `f(**p)`) takes a proxy too. Other values pass through.
pub(crate) fn resolve_mapping(value: Value, vm: &mut VM<'_>) -> RunResult<Value> {
    let backing = match value.read_as::<MappingProxy>(vm.heap) {
        Some(proxy) => proxy.backing_dict(vm),
        None => return Ok(value),
    };
    value.drop_with(vm);
    backing
}

impl<'h> HeapRead<'h, MappingProxy> {
    /// Runs `read` against the live mapping: the dict itself, or the class's namespace.
    fn with_live<T>(
        &self,
        vm: &mut VM<'h>,
        read: impl FnOnce(&HeapRead<'h, Dict>, &mut VM<'h>) -> RunResult<T>,
    ) -> RunResult<T> {
        match *self.get(vm.heap) {
            MappingProxy::Dict(id) => {
                let HeapReadOutput::Dict(dict) = vm.heap.read(id) else {
                    unreachable!("a dict proxy targets a dict")
                };
                read(&dict, vm)
            }
            MappingProxy::Class(id) => {
                let HeapReadOutput::Class(class) = vm.heap.read(id) else {
                    unreachable!("a class proxy targets a class")
                };
                read(&class.namespace(), vm)
            }
        }
    }

    /// An owned dict to answer from: the proxied dict itself, or a snapshot of the class namespace.
    pub(crate) fn backing_dict(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        match *self.get(vm.heap) {
            MappingProxy::Dict(id) => {
                vm.heap.inc_ref(id);
                Ok(Value::Ref(id))
            }
            MappingProxy::Class(id) => annotations::class_namespace_copy(id, vm),
        }
    }

    /// A new dict holding the mapping's entries, keeping a `Counter`'s or `defaultdict`'s kind.
    fn detached_dict(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        match *self.get(vm.heap) {
            MappingProxy::Dict(id) => {
                let HeapReadOutput::Dict(dict) = vm.heap.read(id) else {
                    unreachable!("a dict proxy targets a dict")
                };
                let kind = dict.get(vm.heap).cloned_kind(vm.heap);
                let copy = dict.copy_as(kind, vm)?;
                Ok(Value::allocate(copy, vm.heap))
            }
            MappingProxy::Class(id) => annotations::class_namespace_copy(id, vm),
        }
    }

    /// The dict id `keys()`, `values()` and `items()` view, with the reference the view will own.
    fn view_dict_id(&self, vm: &mut VM<'h>) -> RunResult<HeapId> {
        Ok(self
            .backing_dict(vm)?
            .into_ref_id()
            .expect("a proxy's backing mapping is a heap dict"))
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, MappingProxy> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::MappingProxy.into()
    }

    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let len = self.with_live(vm, |dict, vm| Ok(dict.get(vm.heap).len()))?;
        i64::try_from(len)
            .map(|length| Some(CallResult::Value(Value::Int(length))))
            .map_err(|_| ExcType::overflow_c_ssize_t())
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.with_live(vm, |dict, vm| dict.contains_key(item, vm)).map(Some)
    }

    /// A `Counter` reads a missing key as `0`, as its `__missing__` does through the proxy.
    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let found = self.with_live(vm, |dict, vm| {
            let is_counter = dict.get(vm.heap).is_counter();
            Ok((dict.dict_get(key, vm)?, is_counter))
        })?;
        match found {
            (Some(value), _) => Ok(value),
            (None, true) => Ok(Value::Int(0)),
            (None, false) => Err(ExcType::key_error(key, vm)),
        }
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let backing = self.backing_dict(vm)?;
        defer_drop!(backing, vm);
        backing.py_value(vm).py_iter(vm)
    }

    /// Compares a copy of the mapping with `other`, as CPython does, so a reflected `__eq__`
    /// never receives the writable dict behind the proxy.
    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let detached = self.detached_dict(vm)?;
        defer_drop!(detached, vm);
        detached.py_eq(other, vm).map(Some)
    }

    /// `==` and `!=` compare the copy with the operator itself, so a reflected `__ne__` runs as in
    /// CPython; ordering is left unsupported, so its error names both proxies.
    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        if op.is_equality() {
            let detached = self.detached_dict(vm)?;
            defer_drop!(detached, vm);
            detached.py_richcompare(other, op, vm)
        } else {
            Ok(Value::NotImplemented)
        }
    }

    /// `proxy | other` is `mapping | other`, so a failure names `dict` as CPython's does.
    fn py_or_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let backing = self.backing_dict(vm)?;
        defer_drop!(backing, vm);
        backing.py_or(other, vm).map(Some)
    }

    fn py_ror_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let backing = self.backing_dict(vm)?;
        defer_drop!(backing, vm);
        other.py_or(backing, vm).map(Some)
    }

    fn py_ior_impl(&mut self, _other: &Value, _vm: &mut VM<'h>) -> RunResult<bool> {
        Err(ExcType::type_error(
            "'|=' is not supported by mappingproxy; use '|' instead",
        ))
    }

    /// CPython hashes the proxied mapping, so the error names the mapping's type (`Counter`, ...).
    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let mapping_type = match *self.get(vm.heap) {
            MappingProxy::Dict(id) => match vm.heap.get(id) {
                HeapData::Dict(dict) => dict.kind_type(),
                _ => unreachable!("a dict proxy targets a dict"),
            },
            MappingProxy::Class(_) => Type::Dict,
        };
        Err(ExcType::type_error_unhashable(mapping_type.name()))
    }

    /// A dict target guards its own recursion; a class snapshot is new on every read, so the
    /// class id stands in for it and a namespace holding its own proxy prints `{...}`.
    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        f.write_str("mappingproxy(")?;
        match *self.get(vm.heap) {
            MappingProxy::Class(id) if heap_ids.contains(&id) => f.write_str("{...}")?,
            proxy => {
                let backing = self.backing_dict(vm)?;
                defer_drop!(backing, vm);
                if let MappingProxy::Class(id) = proxy {
                    heap_ids.insert(id);
                }
                let result = backing.py_repr_fmt(f, vm, heap_ids);
                if let MappingProxy::Class(id) = proxy {
                    heap_ids.remove(&id);
                }
                result?;
            }
        }
        Ok(f.write_char(')')?)
    }
}

impl HeapItem for MappingProxy {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        stack.push(self.target_id());
    }
}

pub(crate) struct PyMappingProxyImpl;

#[pyattrs(pytrait_adapters(__iter__))]
impl<'heap> PyAttrs<'heap> for PyMappingProxyImpl {
    type Receiver = HeapObjectRead<'heap, MappingProxy>;

    #[pymethod(Get)]
    fn get<'h>(this: &mut HeapObjectRead<'h, MappingProxy>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (key, default) = args.get_one_two_args("get", vm.heap)?;
        // Release both arguments if hashing or equality raises.
        let mut pending = DropGuard::new((key, default), vm);
        let ((key, _), vm) = pending.as_parts();
        if let Some(value) = this.with_live(vm, |dict, vm| dict.dict_get(key, vm))? {
            Ok(value)
        } else {
            let ((key, default), vm) = pending.into_parts();
            key.drop_with(vm);
            Ok(default.unwrap_or(Value::None))
        }
    }

    #[pymethod(Keys)]
    fn keys<'h>(this: &mut HeapObjectRead<'h, MappingProxy>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("mappingproxy.keys", vm.heap)?;
        let id = this.view_dict_id(vm)?;
        Ok(Value::allocate(DictKeysView::new(id), vm.heap))
    }

    #[pymethod(Values)]
    fn values<'h>(this: &mut HeapObjectRead<'h, MappingProxy>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("mappingproxy.values", vm.heap)?;
        let id = this.view_dict_id(vm)?;
        Ok(Value::allocate(DictValuesView::new(id), vm.heap))
    }

    #[pymethod(Items)]
    fn items<'h>(this: &mut HeapObjectRead<'h, MappingProxy>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("mappingproxy.items", vm.heap)?;
        let id = this.view_dict_id(vm)?;
        Ok(Value::allocate(DictItemsView::new(id), vm.heap))
    }

    /// CPython calls the mapping's own `copy`, so a `Counter` stays a `Counter`.
    #[pymethod(Copy)]
    fn copy<'h>(
        this: &mut HeapObjectRead<'h, MappingProxy>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        args.check_zero_args("mappingproxy.copy", vm.heap)?;
        let backing = this.backing_dict(vm)?;
        let copy_id = vm.interns.intern_static(StaticStrings::Copy);
        vm.call_attr(backing, copy_id, ArgValues::Empty)
    }
}
