use std::{
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
    mem, ptr, vec,
};

use monty_macros::pyattrs;
use serde::ser::SerializeStruct;

use super::{DictItemsView, DictKeysView, DictValuesView, LazyHeapSet, PyTrait, repr::repr_should_truncate};
use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    builtins::Builtins,
    bytecode::{CallResult, ContainsVM, RecursionToken, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    expressions::CmpOperator,
    frozen::FrozenFunction,
    heap::{
        ContainsHeap, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead,
        HeapReadMut, HeapReadOutput, HeapReader,
    },
    intern::{Interns, StaticStrings, StringId},
    modules::{
        collections::{
            counter::{
                CounterCmp, CounterOp, counter_binary_op, counter_compare, counter_elements, counter_inplace_op,
                counter_most_common, counter_order, counter_total, counter_unary_op, counter_update,
                counter_update_method, init_args as counter_init_args,
            },
            defaultdict::defaultdict_missing,
        },
        copy::{Memo, PyDeepCopy, deep_copy, deep_copy_pair},
    },
    py_attrs::PyAttrs,
    types::{
        Tuple, Type, TypeRef,
        hash_table::{
            CloneTableEntry, Live, PyHashTable, Slot, TableCursor, TableEntry, TableProbe, TableScan, TableSource,
            TableWalk,
        },
        instance::{FastAttributeLookupResult, lookup_attribute_fast},
        iter::collect_python_iterator,
        key_hash::dict_key_hash,
        str::PyStr,
    },
    value::{VALUE_SIZE, Value, eq_bigint, eq_bytes, eq_f64, eq_i64, eq_str},
};

/// Python dict type preserving insertion order.
///
/// This type provides Python dict semantics including dynamic key-value namespaces,
/// reference counting for heap values, and standard dict methods.
///
/// # Implemented Methods
/// - `get(key[, default])` - Get value or default
/// - `keys()` - Return view of keys
/// - `values()` - Return view of values
/// - `items()` - Return view of (key, value) pairs
/// - `pop(key[, default])` - Remove and return value
/// - `clear()` - Remove all items
/// - `copy()` - Shallow copy
/// - `update(other)` - Update from dict or iterable of pairs
/// - `setdefault(key[, default])` - Get or set default value
/// - `popitem()` - Remove and return last (key, value) pair
/// - `fromkeys(iterable[, value])` - Create dict from keys (classmethod)
///
/// All dict methods from Python's builtins are implemented.
///
/// # Storage Strategy
/// Uses a `HashTable<usize>` for hash lookups combined with a dense `Vec<DictEntry>`
/// to preserve insertion order (matching Python 3.7+ behavior). The hash table maps
/// key hashes to indices in the entries vector. This design provides O(1) lookups
/// while maintaining insertion order for iteration.
///
/// # Reference Counting
/// When values are added via `set()`, their reference counts are incremented.
/// When using `from_pairs()`, ownership is transferred without incrementing refcounts
/// (caller must ensure values' refcounts account for the dict's reference).
///
/// # GC Optimization
/// The `contains_refs` flag tracks whether the dict contains any `Value::Ref` items.
/// This allows `collect_child_ids` and `py_dec_ref_ids` to skip iteration when the
/// dict contains only primitive values (ints, bools, None, etc.), significantly
/// improving GC performance for dicts of primitives.
#[derive(Debug, Default)]
pub(crate) struct Dict {
    /// The insertion-ordered key table, shared with `set`.
    table: PyHashTable<DictEntry>,
    /// True if any key or value in the dict is a `Value::Ref`. Used to skip iteration
    /// in `collect_child_ids` and `py_dec_ref_ids` when no refs are present.
    /// Only transitions from false to true (never back) since tracking removals would be O(n).
    contains_refs: bool,
    /// Whether this is a plain `dict` or a `collections.defaultdict` (and its
    /// factory). A defaultdict reuses all of `Dict`'s behaviour and only
    /// diverges on missing-key access, `type`/`repr`, and the
    /// `default_factory` attribute.
    kind: DictKind,
}

/// Distinguishes a plain `dict` from a `collections.defaultdict` or `Counter`.
///
/// Stored as one word: a plain `dict` (the overwhelmingly common case) is
/// `None`, and the special kinds box a [`DictSpecial`]. `Dict` is embedded
/// inline in `Instance` and `Module`, so every byte here is paid by the
/// `HeapData` size ceiling (see the assertion in `heap_data.rs`) — an unboxed
/// factory `Value` would push the whole heap arena's entry size up.
///
/// The real solution is inheritance, as CPython does it: both are genuine
/// `dict` subclasses there (`class Counter(dict)`; `defaultdict`'s C struct
/// embeds a `PyDictObject` and adds a `default_factory`), so they get the dict
/// surface *and* their own type identity. Monty has no inheritance and derives
/// type from the `HeapData` variant, so kinds approximate the reuse half only —
/// hence the `type(x) is Counter` divergence in `limitations/collections.md`.
/// Workable in the meantime; revisit once inheritance exists.
///
/// The defaultdict factory is a heap reference the dict owns — released in
/// [`Dict::py_dec_ref_ids`] / `DropWithContext` and reported to the cycle
/// collector alongside the entries, so those two paths MUST stay in sync.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct DictKind(Option<Box<DictSpecial>>);

/// Boxed state for the non-plain [`DictKind`]s. Private to this module —
/// everything outside speaks through `DictKind`'s constructors and `Dict`'s
/// accessors (`is_defaultdict`, `default_factory`, `kind_type`, ...).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum DictSpecial {
    /// A `collections.defaultdict`; the optional `default_factory` is invoked
    /// on a missing-key access. `None` means missing keys raise `KeyError`.
    Default(Option<Value>),
    /// A `collections.Counter`; a missing-key access returns `0` (without
    /// inserting), and it adds `most_common`/`elements`/arithmetic on top of
    /// the dict surface.
    Counter,
}

impl DictKind {
    /// A plain `dict` — no allocation.
    #[must_use]
    pub fn plain() -> Self {
        Self(None)
    }

    /// A `defaultdict` kind, taking ownership of the factory reference.
    #[must_use]
    pub fn defaultdict(factory: Option<Value>) -> Self {
        Self(Some(Box::new(DictSpecial::Default(factory))))
    }

    /// A `Counter` kind.
    #[must_use]
    pub fn counter() -> Self {
        Self(Some(Box::new(DictSpecial::Counter)))
    }

    /// Whether its factory retains an object in the interpreter heap.
    fn contains_refs(&self) -> bool {
        matches!(self.0.as_deref(), Some(DictSpecial::Default(Some(Value::Ref(_)))))
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DictEntry {
    #[serde(rename = "K")]
    key: Value,
    #[serde(rename = "V")]
    value: Value,
    /// the hash is needed here for correct use of insert_unique
    #[serde(rename = "H")]
    hash: u64,
}

/// Whether an insertion preflights the memory limit before growing.
///
/// [`GrowthCheck::Skip`] is for dicts a sandboxed program cannot grow — module
/// namespaces, whose construction cannot report a `MemoryError` (see
/// `Module::set_attr`) and whose few entries can never clear the hard-limit headroom.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GrowthCheck {
    Preflight,
    Skip,
}

impl TableEntry for DictEntry {
    #[inline]
    fn probe_key(&self) -> &Value {
        &self.key
    }

    #[inline]
    fn hash(&self) -> u64 {
        self.hash
    }

    fn tombstone() -> Self {
        Self {
            key: Value::Undefined,
            value: Value::Undefined,
            hash: 0,
        }
    }

    #[inline]
    fn is_live(&self) -> bool {
        !matches!(self.key, Value::Undefined)
    }

    fn changed_size_error() -> RunError {
        ExcType::runtime_error_dict_changed_size()
    }

    fn changed_keys_error() -> Option<RunError> {
        Some(ExcType::runtime_error_dict_changed_keys())
    }
}

impl CloneTableEntry for DictEntry {
    #[inline]
    fn clone_with_heap(&self, heap: &HeapReader<'_>) -> Self {
        Self {
            key: self.key.clone_with_heap(heap),
            value: self.value.clone_with_heap(heap),
            hash: self.hash,
        }
    }
}

impl Dict {
    /// Creates a new empty dict.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            table: PyHashTable::with_capacity(capacity),
            contains_refs: false,
            kind: DictKind::plain(),
        }
    }

    /// The live entries, in insertion order.
    #[inline]
    fn live(&self) -> Live<'_, DictEntry> {
        self.table.live()
    }

    /// Marks this dict as a `defaultdict` with the given factory (a callable or
    /// `None`), taking ownership of the factory reference. Called once at
    /// construction; the factory joins the dict's `contains_refs` accounting.
    pub fn make_defaultdict(&mut self, factory: Option<Value>) {
        if matches!(factory, Some(Value::Ref(_))) {
            self.contains_refs = true;
        }
        self.kind = DictKind::defaultdict(factory);
    }

    /// Returns whether this dict is a `defaultdict`.
    #[must_use]
    pub fn is_defaultdict(&self) -> bool {
        matches!(self.kind.0.as_deref(), Some(DictSpecial::Default(_)))
    }

    /// Marks this dict as a `collections.Counter`.
    pub fn make_counter(&mut self) {
        self.kind = DictKind::counter();
    }

    /// Returns whether this dict is a `Counter`.
    #[must_use]
    pub fn is_counter(&self) -> bool {
        matches!(self.kind.0.as_deref(), Some(DictSpecial::Counter))
    }

    /// Clones this dict's kind for a derived dict, taking a counted reference to
    /// a `defaultdict` factory.
    ///
    /// Subtype-preserving operations must handle every kind; a hand-written
    /// `is_defaultdict()` check would silently degrade a `Counter` to a plain dict.
    #[must_use]
    pub fn cloned_kind(&self, heap: &impl ContainsHeap) -> DictKind {
        match self.kind.0.as_deref() {
            None => DictKind::plain(),
            Some(DictSpecial::Default(factory)) => {
                DictKind::defaultdict(factory.as_ref().map(|f| f.clone_with_heap(heap)))
            }
            Some(DictSpecial::Counter) => DictKind::counter(),
        }
    }

    /// Adopts a kind produced by [`cloned_kind`], taking ownership of any
    /// factory reference it carries.
    pub fn set_kind(&mut self, kind: DictKind) {
        self.contains_refs |= kind.contains_refs();
        self.kind = kind;
    }

    /// Returns the Python type for this dict's kind (`dict`, `defaultdict`, or
    /// `Counter`).
    #[must_use]
    pub fn kind_type(&self) -> Type {
        match self.kind.0.as_deref() {
            None => Type::Dict,
            Some(DictSpecial::Default(_)) => Type::DefaultDict,
            Some(DictSpecial::Counter) => Type::Counter,
        }
    }

    /// Returns the `default_factory` callable, or `None` for a plain dict or a
    /// factory-less defaultdict.
    #[must_use]
    pub fn default_factory(&self) -> Option<&Value> {
        match self.kind.0.as_deref() {
            Some(DictSpecial::Default(factory)) => factory.as_ref(),
            None | Some(DictSpecial::Counter) => None,
        }
    }

    /// Replaces the `default_factory` (the `d.default_factory = ...` setter),
    /// returning the previous factory for the caller to drop. Only valid on a
    /// defaultdict.
    pub fn replace_default_factory(&mut self, factory: Option<Value>) -> Option<Value> {
        if matches!(factory, Some(Value::Ref(_))) {
            self.contains_refs = true;
        }
        // The `default_factory =` setter only calls this on an existing
        // defaultdict; the other arms are defensive.
        match self.kind.0.as_deref_mut() {
            Some(DictSpecial::Default(slot)) => mem::replace(slot, factory),
            None | Some(DictSpecial::Counter) => {
                self.kind = DictKind::defaultdict(factory);
                None
            }
        }
    }

    /// Returns whether this dict contains any heap references (`Value::Ref`).
    ///
    /// Used during allocation to determine if this container could create cycles,
    /// and in `collect_child_ids` and `py_dec_ref_ids` to skip iteration when no refs
    /// are present.
    ///
    /// Note: This flag only transitions from false to true (never back). When a ref is
    /// removed via `pop()`, we do NOT recompute the flag because that would be O(n).
    /// This is conservative - we may iterate unnecessarily if all refs were removed,
    /// but we'll never skip iteration when refs exist.
    #[inline]
    #[must_use]
    pub fn has_refs(&self) -> bool {
        self.contains_refs
    }

    /// Consumes the pairs, keeping the last value for duplicate keys.
    pub(crate) fn allocate_from_pairs(pairs: Vec<(Value, Value)>, vm: &mut VM<'_>) -> RunResult<Value> {
        let dict = Self::from_pairs(pairs, vm)?;
        Ok(Value::allocate(dict, vm.heap))
    }

    /// Creates a dict from a vector of (key, value) pairs.
    ///
    /// Assumes the caller is transferring ownership of all keys and values in the pairs.
    /// Does NOT increment reference counts since ownership is being transferred.
    /// Returns Err if any key is unhashable (e.g., list, dict).
    pub fn from_pairs(pairs: Vec<(Value, Value)>, vm: &mut VM<'_>) -> RunResult<Self> {
        let pairs_iter = pairs.into_iter();
        defer_drop_mut!(pairs_iter, vm);
        let dict = Self::with_capacity(pairs_iter.len());
        let mut dict_guard = DropGuard::new(dict, vm);
        let (dict, vm) = dict_guard.as_parts_mut();
        for (key, value) in pairs_iter {
            if let Some(old_value) = dict.set(key, value, vm)? {
                old_value.drop_with(vm);
            }
        }
        Ok(dict_guard.into_inner())
    }

    /// Inserts a JSON object entry whose key is guaranteed to be a string.
    ///
    /// This specialized path avoids the generic `py_eq`/candidate-cloning lookup
    /// used by ordinary dict insertion. JSON object keys are always strings, so
    /// we can compare keys directly by their string contents while preserving the
    /// same duplicate-key semantics as CPython (`{"a": 1, "a": 2}` keeps the
    /// last value and retains the first insertion position).
    ///
    /// Ownership follows [`Dict::set`]: `key` and `value` transfer to the dict,
    /// and are released here if the insertion exceeds the memory limit.
    pub fn set_json_string_key(&mut self, key: Value, value: Value, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
        debug_assert!(key.as_str(vm).is_some());

        if matches!(key, Value::Ref(_)) || matches!(value, Value::Ref(_)) {
            self.contains_refs = true;
        }

        let hash = key
            .py_hash(vm)?
            .expect("json object keys are always hashable strings")
            .raw();
        let key_str = key.as_str(vm).expect("json object keys are always string values");
        let found = self.table.find(hash, |entry| {
            json_key_equals_str(&entry.key, key_str, vm.heap, vm.interns)
        });

        if let Some(slot) = found {
            let old_value = mem::replace(&mut self.table.entry_mut(slot).value, value);
            key.drop_with(vm);
            Ok(Some(old_value))
        } else {
            let entry = DictEntry { key, value, hash };
            if let Err(err) = self.table.check_growth(vm.heap.tracker()) {
                entry.drop_with(vm);
                return Err(err.into());
            }
            self.table.push(entry);
            Ok(None)
        }
    }
}

