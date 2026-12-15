//! `frozendict` (PEP 814): an immutable, hashable mapping.
//!
//! As in CPython, a frozendict is not a `dict` subclass but shares its hash
//! table: [`FrozenDict`] wraps a plain [`Dict`] that nothing mutates once
//! built, so code matching a `dict` never sees one. Code that reads either
//! mapping takes it through [`AnyDict`].

use std::{
    cell::Cell,
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
    mem,
    ops::Deref,
};

use monty_macros::pyattrs;

use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    builtins::Builtins,
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    hash::HashValue,
    heap::{
        BorrowedHeapRead, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead,
        HeapReadOutput, HeapReader, heap_read_ref_as_field,
    },
    intern::StaticStrings,
    modules::{
        ModuleFunctions,
        copy::{Memo, PyDeepCopy},
    },
    py_attrs::PyAttrs,
    types::{
        Dict, DictItemsView, DictKeyIterator, DictKeysView, DictValuesView, LazyHeapSet, PyTrait, Tuple, Type, TypeRef,
        dict::{DictKind, allocate_view, build_fromkeys, dict_get_method},
        key_hash::{HashRole, hash_as, hash_or_culprit},
    },
    value::Value,
};

/// Suspendable fallback for `frozendict(source, **extras)`: `dict()`'s pair loop,
/// storing through `set_item` so an unhashable key is named a frozendict key.
pub(crate) const FROZENDICT_SOURCE: &str = r"
def __monty_frozendict(object, extras, dict_type, frozen_type, value_error, set_item):
    result = dict_type()
    index = 0
    for item in object:
        length = 0
        key = None
        value = None
        for part in item:
            if length == 0:
                key = part
            elif length == 1:
                value = part
            length += 1
        if length != 2:
            raise value_error(f'dictionary update sequence element #{index} has length {length}; 2 is required')
        set_item(result, key, value)
        index += 1
    result.update(extras)
    return frozen_type(result)
";

/// Private native behind [`FROZENDICT_SOURCE`]: `dict[key] = value`, naming an
/// unhashable key as a frozendict key.
pub(crate) fn call_set_item(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let SetItemArgs { dict, key, value } = SetItemArgs::from_args(args, vm)?;
    defer_drop!(dict, vm);
    let mut pair = DropGuard::new((key, value), vm);
    let ((key, _), vm) = pair.as_parts_mut();
    let target = dict
        .read_as::<Dict>(vm.heap)
        .ok_or_else(|| ExcType::type_error("set_item() requires a dict"))?;
    let hash = hash_as(key, HashRole::FrozenDictKey, vm)?;
    let ((key, value), vm) = pair.into_parts();
    if let Some(old) = target.set_known_hash(key, value, hash, vm)? {
        old.drop_with(vm);
    }
    Ok(Value::None)
}

/// Arguments to the private frozendict store primitive.
#[derive(FromArgs)]
#[from_args(name = "set_item")]
struct SetItemArgs {
    #[from_args(pos_only)]
    dict: Value,
    #[from_args(pos_only)]
    key: Value,
    #[from_args(pos_only)]
    value: Value,
}

/// A `frozendict`: a plain [`Dict`] frozen at construction, plus its cached hash.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct FrozenDict {
    /// The entries; always a plain-kind dict, never mutated after construction.
    dict: Dict,
    /// Cached on first use and not dumped; a restored frozendict recomputes it.
    #[serde(skip)]
    hash: Cell<Option<HashValue>>,
}

impl FrozenDict {
    /// Freezes `dict`, which must be a plain dict.
    pub(crate) fn new(dict: Dict) -> Self {
        debug_assert!(dict.kind_type() == Type::Dict, "a frozendict wraps a plain dict");
        Self {
            dict,
            hash: Cell::new(None),
        }
    }

    /// The frozen entries.
    pub(crate) fn dict(&self) -> &Dict {
        &self.dict
    }
}

impl HeapItem for FrozenDict {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.dict.py_dec_ref_ids(stack);
    }
}