/// Returns whether `key` is a string equal to `expected`.
///
/// This bypasses Python's full equality machinery because JSON object keys are
/// always strings, so content comparison is sufficient and much cheaper.
fn json_key_equals_str(key: &Value, expected: &str, heap: &Heap, interns: &Interns) -> bool {
    key.as_str_heap(heap, interns) == Some(expected)
}

impl<'h> HeapRead<'h, Dict> {
    /// Copies cached entries with the requested kind, taking ownership of its factory.
    /// A failed table copy releases the kind and any factory reference it owns.
    #[inline]
    pub(crate) fn copy_as(&self, kind: DictKind, vm: &mut VM<'h>) -> RunResult<Dict> {
        let contains_refs = self.get(vm.heap).contains_refs || kind.contains_refs();
        let mut kind_guard = DropGuard::new(kind, vm);
        Ok(Dict {
            table: self.copy_table(kind_guard.ctx())?,
            contains_refs,
            kind: kind_guard.into_inner(),
        })
    }

    /// Allocates an empty dict carrying this one's flavour — plain,
    /// `defaultdict` (with a counted reference to the same factory) or
    /// `Counter`.
    ///
    /// For rebuilding a dict whose entries are produced one at a time, where
    /// the copy must exist before it can be filled; `copy` memoizes the empty
    /// shell so a dict holding itself terminates.
    pub(crate) fn allocate_empty_like(&self, vm: &mut VM<'h>) -> HeapId {
        let kind = self.get(vm.heap).cloned_kind(vm.heap);
        let mut dict = Dict::new();
        dict.set_kind(kind);
        vm.heap.allocate(HeapData::Dict(dict))
    }