/// `frozendict([source], **kwargs)`, built like `dict()` and then frozen.
///
/// An exact frozendict passed alone is returned as is, as CPython does, since
/// no copy of an immutable mapping can be told apart from the original.
pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let FrozenDictInitArgs { source, extras } = FrozenDictInitArgs::from_args(args, vm)?;
    match source {
        Some(source) if extras.is_empty() && source.get_as::<FrozenDict>(vm.heap).is_some() => {
            Ok(CallResult::Value(source))
        }
        source if source.as_ref().is_none_or(|source| is_sync_source(source, vm)) => {
            let dict = Dict::build_sync_as(vm, source, extras, HashRole::FrozenDictKey)?;
            Ok(CallResult::Value(Value::allocate(FrozenDict::new(dict), vm.heap)))
        }
        source => {
            // A source that needs Python to iterate is built as a dict by Python, then frozen.
            let mut inputs = DropGuard::new((source, extras), vm);
            let ((_, extras), vm) = inputs.as_parts_mut();
            let extra = Dict::init_sync(vm, None, mem::replace(extras, KwargsValues::Empty))?;
            let ((source, _), vm) = inputs.into_parts();
            vm.call_frozen_exact(
                FrozenFunction::FrozenDict,
                [
                    source.unwrap_or(Value::None),
                    extra,
                    Value::Builtin(Builtins::Type(Type::Dict)),
                    Value::Builtin(Builtins::Type(Type::FrozenDict)),
                    Value::Builtin(Builtins::Type(Type::ValueError)),
                    Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::FrozenDictSetItem)),
                ],
            )
        }
    }
}

/// Whether `frozendict(source)` can be built without running Python: a mapping,
/// or an iterable of pairs that needs no Python to step.
fn is_sync_source(source: &Value, vm: &VM<'_>) -> bool {
    any_dict(source, vm.heap).is_some() || source.py_type(vm).is_sync_iterable()
}

/// Argument shape for `frozendict([source], **kwargs)`, as `dict()` takes.
#[derive(FromArgs)]
#[from_args(name = "frozendict")]
struct FrozenDictInitArgs {
    #[from_args(pos_only, default)]
    source: Option<Value>,
    #[from_args(varkwargs)]
    extras: KwargsValues,
}

/// The entries of `value` if it is a `dict` (or `defaultdict` / `Counter`) or `frozendict`.
pub(crate) fn any_dict<'a>(value: &Value, heap: &'a Heap) -> Option<&'a Dict> {
    any_dict_id(value.ref_id()?, heap)
}

/// The entries of the heap entry `id` if it is a `dict` (or `defaultdict` / `Counter`) or `frozendict`.
pub(crate) fn any_dict_id(id: HeapId, heap: &Heap) -> Option<&Dict> {
    match heap.get(id) {
        HeapData::Dict(dict) => Some(dict),
        HeapData::FrozenDict(frozen) => Some(frozen.dict()),
        _ => None,
    }
}