    /// Allocates an empty dict carrying this one's flavour, with a
    /// `defaultdict`'s factory deep-copied rather than shared.
    ///
    /// `defaultdict`'s reducer hands the factory to the reconstructor as its
    /// argument, so CPython deep-copies it before the memo entry exists — the
    /// same ordering `functools.partial` uses for its callable, and the reason
    /// a factory reachable from the dict recurses to the limit in both. Only
    /// `deepcopy` does this: `copy.copy` shares the factory, which is what
    /// [`allocate_empty_like`](Self::allocate_empty_like) is for.
    ///
    /// The rebuilt factory is checked exactly as the constructor checks the one
    /// it is handed, because the reconstructor *is* that constructor in
    /// CPython: a `__deepcopy__` returning a non-callable fails there too.
    fn allocate_empty_deep_copy(&self, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<HeapId> {
        let Some(factory) = self.get(vm.heap).default_factory() else {
            return Ok(self.allocate_empty_like(vm));
        };
        let factory = factory.clone_with_heap(vm.heap);
        let copied = deep_copy(&factory, memo, vm);
        factory.drop_with(vm);
        let copied = match copied? {
            // `defaultdict(None)` is the factory-less form, so a hook returning
            // `None` lands there rather than raising.
            Value::None => None,
            copied if copied.is_callable(vm) => Some(copied),
            copied => {
                copied.drop_with(vm);
                return Err(ExcType::defaultdict_factory_not_callable());
            }
        };
        let mut dict = Dict::new();
        dict.set_kind(DictKind::defaultdict(copied));
        Ok(vm.heap.allocate(HeapData::Dict(dict)))
    }

    /// Element-wise equality against another dict (matching keys and values).
    ///
    /// Shared by `Dict::py_eq_impl` and `HostClass::py_eq_impl` (which compares
    /// the dataclasses' attribute dicts).
    pub(crate) fn eq_dict(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<bool> {
        if self.get(vm.heap).len() != other.get(vm.heap).len() {
            return Ok(false);
        }
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((key, value)) = iter.next(vm)? {
            let Some(other_value) = other.dict_get(key, vm)? else {
                return Ok(false);
            };
            defer_drop!(other_value, vm);
            if !value.py_eq(other_value, vm)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Multiset equality between two Counters.
    ///
    /// CPython compares over the union of both key sets with a missing key
    /// reading as `0`, so a zero count is indistinguishable from an absent one
    /// (`Counter(a=1, b=0) == Counter(a=1)`).
    ///
    /// Applies ONLY between two Counters: against anything else
    /// `Counter.__eq__` returns `NotImplemented` and the comparison falls back
    /// to [`eq_dict`](Self::eq_dict), where a zero count *is* a real entry — so
    /// `Counter(a=1, b=0) == {'a': 1}` stays `False`.
    pub(crate) fn eq_counter(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<bool> {
        // Every count in `self` must match the other side's, missing reading as 0.
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((key, value)) = iter.next(vm)? {
            let other_value = other.dict_get(key, vm)?;
            let eq = match &other_value {
                Some(other_value) => value.py_eq(other_value, vm),
                None => value.py_eq(&Value::Int(0), vm),
            };
            if let Some(other_value) = other_value {
                other_value.drop_with(vm);
            }
            if !eq? {
                return Ok(false);
            }
        }

        // Keys only in `other` were not visited above, and must themselves be 0.
        let other_iter = other.iter(vm)?;
        defer_drop_mut!(other_iter, vm);
        while let Some((key, value)) = other_iter.next(vm)? {
            match self.dict_get(key, vm)? {
                // Already compared in the first pass.
                Some(existing) => existing.drop_with(vm),
                None => {
                    if !value.py_eq(&Value::Int(0), vm)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    /// Gets a value from the dict by key.
    ///
    /// Returns Ok(Some(value)) if key exists, Ok(None) if key doesn't exist.
    /// Returns Err if key is unhashable.
    #[inline]
    pub(crate) fn dict_get<'a>(&'a self, key: &Value, vm: &'a mut VM<'h>) -> RunResult<Option<Value>> {
        let hash = dict_key_hash(key, vm)?;
        self.get_known_hash(key, hash, vm)
    }

    /// [`dict_get`](Self::dict_get) with `key`'s hash already computed, as
    /// CPython's `_PyDict_GetItem_KnownHash`, so a caller hashing once for a
    /// lookup and a store does not run a user `__hash__` twice.
    pub(crate) fn get_known_hash(&self, key: &Value, hash: u64, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if let Some(slot) = self.find_index(key, hash, vm)? {
            let entry = self.get(vm.heap).table.entry(&slot);
            Ok(Some(entry.value.clone_with_heap(vm.heap)))
        } else {
            Ok(None)
        }
    }
}

impl Dict {
    /// Gets a value from the dict by string key name (immutable lookup).
    ///
    /// This is an O(1) lookup that doesn't require mutable heap access.
    /// Only works for string keys - returns None if the key is not found.
    pub fn get_by_str(&self, key_str: &str, heap: &Heap, interns: &Interns) -> Option<&Value> {
        // Compute hash for the string key
        let mut hasher = DefaultHasher::new();
        key_str.hash(&mut hasher);
        let hash = hasher.finish();

        self.table
            .find(hash, |entry| json_key_equals_str(&entry.key, key_str, heap, interns))
            .map(|slot| &self.table.entry(&slot).value)
    }

    /// Sets a key-value pair in the dict.
    ///
    /// The caller transfers ownership of `key` and `value` to the dict. Their refcounts
    /// are NOT incremented here - the caller is responsible for ensuring the refcounts
    /// were already incremented (e.g., via `clone_with_heap` or `evaluate_use`).
    ///
    /// If the key already exists, keeps the stored key, replaces the old value and
    /// returns it (caller now owns the old value and is responsible for its refcount).
    /// Returns Err if key is unhashable or the insertion exceeds the memory limit;
    /// either way `key` and `value` are released, so the caller must not drop them.
    pub fn set(&mut self, key: Value, value: Value, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
        vm.heap.protect_mut(self).set(key, value, vm)
    }

    /// [`Dict::set`] without the memory preflight — see [`GrowthCheck::Skip`]
    /// for when that is the right call.
    pub fn set_without_growth_check(&mut self, key: Value, value: Value, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
        vm.heap.protect_mut(self).set_without_growth_check(key, value, vm)
    }

    /// Appends an interned-string key the dict is known not to hold, skipping the
    /// probe [`Dict::set`] makes: for filling an object's attributes from a field
    /// list, whose names are distinct. A key already present would be stored twice
    /// and found once, so the caller must guarantee its absence.
    pub(crate) fn set_new_interned(&mut self, key: StringId, value: Value, vm: &mut VM<'_>) -> RunResult<()> {
        debug_assert!(
            self.get_by_str(vm.interns.get_str(key), vm.heap, vm.interns).is_none(),
            "set_new_interned on a key the dict holds"
        );
        self.contains_refs |= matches!(value, Value::Ref(_));
        let entry = DictEntry {
            key: Value::InternString(key),
            value,
            hash: vm.interns.str_hash(key).raw(),
        };
        match self.table.check_growth(vm.heap.tracker()) {
            Ok(()) => {
                self.table.push(entry);
                Ok(())
            }
            Err(err) => {
                entry.drop_with(vm);
                Err(err.into())
            }
        }
    }
}

impl<'h> HeapReadMut<'h, Dict> {
    /// Sets a key-value pair in the dict.
    ///
    /// The caller transfers ownership of `key` and `value` to the dict. Their refcounts
    /// are NOT incremented here - the caller is responsible for ensuring the refcounts
    /// were already incremented (e.g., via `clone_with_heap` or `evaluate_use`).
    ///
    /// If the key already exists, keeps the stored key, replaces the old value and
    /// returns it (caller now owns the old value and is responsible for its refcount).
    /// Returns Err if key is unhashable or the insertion exceeds the memory limit;
    /// either way `key` and `value` are released, so the caller must not drop them.
    pub fn set(&self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.set_with(key, value, vm, GrowthCheck::Preflight)
    }

    /// [`HeapReadMut::set`] without the memory preflight — see [`GrowthCheck::Skip`]
    /// for when that is the right call.
    pub fn set_without_growth_check(&self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.set_with(key, value, vm, GrowthCheck::Skip)
    }

    /// Sets an interned-string key with no VM and no memory preflight, for a dump
    /// upgrade that runs before any VM exists. Keys match by string content alone,
    /// so this suits only a dict whose keys are all strings, such as a class namespace.
    /// Returns the replaced value for the caller to drop.
    pub(crate) fn set_interned_str(
        &self,
        key: StringId,
        value: Value,
        heap: &mut HeapReader<'h>,
        interns: &Interns,
    ) -> Option<Value> {
        let key_str = interns.get_str(key);
        let hash = interns.str_hash(key).raw();
        let found = self
            .get(heap)
            .table
            .find(hash, |entry| json_key_equals_str(&entry.key, key_str, heap, interns));
        let dict = self.get_mut(heap);
        dict.contains_refs |= matches!(value, Value::Ref(_));
        let entry = DictEntry {
            key: Value::InternString(key),
            value,
            hash,
        };
        if let Some(slot) = found {
            let old = dict.table.replace(slot, entry);
            old.key.drop_with(heap);
            Some(old.value)
        } else {
            dict.table.push(entry);
            None
        }
    }

    /// [`set`](Self::set) with `key`'s hash already computed, as CPython's
    /// `_PyDict_SetItem_KnownHash`; `hash` must be the dict key hash of `key`.
    pub(crate) fn set_known_hash(
        &self,
        key: Value,
        value: Value,
        hash: u64,
        vm: &mut VM<'h>,
    ) -> RunResult<Option<Value>> {
        self.set_hashed(key, value, hash, vm, GrowthCheck::Preflight)
    }

    fn set_with(&self, key: Value, value: Value, vm: &mut VM<'h>, growth: GrowthCheck) -> RunResult<Option<Value>> {
        match dict_key_hash(&key, vm) {
            Ok(hash) => self.set_hashed(key, value, hash, vm, growth),
            Err(e) => {
                key.drop_with(vm);
                value.drop_with(vm);
                Err(e)
            }
        }
    }

    /// Stores `key` under its precomputed `hash`, releasing both values on error.
    fn set_hashed(
        &self,
        key: Value,
        value: Value,
        hash: u64,
        vm: &mut VM<'h>,
        growth: GrowthCheck,
    ) -> RunResult<Option<Value>> {
        // Track if we're adding a reference for GC optimization
        if matches!(key, Value::Ref(_)) || matches!(value, Value::Ref(_)) {
            self.get_mut(vm.heap).contains_refs = true;
        }

        // The probe can run a user `__eq__`, which may raise
        let found = match self.find_index(&key, hash, vm) {
            Ok(found) => found,
            Err(e) => {
                key.drop_with(vm);
                value.drop_with(vm);
                return Err(e);
            }
        };

        if let Some(slot) = found {
            // Key exists: as in CPython, keep the stored key and its position and
            // rebind only the value, so `d = {1: 'a'}; d[True] = 'b'` gives `{1: 'b'}`
            let entry = self.get_mut(vm.heap).table.entry_mut(slot);
            let old_value = mem::replace(&mut entry.value, value);

            // Decrement refcount for the new key (the stored key is kept)
            key.drop_with(vm);
            // Transfer ownership of the old value to caller (no clone needed)
            Ok(Some(old_value))
        } else {
            let entry = DictEntry { key, value, hash };
            if growth == GrowthCheck::Preflight
                && let Err(err) = self.get(vm.heap).table.check_growth(vm.heap.tracker())
            {
                entry.drop_with(vm);
                return Err(err.into());
            }
            self.get_mut(vm.heap).table.push(entry);
            Ok(None)
        }
    }

    /// Removes and returns a key-value pair from the dict.
    ///
    /// Returns Ok(Some((key, value))) if key exists, Ok(None) if key doesn't exist.
    /// Returns Err if key is unhashable.
    ///
    /// Reference counting: does not decrement refcounts for removed key and value;
    /// caller assumes ownership and is responsible for managing their refcounts.
    pub fn pop(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Option<(Value, Value)>> {
        // Find the key using the candidate-based lookup
        let (found, _hash) = self.find_index_hash(key, vm)?;

        if let Some(slot) = found {
            let entry = self.get_mut(vm.heap).table.remove(slot);
            Ok(Some((entry.key, entry.value)))
        } else {
            Ok(None)
        }
    }
}

/// Validates and inserts each pair before advancing the source.
pub(crate) const DICT_SOURCE: &str = r"
def __monty_dict(object, extras, dict_type, value_error):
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
        result[key] = value
        index += 1
    result.update(extras)
    return result
";

impl Dict {
    /// Returns the number of key-value pairs in the dict.
    #[must_use]
    pub fn len(&self) -> usize {
        self.table.len()
    }

    /// Returns true if the dict is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns an iterator over references to (key, value) pairs.
    pub fn iter(&self) -> DictEntriesIter<'_> {
        self.into_iter()
    }

    /// Clones the pair after `cursor`, applying the dict iterator's guards.
    ///
    /// For Rust-side walks that run Python between steps and so cannot hold a
    /// borrow across them — `copy.deepcopy` copying a dict or an instance's
    /// `__dict__` — and raise as CPython's `for k, v in d.items()` would.
    pub(crate) fn clone_next_pair(
        &self,
        cursor: &mut TableCursor,
        heap: &HeapReader<'_>,
    ) -> RunResult<Option<(Value, Value)>> {
        Ok(self
            .table
            .step(cursor)?
            .map(|entry| (entry.key.clone_with_heap(heap), entry.value.clone_with_heap(heap))))
    }

    /// The next live `(key, value)` after the last one `scan` yielded, for a
    /// walk that tolerates mutation between steps — see [`TableScan`].
    pub(crate) fn scan_next<'a>(&'a self, scan: &mut TableScan) -> Option<(&'a Value, &'a Value)> {
        scan.next(&self.table).map(|entry| (&entry.key, &entry.value))
    }

    /// Creates a dict from the `dict([mapping_or_pairs], **kwargs)` constructor call.
    ///
    /// Supported forms:
    /// - `dict()` returns an empty dict.
    /// - `dict(existing_dict)` returns a shallow copy of the dict.
    /// - `dict(iterable_of_pairs)` consumes `(key, value)` pairs from the iterable.
    /// - `dict(**kwargs)` inserts keyword arguments as string keys.
    ///
    /// Keyword arguments are applied after the optional positional source, matching
    /// CPython precedence (`dict([('a', 1)], a=2)` yields `{'a': 2}`).
    ///
    /// A mapping's `keys()` takes precedence over iteration.
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
        let DictInitArgs { source, extras } = DictInitArgs::from_args(args, vm)?;

        // dict() or dict(**kwargs)
        let Some(source) = source else {
            return Self::init_sync(vm, None, extras).map(CallResult::Value);
        };

        let mut inputs = DropGuard::new((source, extras), vm);
        let ((source, extras), vm) = inputs.as_parts_mut();

        // Synchronous path
        if let Some(value) = Self::try_init_sync(vm, source, extras)? {
            return Ok(CallResult::Value(value));
        }

        // Suspendable path
        // Unpacking a pair can also suspend.
        let extra = Self::init_sync(vm, None, mem::replace(extras, KwargsValues::Empty))?;
        let ((source, _), vm) = inputs.into_parts();
        vm.call_frozen_exact(
            FrozenFunction::Dict,
            [
                source,
                extra,
                Value::Builtin(Builtins::Type(Type::Dict)),
                Value::Builtin(Builtins::Type(Type::ValueError)),
            ],
        )
    }

    /// Copy native dictionaries using cached hashes or read a custom mapping by key.
    /// `Ok(None)` leaves the arguments for the fallback.
    fn try_init_sync(vm: &mut VM<'_>, source: &mut Value, extras: &mut KwargsValues) -> RunResult<Option<Value>> {
        if source.get_as::<Self>(vm.heap).is_some() {
            let source = mem::replace(source, Value::Undefined);
            let extras = mem::replace(extras, KwargsValues::Empty);
            return Self::init_sync(vm, Some(source), extras).map(Some);
        }
        if let Some(keys) = mapping_keys(source, vm)? {
            let mut result = DropGuard::new(Self::new(), vm);
            let (dict, vm) = result.as_parts_mut();
            let target = vm.heap.protect_mut(dict);
            target.merge_mapping(source, keys, vm)?;
            target.merge_from_kwargs(mem::replace(extras, KwargsValues::Empty), vm)?;
            let (dict, vm) = result.into_parts();
            return Ok(Some(Value::allocate(dict, vm.heap)));
        }
        Ok(None)
    }

    /// Constructs a dict synchronously from already parsed arguments.
    pub(crate) fn init_sync(vm: &mut VM<'_>, source: Option<Value>, extras: KwargsValues) -> RunResult<Value> {
        let dict = Self::build_sync(vm, source, extras)?;
        Ok(Value::allocate(dict, vm.heap))
    }

    pub(crate) fn build_sync(vm: &mut VM<'_>, source: Option<Value>, extras: KwargsValues) -> RunResult<Self> {
        let dict = Self::new();
        let mut dict_guard = DropGuard::new(dict, vm);

        {
            let (dict, vm) = dict_guard.as_parts_mut();
            let mut kwargs_guard = DropGuard::new(extras, vm);

            if let Some(other_value) = source {
                let mut source_guard = DropGuard::new(other_value, kwargs_guard.ctx());
                let (source, vm) = source_guard.as_parts();
                if let Some(source) = source.read_as::<Self>(vm.heap) {
                    // Reuse cached hashes without key callbacks; dict() discards Counter/defaultdict metadata.
                    let copy = source.copy_as(DictKind::plain(), vm)?;
                    mem::replace(dict, copy).drop_with(vm);
                } else {
                    let (source, vm) = source_guard.into_parts();
                    dict_merge_from_value(dict, source, vm)?;
                }
            }

            let kwargs = kwargs_guard.into_inner();
            dict_merge_from_kwargs(dict, kwargs, vm)?;
        }

        Ok(dict_guard.into_inner())
    }
}

/// Argument shape for `dict([source], **kwargs)`.
///
/// `source` is an optional positional (mapping or iterable of pairs).
/// `extras` collects every additional keyword argument so they can be merged
/// into the dict after the source.
#[derive(FromArgs)]
#[from_args(name = "dict")]
pub(crate) struct DictInitArgs {
    #[from_args(pos_only, default)]
    pub(crate) source: Option<Value>,
    #[from_args(varkwargs)]
    pub(crate) extras: KwargsValues,
}

/// Heap-only equality for probe candidates, mirroring `py_eq` for pairs whose
/// comparison can never re-enter the VM.
///
/// Returns `None` when the pair may need the VM (user `__eq__`, container
/// recursion, or a cross-type pair the native helpers do not decide); the
/// caller then falls back to the guarded snapshot path. Runs no user code, so
/// it is safe to call while the index-table borrow is held.
pub(crate) fn probe_native_eq(candidate: &Value, key: &Value, vm: &VM<'_>) -> Option<bool> {
    // `py_eq` starts with identity, so this must too (it is what makes a NaN
    // key findable).
    if candidate.is(key) {
        Some(true)
    } else {
        match candidate {
            Value::Bool(b) => eq_i64(i64::from(*b), key, vm),
            Value::Int(i) => eq_i64(*i, key, vm),
            Value::Float(f) => eq_f64(*f, key, vm),
            Value::InternLongInt(id) => eq_bigint(vm.interns.get_long_int(*id), key, vm),
            Value::InternString(id) => eq_str(vm.interns.get_str(*id), key, vm),
            Value::InlineString(text) => eq_str(text.as_str(), key, vm),
            Value::InternBytes(id) => eq_bytes(vm.interns.get_bytes(*id), key, vm),
            Value::Ref(id) => match vm.heap.get(*id) {
                HeapData::Str(s) => eq_str(s.as_str(), key, vm),
                HeapData::Bytes(b) => eq_bytes(b.as_slice(), key, vm),
                HeapData::LongInt(li) => eq_bigint(li.inner(), key, vm),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Whether an equality comparison involving `value` can never re-enter the VM.
///
/// True for immediates and for heap types whose `py_eq` is fully native.
/// Instances and dataclasses dispatch to user `__eq__`, and containers
/// (tuples, frozensets) recurse into element comparisons that might; those and
/// any unlisted heap type return false. A conservative fast-path filter for
/// the dict/set probes, not a complete classification.
pub(crate) fn eq_is_native(value: &Value, heap: &Heap) -> bool {
    match value {
        Value::Ref(id) => matches!(
            heap.get(*id),
            HeapData::Str(_) | HeapData::Bytes(_) | HeapData::LongInt(_) | HeapData::Range(_)
        ),
        _ => true,
    }
}

/// Probing and walking a live dict goes through the shared table machinery: the
/// mutation-safety reasoning is stated once, in [`TableSource`], rather than
/// kept in step across two copies.
impl<'h> TableSource<'h> for HeapRead<'h, Dict> {
    type Entry = DictEntry;

    fn table<'r>(&'r self, vm: &'r VM<'h>) -> &'r PyHashTable<DictEntry> {
        &self.get(vm.heap).table
    }
}

impl<'h> HeapRead<'h, Dict> {
    /// Hashes `key` and looks it up, returning the hash alongside the result.
    ///
    /// Callers need the hash to insert with, and a dict key that will not hash
    /// is a `TypeError` naming the dict — the only two things that distinguish
    /// this from [`TableProbe::find_index`], which does the probing.
    fn find_index_hash(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<(Option<Slot>, u64)> {
        let hash = dict_key_hash(key, vm)?;
        Ok((self.find_index(key, hash, vm)?, hash))
    }

    /// Checks whether the dict contains a given key.
    pub(crate) fn contains_key(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        let (found, _hash) = self.find_index_hash(key, vm)?;
        Ok(found.is_some())
    }

    /// Returns a stack-borrowed lending iterator over the dict's
    /// `(key, value)` entries in insertion order, holding a recursion-depth
    /// token for its lifetime.
    ///
    /// Named `iter` despite returning a non-stdlib lending iterator (see
    /// [`DictIter`]) because that's the obvious entry point for "iterate
    /// this container".
    #[expect(clippy::iter_not_returning_iterator)]
    pub(crate) fn iter(&self, vm: &mut VM<'h>) -> RunResult<DictIter<'_, 'h>> {
        DictIter::new(self, vm)
    }
}

/// Snapshot a custom mapping's keys before fetching any values. Only a missing
/// `keys` attribute permits falling back to iteration over pairs.
fn mapping_keys(source: &Value, vm: &mut VM<'_>) -> RunResult<Option<Vec<Value>>> {
    if !source.is_instance(vm.heap) {
        return Ok(None);
    }
    let attr = PyStr::Interned(vm.interns.intern_static(StaticStrings::Keys));
    let method = match lookup_attribute_fast(source, &attr, vm) {
        FastAttributeLookupResult::Found(method) => method,
        FastAttributeLookupResult::Missing | FastAttributeLookupResult::HostLookup => return Ok(None),
        FastAttributeLookupResult::Inconclusive => {
            // CPython probes for `keys` before looking it up again to call it.
            // Only a descriptor can observe both reads.
            match source
                .py_getattr(&attr, vm)
                .and_then(|result| result.require_synchronous(vm))
            {
                Ok(probe) => probe.drop_with(vm),
                Err(err) if err.is_catchable(ExcType::AttributeError) => return Ok(None),
                Err(err) => return Err(err),
            }
            source.py_getattr(&attr, vm)?.require_synchronous(vm)?
        }
    };
    defer_drop!(method, vm);
    let keys = vm.evaluate_function(method, ArgValues::Empty)?;
    defer_drop!(keys, vm);
    let iterator = keys
        .clone_with_heap(vm)
        .into_py_iter(vm)
        .and_then(|result| result.require_synchronous(vm));
    match iterator {
        Ok(iterator) => collect_python_iterator(iterator, vm).map(Some),
        Err(err) if err.is_catchable(ExcType::TypeError) => Err(ExcType::type_error(format_args!(
            "{}.keys() must return an iterable, not {}",
            source.py_type_name(vm),
            keys.py_type_name(vm)
        ))),
        Err(err) => Err(err),
    }
}

impl<'h> HeapReadMut<'h, Dict> {
    /// Merges key-value pairs from a dict, custom mapping or iterable of pairs.
    ///
    /// For dict sources, uses HeapReader::read() to access the source dict through
    /// the heap, enabling self-referential updates like `d.update(d)`.
    fn merge_from_value(&self, other_value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        let mut guard = DropGuard::new(other_value, vm);
        let (other_value, vm) = guard.as_parts_mut();
        if let Value::Ref(id) = other_value {
            let src_id = *id;
            if let HeapReadOutput::Dict(src) = vm.heap.read(src_id) {
                // Self-merges preserve all entries; only later keyword overrides can change them.
                if ptr::eq(self.get(vm.heap), src.get(vm.heap)) {
                    return Ok(());
                }

                let iter = src.iter(vm)?;
                defer_drop_mut!(iter, vm);
                while let Some(entry) = iter.walk.next(vm)? {
                    let key = entry.key.clone_with_heap(vm.heap);
                    let value = entry.value.clone_with_heap(vm.heap);
                    let old_value = self.set_known_hash(key, value, entry.hash, vm)?;
                    old_value.drop_with(vm);
                }

                // guard drops other_value here
                return Ok(());
            }
        }

        if let Some(keys) = mapping_keys(other_value, vm)? {
            return self.merge_mapping(other_value, keys, vm);
        }
        let (other_value, vm) = guard.into_parts();
        self.merge_from_iterable_pairs(other_value, vm)
    }

    /// Fetch each value just before inserting it, preserving partial updates on error.
    fn merge_mapping(&self, source: &Value, keys: Vec<Value>, vm: &mut VM<'h>) -> RunResult<()> {
        let keys = keys.into_iter();
        defer_drop_mut!(keys, vm);
        for key in keys {
            let mut pending = DropGuard::new(key, vm);
            let (key, vm) = pending.as_parts();
            let value = source.py_getitem(key, vm)?;
            let (key, vm) = pending.into_parts();
            self.set(key, value, vm)?.drop_with(vm);
        }
        Ok(())
    }

    /// Merges key-value pairs from an iterable of 2-item pairs.
    fn merge_from_iterable_pairs(&self, iterable: Value, vm: &mut VM<'h>) -> RunResult<()> {
        let iter = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
        defer_drop!(iter, vm);
        let mut iter = iter.read(vm);

        let mut index = 0;
        while let Some(item) = iter.py_next(vm)? {
            let (key, value) = unpack_update_pair(item, index, vm)?;
            if let Some(old_value) = self.set(key, value, vm)? {
                old_value.drop_with(vm);
            }
            index += 1;
        }

        Ok(())
    }

    /// Merges kwargs into self.
    fn merge_from_kwargs(&self, kwargs: KwargsValues, vm: &mut VM<'h>) -> RunResult<()> {
        let kwargs_iter = kwargs.into_iter();
        defer_drop_mut!(kwargs_iter, vm);
        for (key, value) in kwargs_iter {
            let old_value = self.set(key, value, vm)?;
            old_value.drop_with(vm);
        }
        Ok(())
    }
}

/// Iterator over borrowed (key, value) pairs in a dict, tombstones skipped.
///
/// Carries the live count rather than deriving a bound from the slice, which
/// holds however many tombstones — callers rely on an exact `size_hint`.
pub(crate) struct DictEntriesIter<'a>(Live<'a, DictEntry>);

impl<'a> Iterator for DictEntriesIter<'a> {
    type Item = (&'a Value, &'a Value);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|e| (&e.key, &e.value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }

    fn fold<B, F>(self, init: B, mut f: F) -> B
    where
        F: FnMut(B, Self::Item) -> B,
    {
        self.0.fold(init, |acc, e| f(acc, (&e.key, &e.value)))
    }
}

impl<'a> IntoIterator for &'a Dict {
    type Item = (&'a Value, &'a Value);
    type IntoIter = DictEntriesIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        DictEntriesIter(self.live())
    }
}

/// Iterator over owned (key, value) pairs from a consumed dict.
pub(crate) struct DictIntoIter(vec::IntoIter<DictEntry>);

impl DictIntoIter {
    /// Borrows the keys that have not yet been yielded.
    pub(crate) fn remaining_keys(&self) -> impl Iterator<Item = &Value> {
        self.0.as_slice().iter().map(|entry| &entry.key)
    }
}

impl Iterator for DictIntoIter {
    type Item = (Value, Value);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|e| (e.key, e.value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for DictIntoIter {}

impl IntoIterator for Dict {
    type Item = (Value, Value);
    type IntoIter = DictIntoIter;
    fn into_iter(mut self) -> Self::IntoIter {
        DictIntoIter(self.table.take_entries().into_iter())
    }
}

/// Stack-borrowed lending iterator over a heap-allocated [`Dict`]'s
/// `(key, value)` entries in insertion order.
///
/// Borrows a [`HeapRead`] for its lifetime, retaining its object guard or
/// protected source for the duration of iteration.
///
/// **Yield modes.** Pick the variant that matches the caller's natural
/// pattern to avoid redundant `clone_with_heap` / `drop_with` work:
///
/// - [`next`](Self::next) returns `Option<(&Value, &Value)>`. The iterator
///   owns the most-recently-yielded pair (using [`Value::Undefined`] as the
///   empty sentinel) and drops the previous pair at the start of each call,
///   so "use and discard" call sites do **not** need a per-item
///   `defer_drop!`.
/// - [`next_value`](Self::next_value) returns only a borrowed value, avoiding
///   key refcount churn for value-only operations.
/// - [`next_owned`](Self::next_owned) returns `Option<(Value, Value)>` and
///   clones straight into the return value, leaving the internal slot
///   `Undefined`. Prefer this when feeding pairs into a sink that takes
///   ownership (e.g. [`HeapReadMut::set`], `Set::add`) — going through `next`
///   forces a second `clone_with_heap` per element.
///
/// Mixing the yield modes is supported: every step drops whatever the slot
/// held before doing its work.
///
/// **Recursion guard.** Acquires a [`RecursionToken`] at construction and
/// releases it via [`DropWithContext`]. The iterator MUST be wrapped in
/// [`defer_drop_mut!`] so the token (and any in-flight pair) is released on
/// every exit path — dict iteration almost always calls back into
/// `py_eq` / `py_hash` (membership lookups, comparison) which recurse on
/// cyclic structures.
///
/// **Mutation policy.** The initial length is captured at construction. If
/// the dict's size changes between steps, the next step returns
/// `RuntimeError: dictionary changed size during iteration` (matching
/// CPython and Monty's dict-iterator behavior). Same-size updates (replacing
/// a value at an existing key) are allowed and observable.
pub(crate) struct DictIter<'a, 'h> {
    walk: TableWalk<'a, 'h, HeapRead<'h, Dict>>,
    token: RecursionToken,
    /// Most-recently-yielded pair. Both fields are `Value::Undefined` when
    /// nothing is held — drops on that variant are no-ops, so `next` can
    /// unconditionally release the previous slot before fetching the next.
    current_key: Value,
    current_value: Value,
}

impl<'a, 'h> DictIter<'a, 'h> {
    fn new(dict: &'a HeapRead<'h, Dict>, vm: &mut VM<'h>) -> RunResult<Self> {
        let token = vm.recursion_token()?;
        Ok(Self {
            walk: TableWalk::new(dict, vm),
            token,
            current_key: Value::Undefined,
            current_value: Value::Undefined,
        })
    }

    /// Transfer the next key and cached hash without retaining the value.
    pub(crate) fn next_hashed_key(&mut self, vm: &mut VM<'h>) -> RunResult<Option<(Value, u64)>> {
        self.release(vm);
        Ok(self
            .walk
            .next(vm)?
            .map(|entry| (entry.key.clone_with_heap(vm.heap), entry.hash)))
    }

    /// Advances the iterator and returns borrows of the next `(key, value)`
    /// pair, or `Ok(None)` on exhaustion. The returned references are valid
    /// until the next call to `next` (or until the iterator is dropped).
    ///
    /// Returns `Err(RuntimeError)` if the dict's size has changed since
    /// construction.
    pub(crate) fn next<'i>(&'i mut self, vm: &mut VM<'h>) -> RunResult<Option<(&'i Value, &'i Value)>> {
        self.release(vm);
        let Some(entry) = self.walk.next(vm)? else {
            return Ok(None);
        };
        self.current_key = entry.key.clone_with_heap(vm.heap);
        self.current_value = entry.value.clone_with_heap(vm.heap);
        Ok(Some((&self.current_key, &self.current_value)))
    }

    /// Advances the iterator and returns a borrow of the next key.
    ///
    /// Prefer this for key-only operations so dictionary values are not cloned.
    /// The returned reference is valid until the next call that advances the
    /// iterator, or until the iterator is dropped.
    pub(crate) fn next_key<'i>(&'i mut self, vm: &mut VM<'h>) -> RunResult<Option<&'i Value>> {
        self.release(vm);
        let Some(entry) = self.walk.next(vm)? else {
            return Ok(None);
        };
        self.current_key = entry.key.clone_with_heap(vm.heap);
        Ok(Some(&self.current_key))
    }

    /// Advances the iterator and returns a borrow of the next value.
    ///
    /// Prefer this for value-only operations so dictionary keys are not cloned.
    /// The returned reference is valid until the next call that advances the
    /// iterator, or until the iterator is dropped.
    pub(crate) fn next_value<'i>(&'i mut self, vm: &mut VM<'h>) -> RunResult<Option<&'i Value>> {
        self.release(vm);
        let Some(entry) = self.walk.next(vm)? else {
            return Ok(None);
        };
        self.current_value = entry.value.clone_with_heap(vm.heap);
        Ok(Some(&self.current_value))
    }

    /// Advances the iterator and returns the next `(key, value)` pair as
    /// owned values, transferring ownership to the caller.
    ///
    /// Prefer this over [`next`](Self::next) when the call site immediately
    /// needs owned values — e.g. to feed into a function that consumes a
    /// `Value` like `Set::add` or `Dict::set`. Going through `next` instead
    /// would clone the pair into the iterator's internal slot, then force the
    /// caller to re-`clone_with_heap` it, doubling the refcount churn.
    ///
    /// The iterator's internal slot is left `Undefined` after this call, so
    /// callers can freely mix `next` and `next_owned` on the same iterator.
    pub(crate) fn next_owned(&mut self, vm: &mut VM<'h>) -> RunResult<Option<(Value, Value)>> {
        self.release(vm);
        let Some(entry) = self.walk.next(vm)? else {
            return Ok(None);
        };
        let pair = (entry.key.clone_with_heap(vm.heap), entry.value.clone_with_heap(vm.heap));
        Ok(Some(pair))
    }

    /// Shared step for the iterator's borrowed and owned yield modes.
    ///
    /// Releases the previously-yielded pair before the next step (a no-op
    /// when each field is `Undefined`).
    fn release(&mut self, vm: &mut VM<'h>) {
        mem::replace(&mut self.current_key, Value::Undefined).drop_with(vm.heap);
        mem::replace(&mut self.current_value, Value::Undefined).drop_with(vm.heap);
    }
}

impl<'h, C: ContainsVM<'h>> DropWithContext<C> for DictIter<'_, 'h> {
    fn drop_with(self, container: &mut C) {
        self.current_key.drop_with(container);
        self.current_value.drop_with(container);
        self.token.drop_with(container);
    }
}

impl<'h> HeapRead<'h, Dict> {
    /// Writes the plain `{k: v, ...}` mapping repr — the body shared by `dict`
    /// and the `defaultdict(<factory>, <body>)` wrapper.
    fn write_map_repr(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        if self.get(vm.heap).is_empty() {
            return Ok(f.write_str("{}")?);
        }

        // Check depth limit before recursing
        let Ok(mut guard) = vm.recursion_guard() else {
            return Ok(f.write_str("{...}")?);
        };
        let vm = &mut *guard;

        f.write_char('{')?;
        // Iterate the live slots like CPython, cloning only the current pair
        // (refcount bumps — required because the reprs below run user
        // `__repr__` code that may drop the dict's references). The slot is
        // looked up afresh each step, so mid-repr mutation cannot panic:
        // inserted entries append and are printed, and a deletion leaves a
        // tombstone the walk steps over rather than a shift that would drop
        // the next entry — both as CPython does.
        let mut scan = TableScan::default();
        let mut printed = 0;
        while let Some((key, value)) = self.get(vm.heap).scan_next(&mut scan) {
            let pair = (key.clone_with_heap(vm.heap), value.clone_with_heap(vm.heap));
            defer_drop!(pair, vm);
            let (key, value) = pair;
            if printed > 0 {
                if repr_should_truncate(printed, vm)? {
                    f.write_str(", ...[timeout]")?;
                    break;
                }
                f.write_str(", ")?;
            }
            printed += 1;
            key.py_repr_fmt(f, vm, heap_ids)?;
            f.write_str(": ")?;
            value.py_repr_fmt(f, vm, heap_ids)?;
        }
        f.write_char('}')?;

        Ok(())
    }

    /// Writes the `{k: v, ...}` body for a Counter repr, ordered by count
    /// descending (`most_common` order) rather than insertion order.
    fn write_counter_map_repr(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let Ok(mut guard) = vm.recursion_guard() else {
            return Ok(f.write_str("{...}")?);
        };
        let vm = &mut *guard;

        // Snapshot the entries BEFORE ordering: the reprs printed below run
        // user `__repr__` code that can mutate the Counter, so the ordered
        // indices must refer to the snapshot, not live entries.
        let pairs = self.clone_all_pairs(vm)?;
        defer_drop!(pairs, vm);
        // The counts clone and the order indices live alongside the pair
        // snapshot — preflight them too so an over-budget Counter raises a
        // graceful `MemoryError` instead of hitting the allocator hard limit.
        vm.heap
            .tracker()
            .check_allocation(pairs.len().saturating_mul(VALUE_SIZE + mem::size_of::<usize>()))?;
        let counts = pairs.iter().map(|(_, value)| value.clone_with_heap(vm.heap)).collect();
        // CPython's `Counter.__repr__` falls back to insertion order when the counts
        // cannot be ordered: it catches the `TypeError` from `most_common()`.
        let order = match counter_order(counts, vm) {
            Ok(order) => order,
            Err(RunError::Exc(raise)) if Type::from(raise.exc.exc_type()).is_subclass_of(Type::TypeError) => {
                (0..pairs.len()).collect()
            }
            Err(err) => return Err(err),
        };
        f.write_char('{')?;
        for (n, &i) in order.iter().enumerate() {
            if n > 0 {
                if repr_should_truncate(n, vm)? {
                    f.write_str(", ...[timeout]")?;
                    break;
                }
                f.write_str(", ")?;
            }
            let (key, value) = &pairs[i];
            key.py_repr_fmt(f, vm, heap_ids)?;
            f.write_str(": ")?;
            value.py_repr_fmt(f, vm, heap_ids)?;
        }
        f.write_char('}')?;
        Ok(())
    }

    /// Snapshots pairs before callbacks such as Counter count comparisons can mutate the dict.
    pub(crate) fn clone_all_pairs(&self, vm: &mut VM<'h>) -> RunResult<Vec<(Value, Value)>> {
        self.snapshot_entries(vm, |entry, heap| {
            (entry.key.clone_with_heap(heap), entry.value.clone_with_heap(heap))
        })
    }
}

impl<'h> HeapReadMut<'h, Dict> {
    /// Handles dict attribute assignment. Only `defaultdict.default_factory` is
    /// settable, and it accepts *any* value (see the note below); it returns the
    /// previous factory for the caller to drop. Every other attribute — and any
    /// attribute on a plain dict — raises the generic no-setattr
    /// `AttributeError`. Consumes `value`.
    fn set_default_factory_attr(&self, attr: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if self.get(vm.heap).is_defaultdict() && attr.static_string(vm) == Some(StaticStrings::DefaultFactory) {
            // Deliberately unvalidated: CPython's setter is a plain member
            // assignment, so a non-callable is stored and only raises
            // `'int' object is not callable` when a missing key finally calls it.
            // (The *constructor* does check — see `modules::collections::defaultdict`.)
            if matches!(value, Value::None) {
                Ok(self.get_mut(vm.heap).replace_default_factory(None))
            } else {
                Ok(self.get_mut(vm.heap).replace_default_factory(Some(value)))
            }
        } else {
            let type_name = self.get(vm.heap).kind_type().name();
            value.drop_with(vm);
            Err(ExcType::attribute_error_no_setattr(type_name, attr.as_str(vm)))
        }
    }
}

/// `PyTrait` implementation for a heap-backed `Dict` object.
///
/// All methods access the dict data through short-lived borrows from the heap via
/// `self.get(vm.heap)`, and mutation methods use `self.get_mut(vm.heap)`. This avoids
/// taking the dict out of the heap, enabling self-referential operations like `d.update(d)`.
impl<'h> PyTrait<'h> for HeapObjectRead<'h, Dict> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    /// `in` on a dict tests its *keys*, matching CPython.
    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.contains_key(item, vm).map(Some)
    }

    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).kind_type().into()
    }

    fn py_set_attr(&mut self, name: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        let old_value = self.set_default_factory_attr(name, value, vm)?;
        old_value.drop_with(vm);
        Ok(())
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(DictKeyIterator::allocate(
            self.id(),
            self.get(vm.heap).len(),
            vm,
        )))
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        i64::try_from(self.get(vm.heap).len())
            .map(|length| Some(CallResult::Value(Value::Int(length))))
            .map_err(|_| ExcType::overflow_c_ssize_t())
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = other.read_as::<Dict>(vm.heap) else {
            return Ok(None);
        };
        // Two Counters compare as multisets (zero counts ignored); any
        // other pairing is plain dict equality.
        if self.get(vm.heap).is_counter() && other.get(vm.heap).is_counter() {
            Ok(Some(self.eq_counter(&other, vm)?))
        } else {
            Ok(Some(self.eq_dict(&other, vm)?))
        }
    }

    /// Two Counters compare as multisets; every other pairing defers to `py_cmp`,
    /// which has no dict ordering and so raises `TypeError` — CPython's
    /// `Counter.__lt__` likewise returns `NotImplemented` for a non-Counter,
    /// which is why `Counter(a=1) < {'a': 2}` never becomes a dict comparison.
    fn py_cmp_op(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let cmp = match op {
            CmpOperator::Lt => CounterCmp::Lt,
            CmpOperator::LtE => CounterCmp::Le,
            CmpOperator::Gt => CounterCmp::Gt,
            CmpOperator::GtE => CounterCmp::Ge,
            // Only the four ordering operators reach `py_cmp_op`.
            _ => return Ok(None),
        };
        let Some(other) = other.read_as::<Dict>(vm.heap) else {
            return Ok(None);
        };
        if self.get(vm.heap).is_counter() && other.get(vm.heap).is_counter() {
            Ok(Some(counter_compare(self, &other, cmp, vm)?))
        } else {
            Ok(None)
        }
    }

    fn py_neg_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.counter_unary(true, vm)
    }

    fn py_pos_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.counter_unary(false, vm)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.counter_binary(other, CounterOp::Add, vm)
    }