/// A `dict` (or `defaultdict` / `Counter`) or a `frozendict`, for code that
/// only reads the mapping.
pub(crate) enum AnyDict<'h> {
    Dict(HeapObjectRead<'h, Dict>),
    Frozen(HeapObjectRead<'h, FrozenDict>),
}

impl<'h> AnyDict<'h> {
    /// Reads `value` as a dict or frozendict.
    pub(crate) fn read(value: &Value, heap: &HeapReader<'h>) -> Option<Self> {
        Self::read_id(value.ref_id()?, heap)
    }

    /// Reads the heap entry `id` as a dict or frozendict.
    pub(crate) fn read_id(id: HeapId, heap: &HeapReader<'h>) -> Option<Self> {
        match heap.read(id) {
            HeapReadOutput::Dict(dict) => Some(Self::Dict(dict)),
            HeapReadOutput::FrozenDict(frozen) => Some(Self::Frozen(frozen)),
            _ => None,
        }
    }

    /// The mapping's entries.
    pub(crate) fn dict(&self) -> DictRef<'_, 'h> {
        match self {
            Self::Dict(dict) => DictRef::Plain(dict),
            Self::Frozen(frozen) => DictRef::Frozen(frozen.entries()),
        }
    }

    /// How an unhashable key is reported: as a `dict` or a `frozendict` key.
    pub(crate) fn key_role(&self) -> HashRole {
        match self {
            Self::Dict(_) => HashRole::DictKey,
            Self::Frozen(_) => HashRole::FrozenDictKey,
        }
    }

    /// `key in mapping`, naming the mapping's type if `key` will not hash.
    pub(crate) fn contains_key(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.dict().contains_key_as(key, self.key_role(), vm)
    }
}

/// The entries of an [`AnyDict`]: the dict itself, or a frozendict's projection.
pub(crate) enum DictRef<'s, 'h> {
    Plain(&'s HeapRead<'h, Dict>),
    Frozen(BorrowedHeapRead<'s, 'h, Dict>),
}

impl<'h> Deref for DictRef<'_, 'h> {
    type Target = HeapRead<'h, Dict>;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Plain(dict) => dict,
            Self::Frozen(dict) => dict,
        }
    }
}

impl<'h> HeapRead<'h, FrozenDict> {
    /// Borrows the frozen entries.
    pub(crate) fn entries(&self) -> BorrowedHeapRead<'_, 'h, Dict> {
        heap_read_ref_as_field!(self, FrozenDict, dict)
    }

    /// Hashes a frozendict as CPython does, like `frozenset(self.items())`:
    /// the XOR of each `(key, value)` pair's tuple hash, so pair order does not
    /// matter. Otherwise returns the type name of the innermost unhashable value.
    ///
    /// Keys reuse their stored hashes; only a successful hash is cached.
    pub(crate) fn hash_or_culprit(&self, vm: &mut VM<'h>) -> RunResult<Result<HashValue, String>> {
        if let Some(cached) = self.get(vm.heap).hash.get() {
            return Ok(Ok(cached));
        }
        let mut hash = 0;
        let entries = self.entries();
        let iter = entries.iter(vm)?;
        defer_drop_mut!(iter, vm);
        let mut index = 0;
        while let Some((key_hash, value)) = iter.next_key_hash_and_value(vm)? {
            // A large frozendict must not delay the execution deadline.
            vm.heap.tracker().check_time_every(index)?;
            index += 1;
            let value_hash = match hash_or_culprit(value, vm)? {
                Ok(value_hash) => value_hash,
                Err(culprit) => return Ok(Err(culprit)),
            };
            // The same fold `Tuple` uses, so this equals the hash of `frozenset(self.items())`.
            let mut pair = DefaultHasher::new();
            HashValue::new(key_hash).hash(&mut pair);
            value_hash.hash(&mut pair);
            hash ^= pair.finish();
        }
        let hash = HashValue::new(hash);
        self.get(vm.heap).hash.set(Some(hash));
        Ok(Ok(hash))
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, FrozenDict> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.entries()
            .contains_key_as(item, HashRole::FrozenDictKey, vm)
            .map(Some)
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::FrozenDict.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let len = self.get(vm.heap).dict.len();
        Ok(CallResult::Value(DictKeyIterator::allocate(self.id(), len, vm)))
    }

    fn py_len(&self, vm: &VM<'h>) -> RunResult<Option<usize>> {
        Ok(Some(self.get(vm.heap).dict.len()))
    }