    fn py_sub_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.counter_binary(other, CounterOp::Sub, vm)
    }

    fn py_and_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.counter_binary(other, CounterOp::And, vm)
    }

    /// `Counter | Counter` is the multiset union; any other pair of dicts
    /// merges (PEP 584), and a non-dict on the right is left to the caller's
    /// `TypeError`.
    fn py_or_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match self.counter_binary(other, CounterOp::Or, vm)? {
            Some(union) => Ok(Some(union)),
            None => dict_or(self, other, vm),
        }
    }

    fn py_iadd_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.counter_inplace(other, CounterOp::Add, vm)
    }

    fn py_isub_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.counter_inplace(other, CounterOp::Sub, vm)
    }

    fn py_iand_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.counter_inplace(other, CounterOp::And, vm)
    }

    /// `d |= other` is `d.update(other)` for a plain dict or defaultdict, so
    /// it accepts any mapping or iterable of pairs; a Counter keeps its
    /// multiset union.
    fn py_ior_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        if !self.counter_inplace(other, CounterOp::Or, vm)? {
            self.merge_from_value(other.clone_with_heap(vm), vm)?;
        }
        Ok(true)
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        // A defaultdict renders as `defaultdict(<factory repr>, <dict repr>)`.
        if self.get(vm.heap).is_defaultdict() {
            f.write_str("defaultdict(")?;
            let factory = self.get(vm.heap).default_factory().map(|v| v.clone_with_heap(vm.heap));
            match factory {
                Some(factory) => {
                    defer_drop!(factory, vm);
                    factory.py_repr_fmt(f, vm, heap_ids)?;
                }
                None => f.write_str("None")?,
            }
            f.write_str(", ")?;
            self.write_map_repr(f, vm, heap_ids)?;
            return Ok(f.write_char(')')?);
        }
        // A Counter renders as `Counter({<items in most-common order>})`, or
        // `Counter()` when empty.
        if self.get(vm.heap).is_counter() {
            if self.get(vm.heap).is_empty() {
                return Ok(f.write_str("Counter()")?);
            }
            f.write_str("Counter(")?;
            self.write_counter_map_repr(f, vm, heap_ids)?;
            return Ok(f.write_char(')')?);
        }
        self.write_map_repr(f, vm, heap_ids)
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        // A defaultdict exposes `default_factory`; every other attribute (and all
        // attributes on a plain dict) falls through to the caller's generic error.
        if self.get(vm.heap).is_defaultdict() && attr.static_string(vm) == Some(StaticStrings::DefaultFactory) {
            let factory = self
                .get(vm.heap)
                .default_factory()
                .map_or(Value::None, |v| v.clone_with_heap(vm.heap));
            Ok(Some(CallResult::Value(factory)))
        } else {
            Ok(None)
        }
    }

    /// A Counter reads a missing key as `0` *without* inserting it. A
    /// defaultdict's miss inserts `factory()` instead, which re-enters the VM
    /// and so cannot happen behind this `&self` — see `heap_data::heap_subscript`.
    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        match self.dict_get(key, vm)? {
            Some(value) => Ok(value),
            None if self.get(vm.heap).is_counter() => Ok(Value::Int(0)),
            None => Err(ExcType::key_error(key, vm)),
        }
    }

    fn py_setitem(&mut self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        // Drop the old value if one was replaced
        if let Some(old_value) = self.set(key, value, vm)? {
            old_value.drop_with(vm);
        }
        Ok(())
    }

    fn py_delitem(&self, key: Value, vm: &mut VM<'h>) -> RunResult<()> {
        defer_drop!(key, vm);
        if let Some((stored_key, value)) = self.pop(key, vm)? {
            [stored_key, value].drop_with(vm);
            Ok(())
        } else if self.get(vm.heap).is_counter() {
            Ok(())
        } else {
            Err(ExcType::key_error(key, vm))
        }
    }
}

impl<'h> HeapObjectRead<'h, Dict> {
    /// Runs a binary `Counter` operator (`+ - & |`), which needs *both* operands
    /// to be Counters.
    ///
    /// Any other pairing reports `None` so the caller raises its ordinary
    /// `TypeError`, matching CPython: `Counter.__add__` returns `NotImplemented`
    /// for a non-Counter, and a plain dict has no `+` of its own.
    fn counter_binary(&self, other: &Value, op: CounterOp, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(other) = other.read_as::<Dict>(vm.heap) else {
            return Ok(None);
        };
        if self.get(vm.heap).is_counter() && other.get(vm.heap).is_counter() {
            Ok(Some(counter_binary_op(self, &other, op, vm)?))
        } else {
            Ok(None)
        }
    }

    /// Runs an in-place `Counter` operator (`+= -= &= |=`), which needs only the
    /// *left* operand to be a Counter, mutating it and reporting `true`.
    ///
    /// CPython's `__iadd__`/etc. accept any mapping on the right (`c += {'a': 2}`)
    /// and reject a non-mapping with whatever the underlying `other.items()` /
    /// `other[elem]` raises — so once the left is a Counter this owns the
    /// operation, error paths included. A plain dict reports `false`, falling
    /// back to the binary operator.
    fn counter_inplace(&mut self, other: &Value, op: CounterOp, vm: &mut VM<'h>) -> RunResult<bool> {
        if self.get(vm.heap).is_counter() {
            counter_inplace_op(self, other, op, vm)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Runs a unary `Counter` operator (`+c` / `-c`), which strips the counts
    /// that are not positive (negating first for `-c`) into a fresh Counter.
    ///
    /// A plain dict has no unary form and reports `None` for the caller's
    /// `TypeError`.
    fn counter_unary(&self, negate: bool, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if self.get(vm.heap).is_counter() {
            Ok(Some(counter_unary_op(self, negate, vm)?))
        } else {
            Ok(None)
        }
    }
}

impl HeapItem for Dict {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        // Release the default_factory (a defaultdict with a heap-ref factory, e.g.
        // a lambda). MUST be reported here and in `for_each_child_id` identically.
        if let Some(DictSpecial::Default(Some(factory))) = self.kind.0.as_deref_mut()
            && let Value::Ref(id) = factory
        {
            stack.push(*id);
            #[cfg(feature = "memory-model-checks")]
            factory.dec_ref_forget();
        }
        // Skip iteration if no refs - major GC optimization for dicts of primitives
        if !self.contains_refs {
            return;
        }
        // Only called on a dict being freed, so its entries can be taken.
        for entry in &mut self.table.take_entries() {
            if let Value::Ref(id) = &entry.key {
                stack.push(*id);
                #[cfg(feature = "memory-model-checks")]
                entry.key.dec_ref_forget();
            }
            if let Value::Ref(id) = &entry.value {
                stack.push(*id);
                #[cfg(feature = "memory-model-checks")]
                entry.value.dec_ref_forget();
            }
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for Dict {
    fn drop_with(self, heap: &mut C) {
        self.table.drop_with(heap);
        self.kind.drop_with(heap);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for DictKind {
    fn drop_with(self, heap: &mut C) {
        if let Some(special) = self.0
            && let DictSpecial::Default(Some(factory)) = *special
        {
            factory.drop_with(heap);
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for DictEntry {
    fn drop_with(self, heap: &mut C) {
        self.key.drop_with(heap);
        self.value.drop_with(heap);
    }
}

/// Copies entries into the requested kind; callers choose whether to preserve the subtype.
fn dict_copy<'h>(dict: &HeapRead<'h, Dict>, kind: DictKind, vm: &mut VM<'h>) -> RunResult<Value> {
    let copy = dict.copy_as(kind, vm)?;
    Ok(Value::allocate(copy, vm.heap))
}

/// `left | right` for two dicts: a new dict of `left`'s pairs updated with
/// `right`'s, or `None` when `right` is not a dict.
///
/// A defaultdict on either side wins the result's kind (its `__or__` and
/// `__ror__` both build a defaultdict with its own factory, the left one
/// first); otherwise the result is a plain dict, as `PyDict_Copy` of a
/// Counter is, so `Counter | dict` and `dict | Counter` are plain dicts.
fn dict_or<'h>(left: &HeapRead<'h, Dict>, right: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
    let Some(right_dict) = right.read_as::<Dict>(vm.heap) else {
        return Ok(None);
    };
    let left_len = left.get(vm.heap).len();
    check_pairs_into_fresh_dict(left_len, vm)?;
    let pairs = left.clone_all_pairs(vm)?;
    let merged = Dict::from_pairs(pairs, vm)?;
    let mut merged_guard = DropGuard::new(merged, vm);
    let (merged, vm) = merged_guard.as_parts_mut();
    dict_merge_from_value(merged, right.clone_with_heap(vm), vm)?;
    let (mut merged, vm) = merged_guard.into_parts();
    // Cloned after the merge, the only step that can fail, so the factory
    // reference a defaultdict kind holds needs no guard of its own.
    let kind = if left.get(vm.heap).is_defaultdict() {
        left.get(vm.heap).cloned_kind(vm.heap)
    } else if right_dict.get(vm.heap).is_defaultdict() {
        right_dict.get(vm.heap).cloned_kind(vm.heap)
    } else {
        DictKind::plain()
    };
    merged.set_kind(kind);
    Ok(Some(Value::allocate(merged, vm.heap)))
}

/// Implements Python's `dict.update([other], **kwargs)` method.
///
/// Updates the dict with key-value pairs from `other` and/or `kwargs`.
/// If `other` is a dict, copies its key-value pairs.
/// If `other` is an iterable, expects pairs of (key, value).
/// Keyword arguments are also added to the dict.
pub(crate) fn dict_update<'h>(dict: &HeapReadMut<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let DictUpdateArgs { source, extras } = DictUpdateArgs::from_args(args, vm)?;
    merge_entries(dict, DictInitArgs { source, extras }, vm)
}

/// `dict.__init__` counts only positional arguments, even with keyword entries.
fn init_entries<'h>(dict: &HeapReadMut<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let count = args.count();
    if count > 1 {
        args.drop_with(vm);
        Err(ExcType::type_error_at_most("dict", 1, count))
    } else {
        merge_entries(dict, DictInitArgs::from_args(args, vm)?, vm)
    }
}

/// Both `dict.__init__` and `dict.update` keep existing entries and apply keywords last.
fn merge_entries<'h>(dict: &HeapReadMut<'h, Dict>, args: DictInitArgs, vm: &mut VM<'h>) -> RunResult<Value> {
    let mut extras = DropGuard::new(args.extras, vm);
    if let Some(source) = args.source {
        dict.merge_from_value(source, extras.ctx())?;
    }
    dict.merge_from_kwargs(extras.into_inner(), vm)?;
    Ok(Value::None)
}

/// Argument shape for `dict.update([other], **kwargs)`.
///
/// Mirrors [`DictInitArgs`] — an optional positional source plus arbitrary
/// kwargs that are merged into the dict after the source.
#[derive(FromArgs)]
#[from_args(name = "update")]
struct DictUpdateArgs {
    #[from_args(pos_only, default)]
    source: Option<Value>,
    #[from_args(varkwargs)]
    extras: KwargsValues,
}

/// Merges key-value pairs from either a dict or an iterable of 2-item pairs.
///
/// This is shared between `dict()` construction and `dict.update()` so both
/// entry points follow identical positional-source semantics.
fn dict_merge_from_value(dict: &mut Dict, other_value: Value, vm: &mut VM<'_>) -> RunResult<()> {
    let mut other_value_guard = DropGuard::new(other_value, vm);
    {
        let (other_value, vm) = other_value_guard.as_parts();
        if let Some(src_dict) = other_value.get_as::<Dict>(vm.heap) {
            // The snapshot stays live while the pairs are applied, so charge it
            // up front. Only the snapshot: how much the target grows depends on
            // how many of these keys it already holds, and charging for all of
            // them refuses merges that would have fit (`a | b` over shared keys).
            check_pair_snapshot(src_dict.len(), vm)?;
            // Clone key-value pairs from the source dict.
            let pairs: Vec<(Value, Value)> = src_dict
                .iter()
                .map(|(k, v)| (k.clone_with_heap(vm), v.clone_with_heap(vm)))
                .collect();

            // Apply pairs into the target dict. A key whose `__hash__` raises
            // fails `set` midway, so the guard releases the pairs not yet applied.
            let pairs_iter = pairs.into_iter();
            defer_drop_mut!(pairs_iter, vm);
            for (key, value) in pairs_iter {
                let old_value = dict.set(key, value, vm)?;
                old_value.drop_with(vm);
            }
            return Ok(());
        }
    }

    // Non-dict values are interpreted as iterable-of-pairs.
    let other_value = other_value_guard.into_inner();
    dict_merge_from_iterable_pairs(dict, other_value, vm)
}

/// Preflights the `(key, value)` snapshot a dict-to-dict merge copies out.
///
/// The snapshot is a known-size bulk allocation made inside one builtin call
/// with no instruction checkpoint, so it is refused here rather than after the
/// fact. The target's own growth is left to the ordinary checkpoints, being
/// unknowable until the keys are compared.
fn check_pair_snapshot(len: usize, vm: &VM<'_>) -> RunResult<()> {
    Ok(vm.heap.tracker().check_allocation(len.saturating_mul(2 * VALUE_SIZE))?)
}

/// Preflights a snapshot of `len` pairs and the fresh dict `from_pairs` builds
/// from it while the snapshot is still live, so copying a near-limit mapping
/// raises `MemoryError` rather than jumping past the allocator's hard ceiling.
/// The growth term is exact only because the destination starts empty.
pub(crate) fn check_pairs_into_fresh_dict(len: usize, vm: &VM<'_>) -> RunResult<()> {
    Ok(vm
        .heap
        .tracker()
        .check_allocation(len.saturating_mul(2 * VALUE_SIZE + mem::size_of::<DictEntry>() + mem::size_of::<usize>()))?)
}

/// Merges key-value pairs from an iterable of 2-item iterables.
///
/// Each item from `iterable` is treated as `(key, value)`; see
/// [`unpack_update_pair`] for the errors a malformed item raises.
fn dict_merge_from_iterable_pairs(dict: &mut Dict, iterable: Value, vm: &mut VM<'_>) -> RunResult<()> {
    let iter = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(iter, vm);
    let mut iter = iter.read(vm);

    let mut index = 0;
    while let Some(item) = iter.py_next(vm)? {
        let (key, value) = unpack_update_pair(item, index, vm)?;
        if let Some(old_value) = dict.set(key, value, vm)? {
            old_value.drop_with(vm);
        }
        index += 1;
    }

    Ok(())
}

/// Splits the `index`th item of a `dict.update()` sequence into its key and
/// value, taking ownership of `item`.
///
/// An item of the wrong length raises CPython's `ValueError`, which names
/// the element's full length: an over-long item is drained to count it,
/// polling the time limit as it goes.
fn unpack_update_pair(item: Value, index: usize, vm: &mut VM<'_>) -> RunResult<(Value, Value)> {
    let pair_iter = item.into_py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(pair_iter, vm);
    let mut pair_iter = pair_iter.read(vm);

    let Some(key) = pair_iter.py_next(vm)? else {
        return Err(ExcType::value_error_update_sequence_length(index, 0));
    };
    let mut key_guard = DropGuard::new(key, vm);

    let Some(value) = pair_iter.py_next(key_guard.ctx())? else {
        return Err(ExcType::value_error_update_sequence_length(index, 1));
    };
    let mut value_guard = DropGuard::new(value, key_guard.ctx());

    let mut length = 2;
    while let Some(extra) = pair_iter.py_next(value_guard.ctx())? {
        extra.drop_with(value_guard.ctx());
        length += 1;
        value_guard.ctx().heap.tracker().check_memory_time_every(length)?;
    }
    if length != 2 {
        return Err(ExcType::value_error_update_sequence_length(index, length));
    }

    let value = value_guard.into_inner();
    let key = key_guard.into_inner();
    Ok((key, value))
}

/// Merges keyword arguments into a dict.
///
/// This helper drains `kwargs` safely on error so all values are dropped
/// correctly, then inserts each key-value pair into `dict`.
fn dict_merge_from_kwargs(dict: &mut Dict, kwargs: KwargsValues, vm: &mut VM<'_>) -> RunResult<()> {
    let kwargs_iter = kwargs.into_iter();
    defer_drop_mut!(kwargs_iter, vm);
    for (key, value) in kwargs_iter {
        let old_value = dict.set(key, value, vm)?;
        old_value.drop_with(vm);
    }
    Ok(())
}

// Custom serde implementation for Dict.
// Serializes entries, contains_refs, and kind; rebuilds the indices hash table on deserialize.
impl serde::Serialize for Dict {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("Dict", 3)?;
        state.serialize_field("E", &self.table)?;
        state.serialize_field("C", &self.contains_refs)?;
        state.serialize_field("K", &self.kind)?;
        state.end()
    }
}

impl<'de> serde::Deserialize<'de> for Dict {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct DictFields {
            #[serde(rename = "E")]
            table: PyHashTable<DictEntry>,
            #[serde(rename = "C")]
            contains_refs: bool,
            #[serde(rename = "K")]
            kind: DictKind,
        }
        let fields = DictFields::deserialize(deserializer)?;
        Ok(Self {
            table: fields.table,
            contains_refs: fields.contains_refs,
            kind: fields.kind,
        })
    }
}

/// Shared dictionary iterator position and mutation sentinel.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct DictIteratorState {
    dict: HeapId,
    /// Position and both of CPython's `dictiterobject` guards.
    #[serde(flatten)]
    cursor: TableCursor,
}

impl DictIteratorState {
    /// Validates the guards and yields the next live entry of `dict`.
    ///
    /// Steps a copy of the cursor, since the cursor lives in the iterator's
    /// heap entry and `dict` is borrowed from another; the caller stores it
    /// back with the heap borrow released, on an error too.
    fn step<'d>(&self, dict: &'d Dict) -> (TableCursor, RunResult<Option<&'d DictEntry>>) {
        let mut cursor = self.cursor.clone();
        let entry = dict.table.step(&mut cursor);
        (cursor, entry)
    }