    /// Equal to any `dict` or `frozendict` with the same pairs.
    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = AnyDict::read(other, vm.heap) else {
            return Ok(None);
        };
        Ok(Some(self.entries().eq_dict(&other.dict(), vm)?))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(self.hash_or_culprit(vm)?.ok())
    }

    /// `frozendict | mapping` is a frozendict of the left pairs updated with the
    /// right's; `dict | frozendict` is the dict's `__or__`, so a plain dict.
    fn py_or_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if AnyDict::read(other, vm.heap).is_none() {
            return Ok(None);
        }
        let merged = self.entries().merged_with(other, vm)?;
        Ok(Some(Value::allocate(FrozenDict::new(merged), vm.heap)))
    }

    /// Renders as `frozendict({...})`, or `frozendict()` when empty.
    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        if self.get(vm.heap).dict.is_empty() {
            return Ok(f.write_str("frozendict()")?);
        }
        f.write_str("frozendict(")?;
        self.entries().write_map_repr(f, vm, heap_ids)?;
        Ok(f.write_char(')')?)
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        match self.entries().dict_get_as(key, HashRole::FrozenDictKey, vm)? {
            Some(value) => Ok(value),
            None => Err(ExcType::key_error(key, vm)),
        }
    }
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, FrozenDict> {
    /// Copies the pairs into a dict nothing else can reach, then freezes it, as
    /// CPython's `_deepcopy_frozendict` does, so Python code running mid-copy
    /// can never hash a partial frozendict.
    #[inline(never)]
    fn py_deep_copy(&self, source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let mut guard = DropGuard::new(Dict::new(), vm);
        let (copy, vm) = guard.as_parts_mut();
        self.entries().deep_copy_pairs(memo, vm, |key, value, vm| {
            let replaced = copy.set(key, value, vm)?;
            replaced.drop_with(vm);
            Ok(())
        })?;
        // A cycle back through a mutable value may already have copied this
        // frozendict in full; CPython returns that copy, dropping this one.
        let (_, vm) = guard.as_parts_mut();
        if let Some(existing) = memo.get(source, vm)? {
            return Ok(existing);
        }
        let (copy, vm) = guard.into_parts();
        Ok(Value::allocate(FrozenDict::new(copy), vm.heap))
    }
}

/// The `frozendict` method table: `dict`'s read-only methods.
pub(crate) struct PyFrozenDictImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyFrozenDictImpl {
    type Receiver = HeapObjectRead<'heap, FrozenDict>;

    #[pymethod(Get)]
    fn get<'h>(this: &mut HeapObjectRead<'h, FrozenDict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        dict_get_method(&this.entries(), HashRole::FrozenDictKey, args, vm)
    }

    #[pymethod(Keys)]
    fn keys<'h>(this: &mut HeapObjectRead<'h, FrozenDict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("frozendict.keys", vm.heap)?;
        Ok(allocate_view(this.id(), DictKeysView::new(this.id()), vm))
    }

    #[pymethod(Values)]
    fn values<'h>(this: &mut HeapObjectRead<'h, FrozenDict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("frozendict.values", vm.heap)?;
        Ok(allocate_view(this.id(), DictValuesView::new(this.id()), vm))
    }

    #[pymethod(Items)]
    fn items<'h>(this: &mut HeapObjectRead<'h, FrozenDict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("frozendict.items", vm.heap)?;
        Ok(allocate_view(this.id(), DictItemsView::new(this.id()), vm))
    }

    /// Returns the frozendict itself, as CPython does for an exact frozendict.
    #[pymethod(Copy)]
    fn copy<'h>(this: &mut HeapObjectRead<'h, FrozenDict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("frozendict.copy", vm.heap)?;
        Ok(this.clone_value(vm.heap))
    }

    /// The pickling hook: a 1-tuple holding a plain-dict copy.
    #[pymethod(DunderGetnewargs)]
    fn __getnewargs__<'h>(
        this: &mut HeapObjectRead<'h, FrozenDict>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        args.check_zero_args("frozendict.__getnewargs__", vm.heap)?;
        let copy = this.entries().copy_as(DictKind::plain(), vm)?;
        Ok(Tuple::one(Value::allocate(copy, vm.heap), vm.heap))
    }

    #[pyclassmethod(Fromkeys)]
    fn fromkeys(_name: StaticStrings, _class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let dict = build_fromkeys(args, HashRole::FrozenDictKey, vm)?;
        Ok(CallResult::Value(Value::allocate(FrozenDict::new(dict), vm.heap)))
    }
}