    /// Returns the captured number of entries not yet yielded.
    fn size_hint(&self) -> usize {
        self.cursor.size_hint()
    }
}

/// Iterator yielding dictionary keys.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DictKeyIterator(DictIteratorState);

/// Iterator yielding dictionary `(key, value)` tuples.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DictItemIterator(DictIteratorState);

/// Iterator yielding dictionary values.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DictValueIterator(DictIteratorState);

macro_rules! impl_dict_iterator {
    ($ty:ty, $python_type:expr, $heap_variant:path, $next:expr) => {
        impl $ty {
            /// Allocates an iterator retaining `dict`.
            pub(crate) fn allocate(dict: HeapId, expected_len: usize, vm: &mut VM<'_>) -> Value {
                let id = vm.heap.allocate($heap_variant(Self(DictIteratorState {
                    dict,
                    cursor: TableCursor::new(expected_len),
                })));
                vm.heap.inc_ref(dict);
                Value::Ref(id)
            }

            /// Returns the retained dictionary id for GC tracing.
            pub(crate) fn source_id(&self) -> HeapId {
                self.0.dict
            }

            /// Returns the captured number of entries not yet yielded.
            pub(crate) fn size_hint(&self) -> usize {
                self.0.size_hint()
            }
        }

        impl HeapItem for $ty {
            fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
                stack.push(self.source_id());
            }
        }

        impl<'h> PyTrait<'h> for HeapObjectRead<'h, $ty> {
            fn py_is_iterable(&self, _: &VM<'h>) -> bool {
                true
            }

            fn py_type(&self, _: &VM<'h>) -> TypeRef {
                $python_type.into()
            }

            fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
                Ok(None)
            }

            fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
                Ok(CallResult::Value(self.clone_value(vm.heap)))
            }

            fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
                $next(self, vm).map(|item| item.map(CallResult::Value))
            }
        }
    };
}

impl_dict_iterator!(
    DictKeyIterator,
    Type::DictKeyIterator,
    HeapData::DictKeyIterator,
    |this: &HeapReadMut<'h, DictKeyIterator>, vm: &mut VM<'h>| {
        let (cursor, item) = {
            let HeapData::Dict(dict) = vm.heap.get(this.get(vm.heap).source_id()) else {
                unreachable!("dict iterator must retain a dict")
            };
            let (cursor, entry) = this.get(vm.heap).0.step(dict);
            (
                cursor,
                entry.map(|entry| entry.map(|entry| entry.key.clone_with_heap(vm.heap))),
            )
        };
        this.get_mut(vm.heap).0.cursor = cursor;
        item
    }
);

impl_dict_iterator!(
    DictItemIterator,
    Type::DictItemIterator,
    HeapData::DictItemIterator,
    |this: &HeapReadMut<'h, DictItemIterator>, vm: &mut VM<'h>| {
        let (cursor, item) = {
            let HeapData::Dict(dict) = vm.heap.get(this.get(vm.heap).source_id()) else {
                unreachable!("dict iterator must retain a dict")
            };
            let (cursor, entry) = this.get(vm.heap).0.step(dict);
            (
                cursor,
                entry.map(|entry| {
                    entry.map(|entry| {
                        Tuple::two(
                            [entry.key.clone_with_heap(vm.heap), entry.value.clone_with_heap(vm.heap)],
                            vm.heap,
                        )
                    })
                }),
            )
        };
        this.get_mut(vm.heap).0.cursor = cursor;
        item
    }
);

impl_dict_iterator!(
    DictValueIterator,
    Type::DictValueIterator,
    HeapData::DictValueIterator,
    |this: &HeapReadMut<'h, DictValueIterator>, vm: &mut VM<'h>| {
        let (cursor, item) = {
            let HeapData::Dict(dict) = vm.heap.get(this.get(vm.heap).source_id()) else {
                unreachable!("dict iterator must retain a dict")
            };
            let (cursor, entry) = this.get(vm.heap).0.step(dict);
            (
                cursor,
                entry.map(|entry| entry.map(|entry| entry.value.clone_with_heap(vm.heap))),
            )
        };
        this.get_mut(vm.heap).0.cursor = cursor;
        item
    }
);

impl<'h> PyDeepCopy<'h> for HeapRead<'h, Dict> {
    /// Copies a dict, keys included, keeping its `defaultdict` / `Counter` flavour.
    #[inline(never)]
    fn py_deep_copy(&self, source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let copy_id = self.allocate_empty_deep_copy(memo, vm)?;
        let mut guard = DropGuard::new(Value::Ref(copy_id), vm);
        let (copy, vm) = guard.as_parts_mut();
        memo.insert(source, copy, vm)?;
        let expected_len = self.get(vm.heap).len();
        // The copy ends up the same width as the source — the guard below
        // rejects a mid-walk resize rather than following it — so the whole
        // destination table is preflighted here, as `py_iadd` preflights the
        // growth it is about to cause.
        vm.heap
            .tracker()
            .check_allocation(expected_len.saturating_mul(2 * VALUE_SIZE))?;
        // Copying a pair runs Python, which can mutate the source; the cursor
        // raises as CPython's `for key, value in x.items()` does.
        let mut cursor = TableCursor::new(expected_len);
        for index in 0.. {
            let (_, vm) = guard.as_parts_mut();
            vm.heap.tracker().check_time_every(index)?;
            let Some((key, value)) = self.get(vm.heap).clone_next_pair(&mut cursor, vm.heap)? else {
                break;
            };
            let (key_copy, value_copy) = deep_copy_pair(key, value, memo, vm)?;
            let HeapReadOutput::Dict(dest) = vm.heap.read(copy_id) else {
                unreachable!("copy was allocated as a dict")
            };
            // `set` takes ownership of the pair and releases it on failure.
            if let Some(replaced) = dest.set(key_copy, value_copy, vm)? {
                replaced.drop_with(vm);
            }
        }
        let (copy, _) = guard.into_parts();
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use monty_types::ResourceTracker;

    use super::{Dict, DictKind};
    use crate::{
        heap::{DropWithContext, TrackedHeap},
        run::{Program, SessionTables},
        types::List,
    };

    /// The requested kind can add heap references that were absent from the source table.
    #[test]
    fn copy_as_tracks_the_requested_factory_for_gc() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let factory = List::empty(&heap);
        let kind = DictKind::defaultdict(Some(factory));
        let source = Dict::new();
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            let copy = vm.heap.protect(&source).copy_as(kind, vm).unwrap();
            assert!(copy.contains_refs);
            assert!(copy.is_defaultdict());
            copy.drop_with(vm);
        });
    }
}

pub(crate) struct PyDictImpl;

#[pyattrs(pytrait_adapters(__iter__))]
impl<'heap> PyAttrs<'heap> for PyDictImpl {
    type Receiver = HeapObjectRead<'heap, Dict>;

    #[pystaticmethod(DunderNew)]
    fn __new__(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        Type::Dict.native_new(args, vm)
    }

    #[pymethod(DunderInit)]
    fn __init__<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        init_entries(this, args, vm)
    }

    #[pymethod(DunderContains)]
    fn __contains__<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let key = args.get_one_arg("dict.__contains__", vm.heap)?;
        defer_drop!(key, vm);
        Ok(Value::Bool(this.contains_key(key, vm)?))
    }

    #[pymethod(Get)]
    fn get<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (key, default) = args.get_one_two_args("get", vm.heap)?;
        // Release both arguments if hashing or equality raises.
        let mut pending = DropGuard::new((key, default), vm);
        let ((key, _), vm) = pending.as_parts();
        if let Some(value) = this.dict_get(key, vm)? {
            Ok(value)
        } else {
            let ((key, default), vm) = pending.into_parts();
            key.drop_with(vm);
            Ok(default.unwrap_or(Value::None))
        }
    }

    #[pymethod(Keys)]
    fn keys<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("dict.keys", vm.heap)?;
        let view = Value::allocate(DictKeysView::new(this.id()), vm.heap);
        vm.heap.inc_ref(this.id());
        Ok(view)
    }

    #[pymethod(Values)]
    fn values<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("dict.values", vm.heap)?;
        let view = Value::allocate(DictValuesView::new(this.id()), vm.heap);
        vm.heap.inc_ref(this.id());
        Ok(view)
    }

    #[pymethod(Items)]
    fn items<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("dict.items", vm.heap)?;
        let view = Value::allocate(DictItemsView::new(this.id()), vm.heap);
        vm.heap.inc_ref(this.id());
        Ok(view)
    }

    #[pymethod(Pop)]
    fn pop<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        // dict.pop() accepts 1 or 2 arguments (key, optional default)
        let (key, default) = args.get_one_two_args("pop", vm.heap)?;
        defer_drop!(key, vm);
        let mut default_guard = DropGuard::new(default, vm);
        let vm = default_guard.ctx();
        // CPython skips hashing the key when popping from an empty dict.
        let popped = if this.get(vm.heap).is_empty() {
            None
        } else {
            this.pop(key, vm)?
        };
        if let Some((old_key, value)) = popped {
            // Drop the old key - we don't need it
            old_key.drop_with(vm);
            Ok(value)
        } else {
            let (default, vm) = default_guard.into_parts();
            // No matching key - return default if provided, else KeyError
            if let Some(d) = default {
                Ok(d)
            } else {
                Err(ExcType::key_error(key, vm))
            }
        }
    }

    #[pymethod(Clear)]
    fn clear<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("dict.clear", vm.heap)?;
        // Keep contains_refs set for conservative GC.
        this.get_mut(vm.heap).table.take_entries().drop_with(vm.heap);
        Ok(Value::None)
    }

    #[pymethod(Copy)]
    fn copy<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("dict.copy", vm.heap)?;
        dict_copy(this, DictKind::plain(), vm)
    }

    #[pymethod(Update)]
    fn update<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        dict_update(this, args, vm)
    }

    #[pymethod(Setdefault)]
    fn setdefault<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (key, default) = args.get_one_two_args("setdefault", vm.heap)?;
        // Hashing/equality can raise before either argument is stored.
        let mut pending = DropGuard::new((key, default), vm);
        let ((key, _), vm) = pending.as_parts();
        let (found, hash) = this.find_index_hash(key, vm)?;
        if let Some(slot) = found {
            Ok(this.get(vm.heap).table.entry(&slot).value.clone_with_heap(vm.heap))
        } else {
            // No Python code runs after the probe, so insertion can reuse its hash without another lookup.
            this.get(vm.heap).table.check_growth(vm.heap.tracker())?;
            let ((key, default), vm) = pending.into_parts();
            let default = default.unwrap_or(Value::None);
            let result = default.clone_with_heap(vm.heap);
            let dict = this.get_mut(vm.heap);
            dict.contains_refs |= matches!(key, Value::Ref(_)) || matches!(default, Value::Ref(_));
            dict.table.push(DictEntry {
                key,
                value: default,
                hash,
            });
            Ok(result)
        }
    }

    #[pymethod(Popitem)]
    fn popitem<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("dict.popitem", vm.heap)?;
        let this = this.get_mut(vm.heap);
        if this.is_empty() {
            return Err(ExcType::key_error_popitem_empty_dict());
        }

        // Remove the last entry (LIFO order). Nothing shifts, so only its bucket
        // goes — no O(n) reindex.
        let entry = this.table.pop_last().expect("dict is not empty");

        // Create tuple (key, value)
        Ok(Tuple::two([entry.key, entry.value], vm.heap))
    }

    #[pyclassmethod(Fromkeys)]
    fn fromkeys(_name: StaticStrings, class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let kind = if class == Type::DefaultDict {
            DictKind::defaultdict(None)
        } else {
            DictKind::plain()
        };
        // CPython names the bare method (`fromkeys expected …`), not `dict.fromkeys`,
        // for both `dict` and the inherited `defaultdict.fromkeys`.
        let (iterable, default) = args.get_one_two_args("fromkeys", vm.heap)?;
        let default = default.unwrap_or(Value::None);
        defer_drop!(default, vm);

        let iter = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
        defer_drop!(iter, vm);
        let mut iter = iter.read(vm);

        let dict = Dict::new();
        let mut dict_guard = DropGuard::new(dict, vm);

        {
            let (dict, vm) = dict_guard.as_parts_mut();

            while let Some(key) = iter.py_next(vm)? {
                let old_value = dict.set(key, default.clone_with_heap(vm), vm)?;
                old_value.drop_with(vm);
            }
        }

        let mut dict = dict_guard.into_inner();
        dict.set_kind(kind);
        Ok(CallResult::Value(Value::allocate(dict, vm.heap)))
    }
}

/// `defaultdict` installs its factory before `dict` validates the remaining arguments.
#[derive(FromArgs)]
#[from_args(name = "defaultdict")]
struct DefaultDictInitArgs {
    #[from_args(pos_only, default = Value::None)]
    factory: Value,
    #[from_args(varargs)]
    rest: Vec<Value>,
    #[from_args(varkwargs)]
    extras: KwargsValues,
}

pub(crate) struct PyDefaultDictImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyDefaultDictImpl {
    type Receiver = HeapObjectRead<'heap, Dict>;

    #[pymethod(DunderInit)]
    fn __init__<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let DefaultDictInitArgs { factory, rest, extras } = DefaultDictInitArgs::from_args(args, vm)?;
        let factory = match factory {
            Value::None => None,
            value if value.is_callable(vm) => Some(value),
            value => {
                (value, (rest, extras)).drop_with(vm);
                return Err(ExcType::defaultdict_factory_not_callable());
            }
        };
        this.get_mut(vm.heap).replace_default_factory(factory).drop_with(vm);
        init_entries(this, ArgValues::from_parts(rest, extras), vm)
    }

    #[pymethod(Copy)]
    fn copy<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("dict.copy", vm.heap)?;
        let kind = this.get(vm.heap).cloned_kind(vm.heap);
        dict_copy(this, kind, vm)
    }

    #[pymethod(DunderMissing)]
    fn __missing__<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let key = args.get_one_arg("__missing__", vm.heap)?;
        defer_drop!(key, vm);
        defaultdict_missing(this, key, vm)
    }
}

pub(crate) struct PyCounterImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyCounterImpl {
    type Receiver = HeapObjectRead<'heap, Dict>;

    #[pymethod(DunderInit)]
    fn __init__<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let DictInitArgs { source, extras } = counter_init_args(args, vm)?;
        counter_update(this, source, extras, false, vm)?;
        Ok(Value::None)
    }

    #[pymethod(Copy)]
    fn copy<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("dict.copy", vm.heap)?;
        let kind = this.get(vm.heap).cloned_kind(vm.heap);
        dict_copy(this, kind, vm)
    }

    #[pymethod(Update)]
    fn update<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        counter_update_method(this, args, false, vm)
    }

    #[pymethod(MostCommon)]
    fn most_common<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        counter_most_common(this, args, vm)
    }

    #[pymethod(Elements)]
    fn elements<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        counter_elements(this, args, vm)
    }

    #[pymethod(Total)]
    fn total<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("total", vm.heap)?;
        counter_total(this, vm)
    }

    #[pymethod(Subtract)]
    fn subtract<'h>(this: &mut HeapObjectRead<'h, Dict>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        counter_update_method(this, args, true, vm)
    }

    #[pyclassmethod(Fromkeys)]
    fn fromkeys(_name: StaticStrings, _class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        args.drop_with(vm);
        Err(ExcType::not_implemented("Counter.fromkeys() is undefined.  Use Counter(iterable) instead.").into())
    }
}
