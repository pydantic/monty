//! `functools.lru_cache` / `functools.cache` — a callable that memoizes another
//! callable's results.
//!
//! Hits return directly from native lookup. Misses enter captured Python
//! bytecode which calls the wrapped callable and then a private store helper.
//! Pending keys and arguments are ordinary frame locals, including across
//! host suspension and snapshots; the VM needs no cache-specific return effects.

use std::{
    fmt::Write,
    iter::successors,
    mem::{replace, take},
};

use monty_macros::pyattrs;
use serde::{Deserialize, Serialize, Serializer};

use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    builtins::type_of_ref,
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    hash::{HashValue, identity_hash},
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapId, HeapItem, HeapObjectRead, HeapReadOutput},
    intern::StaticStrings,
    py_attrs::PyAttrs,
    types::{
        Dict, LazyHeapSet, NamedTuple, PyTrait, Tuple, Type, TypeRef,
        hash_table::{PyHashTable, Slot, TableEntry, TableProbe, TableSource},
        key_hash::plain_hash,
        str::PyStr,
        tuple::TupleVec,
    },
    value::{EitherStr, Value},
};

/// Suspendable cache miss that stores a result only after the wrapped call succeeds.
pub(crate) const CACHE_MISS_SOURCE: &str = r"
def __monty_cache_miss(store, cache, key, function, args, kwargs):
    result = function(*args, **kwargs)
    store(cache, key, result)
    return result
";

/// A memoizing wrapper around another callable.
///
/// Owns its callable, keys, and results. Both heap cleanup and cycle tracing
/// must enumerate them: cached arguments and results can refer back to the wrapper.
///
/// A bounded cache links its entries from the least to the most recently used, by index. It only
/// removes an entry to store another in the same slot, so its table never compacts.
#[derive(Debug, Deserialize)]
#[serde(from = "DumpedLruCache<Value>")]
pub(crate) struct LruCache {
    /// Owned callable, exposed as `__wrapped__`; `None` for a configured
    /// decorator awaiting the function to wrap.
    func: Option<Value>,
    /// Entry ceiling; `None` is unbounded (`cache`), `Some(0)` caches nothing.
    maxsize: Option<u64>,
    /// Whether arguments of different types are cached separately.
    typed: bool,
    /// Calls answered from the cache, as reported by `cache_info()`.
    hits: u64,
    /// Calls that reached the wrapped callable, including ones it then raised
    /// from and ones `maxsize=0` never stored.
    misses: u64,
    /// Call key (see [`make_key`]) to result.
    cache: PyHashTable<CacheEntry>,
    /// The least recently used entry, or [`NO_ENTRY`] in an empty or unbounded cache.
    oldest: u32,
    /// The most recently used entry, or [`NO_ENTRY`] in an empty or unbounded cache.
    newest: u32,
}

/// Marks the ends of the recency list.
const NO_ENTRY: u32 = u32::MAX;

impl LruCache {
    /// Wraps `func` (taking ownership), or, with `None`, stands in as the
    /// decorator that will wrap the next callable it is given.
    fn new(func: Option<Value>, maxsize: Option<u64>, typed: bool) -> Self {
        Self {
            func,
            maxsize,
            typed,
            hits: 0,
            misses: 0,
            cache: PyHashTable::default(),
            oldest: NO_ENTRY,
            newest: NO_ENTRY,
        }
    }

    /// The wrapped callable (`__wrapped__`), or `None` for a decorator awaiting one.
    pub(crate) fn wrapped(&self) -> Option<&Value> {
        self.func.as_ref()
    }

    /// Invokes `on_child` for each heap id this wrapper owns (GC trace hook).
    ///
    /// MUST report exactly the ids [`HeapItem::py_dec_ref_ids`] releases.
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        if let Some(Value::Ref(id)) = self.func {
            on_child(id);
        }
        for entry in self.cache.live() {
            if let Value::Ref(id) = entry.key {
                on_child(id);
            }
            if let Value::Ref(id) = entry.value {
                on_child(id);
            }
        }
    }

    /// Records a hit without changing the table's keys or slot layout.
    fn touch(&mut self, slot: &Slot) {
        if self.maxsize.is_some() {
            let index = entry_index(slot.index());
            if index != self.newest {
                self.unlink(index);
                self.link_newest(index);
            }
        }
    }

    /// Whether storing another entry must evict one.
    fn is_full(&self) -> bool {
        self.maxsize.is_some_and(|maxsize| self.cache.len() as u64 >= maxsize)
    }

    /// Stores an entry for an absent key, returning the least recently used one if the cache was full.
    fn insert(&mut self, entry: CacheEntry) -> Option<CacheEntry> {
        if self.is_full() {
            let index = self.oldest;
            self.unlink(index);
            let evicted = self.cache.replace_key(index as usize, entry);
            self.link_newest(index);
            Some(evicted)
        } else {
            // There are no tombstones, so the entry goes right after the live ones.
            let index = self.cache.len();
            self.cache.push(entry);
            if self.maxsize.is_some() {
                self.link_newest(entry_index(index));
            }
            None
        }
    }

    /// Appends an unlinked entry to the recency list.
    fn link_newest(&mut self, index: u32) {
        let older = replace(&mut self.newest, index);
        let entry = self.cache.at_mut(index as usize);
        entry.older = older;
        entry.newer = NO_ENTRY;
        if older == NO_ENTRY {
            self.oldest = index;
        } else {
            self.cache.at_mut(older as usize).newer = index;
        }
    }

    /// Takes an entry out of the recency list, leaving its own links stale.
    fn unlink(&mut self, index: u32) {
        let &CacheEntry { older, newer, .. } = self.cache.at(index as usize);
        if older == NO_ENTRY {
            self.oldest = newer;
        } else {
            self.cache.at_mut(older as usize).newer = newer;
        }
        if newer == NO_ENTRY {
            self.newest = older;
        } else {
            self.cache.at_mut(newer as usize).older = older;
        }
    }

    /// A stamp for each entry, in slot order: larger for a more recent use.
    /// An unbounded cache keeps no order of use, so its stamps follow the slots.
    fn stamps(&self) -> Vec<u64> {
        // No entry is ever removed without its slot being refilled, so slots run from 0 to `len`.
        let mut stamps: Vec<u64> = (1..=self.cache.len() as u64).collect();
        if self.maxsize.is_some() {
            let linked = |index: u32| (index != NO_ENTRY).then_some(index as usize);
            let by_use = successors(linked(self.oldest), |&index| linked(self.cache.at(index).newer));
            for (stamp, index) in (1..).zip(by_use) {
                stamps[index] = stamp;
            }
        }
        stamps
    }
}

/// Converts a table index to a link. [`store_result`] refuses entries whose index would reach [`NO_ENTRY`].
fn entry_index(index: usize) -> u32 {
    u32::try_from(index).expect("a cache holds fewer than 2^32 entries")
}

/// The dumped form of [`LruCache`], shared with releases that ordered entries by a stamp of their last use.
/// `V` is `&Value` when writing and `Value` when reading.
#[derive(Serialize, Deserialize)]
struct DumpedLruCache<V> {
    func: Option<V>,
    maxsize: Option<u64>,
    typed: bool,
    hits: u64,
    misses: u64,
    cache: Vec<DumpedCacheEntry<V>>,
    /// The newest stamp.
    clock: u64,
}

/// The dumped form of [`CacheEntry`].
#[derive(Serialize, Deserialize)]
struct DumpedCacheEntry<V> {
    key: V,
    value: V,
    hash: u64,
    /// Larger for a more recent use.
    stamp: u64,
}

impl Serialize for LruCache {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Slot order, not order of use: loading rebuilds the buckets in this order, which is the order
        // colliding keys are compared in, and so which `__eq__` methods a lookup runs.
        let cache: Vec<_> = self
            .cache
            .live()
            .zip(self.stamps())
            .map(|(entry, stamp)| DumpedCacheEntry {
                key: &entry.key,
                value: &entry.value,
                hash: entry.hash,
                stamp,
            })
            .collect();
        DumpedLruCache {
            func: self.func.as_ref(),
            maxsize: self.maxsize,
            typed: self.typed,
            hits: self.hits,
            misses: self.misses,
            clock: cache.len() as u64,
            cache,
        }
        .serialize(serializer)
    }
}

impl From<DumpedLruCache<Value>> for LruCache {
    fn from(mut dumped: DumpedLruCache<Value>) -> Self {
        // Older releases left tombstones behind, which hold no references.
        dumped.cache.retain(|entry| !matches!(entry.key, Value::Undefined));
        let mut by_use: Vec<(u64, usize)> = dumped.cache.iter().map(|entry| entry.stamp).zip(0..).collect();
        by_use.sort_unstable();
        let mut this = Self {
            hits: dumped.hits,
            misses: dumped.misses,
            cache: PyHashTable::with_capacity(dumped.cache.len()),
            ..Self::new(dumped.func, dumped.maxsize, dumped.typed)
        };
        for DumpedCacheEntry { key, value, hash, .. } in dumped.cache {
            this.cache.push(CacheEntry::new(key, value, hash));
        }
        if this.maxsize.is_some() {
            for (_, index) in by_use {
                this.link_newest(entry_index(index));
            }
        }
        this
    }
}

/// Answers a hit natively, or transfers a miss to its frozen continuation.
pub(crate) fn call(cache_id: HeapId, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let HeapReadOutput::LruCache(cache) = vm.heap.read(cache_id) else {
        unreachable!("cache dispatch requires an LruCache")
    };
    let (func, maxsize, typed) = {
        let this = cache.get(vm.heap);
        (
            this.func.as_ref().map(|func| func.clone_with_heap(vm)),
            this.maxsize,
            this.typed,
        )
    };
    // Still a decorator: this call supplies the function to wrap.
    let Some(func) = func else {
        return decorate(maxsize, typed, args, vm).map(CallResult::Value);
    };
    defer_drop!(func, vm);

    let CallArgs { positional, keywords } = CallArgs::from_args(args, vm)?;
    defer_drop_mut!(positional, vm);
    let keywords = keywords.into_iter().collect::<Vec<_>>();
    defer_drop_mut!(keywords, vm);

    // Disabled caches must accept unhashable arguments and still use a frame,
    // rather than recursively dispatching nested wrappers on the Rust stack.
    let key = if maxsize == Some(0) {
        Value::None
    } else {
        make_key(positional, keywords, typed, vm)?
    };
    let mut key_guard = DropGuard::new(key, vm);
    let (key, vm) = key_guard.as_parts_mut();

    // The shared probe revalidates candidates after a user `__eq__` mutates the cache.
    let found = if maxsize == Some(0) {
        None
    } else {
        let hash = key_hash(key, vm)?;
        cache.find_index(key, hash, vm)?
    };
    if let Some(slot) = found {
        let value = cache.get(vm.heap).cache.entry(&slot).value.clone_with_heap(vm);
        let this = cache.get_mut(vm.heap);
        this.hits += 1;
        this.touch(&slot);
        Ok(CallResult::Value(value))
    } else {
        cache.get_mut(vm.heap).misses += 1;
        let kwargs = Dict::allocate_from_pairs(take(keywords), vm)?;
        let args = Tuple::allocate(TupleVec::from_vec(take(positional)), vm.heap);
        let store = Value::from(FrozenFunctions::Store);
        let function = func.clone_with_heap(vm);
        vm.heap.inc_ref(cache_id);
        let (key, vm) = key_guard.into_parts();
        vm.call_frozen_exact(
            FrozenFunction::LruCacheMiss,
            [store, Value::Ref(cache_id), key, function, args, kwargs],
        )
    }
}

/// Captures arbitrary call arguments without interpreting the wrapped signature.
#[derive(FromArgs)]
#[from_args(name = "_lru_cache_wrapper")]
struct CallArgs {
    #[from_args(varargs)]
    positional: Vec<Value>,
    #[from_args(varkwargs)]
    keywords: KwargsValues,
}

/// Argument shape for the decorator `lru_cache(maxsize=…, typed=…)` returns.
///
/// CPython's decorator is a closure over the two settings taking just the
/// function, so this shape is what its arity errors describe; Monty keeps the
/// settings on a function-less wrapper instead.
#[derive(FromArgs)]
#[from_args(name = "lru_cache.<locals>.decorating_function", style = def)]
struct DecoratingFunctionArgs {
    user_function: Value,
}

/// Applies the settings this decorator captured to the function it is given.
fn decorate(maxsize: Option<u64>, typed: bool, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let DecoratingFunctionArgs { user_function } = DecoratingFunctionArgs::from_args(args, vm)?;
    allocate(Some(user_function), maxsize, typed, vm)
}

/// Allocates a wrapper, taking ownership of `func` and rejecting one that
/// cannot be called. `None` allocates the decorator stage.
pub(crate) fn allocate(func: Option<Value>, maxsize: Option<u64>, typed: bool, vm: &mut VM<'_>) -> RunResult<Value> {
    if func.as_ref().is_none_or(|func| func.is_callable(vm)) {
        let cache = LruCache::new(func, maxsize, typed);
        Ok(Value::allocate(cache, vm.heap))
    } else {
        func.drop_with(vm);
        Err(ExcType::partial_not_callable())
    }
}

/// The TypeError `lru_cache()` raises for a first argument that is neither a
/// size, a callable, nor `None`.
#[cold]
pub(crate) fn bad_maxsize_error() -> RunError {
    ExcType::type_error("Expected first argument to be an integer, a callable, or None")
}

/// Private native entry for storing a successful frozen call's result.
pub(crate) fn call_store(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let StoreArgs { cache, key, value } = StoreArgs::from_args(args, vm)?;
    defer_drop!(cache, vm);
    defer_drop!(value, vm);
    store_result(cache, key, value, vm)?;
    Ok(Value::None)
}

/// Arguments to the private cache insertion primitive.
#[derive(FromArgs)]
#[from_args(name = "store")]
struct StoreArgs {
    #[from_args(pos_only)]
    cache: Value,
    #[from_args(pos_only)]
    key: Value,
    #[from_args(pos_only)]
    value: Value,
}

/// Hashes a cache key before entering the mutation-aware table probe.
///
/// CPython hashes cache keys with `PyObject_Hash`, so unlike a dict key's hash error, a cache key's is not wrapped.
fn key_hash(key: &Value, vm: &mut VM<'_>) -> RunResult<u64> {
    // drop-lint: ignore call std::result::Result<hash::HashValue, exception_private::RunError> -- TODO: triage
    plain_hash(key, vm).map(HashValue::raw)
}

/// Stores a successful frozen call's result. Consumes the key; borrows the wrapper and value.
/// Disabled caches deliberately skip hashing and insertion.
fn store_result(cache: &Value, key: Value, value: &Value, vm: &mut VM<'_>) -> RunResult<()> {
    let mut key_guard = DropGuard::new(key, vm);
    let (key, vm) = key_guard.as_parts_mut();
    let Some(cache) = cache.read_as::<LruCache>(vm.heap) else {
        return Err(ExcType::type_error("store() requires a cache wrapper"));
    };
    if cache.get(vm.heap).maxsize == Some(0) {
        return Ok(());
    }

    // A bounded cache preserves an entry inserted by a recursive call.
    // Unbounded caches instead overwrite it with the outer result.
    let hash = key_hash(key, vm)?;
    if let Some(slot) = cache.find_index(key, hash, vm)? {
        if cache.get(vm.heap).maxsize.is_none() {
            let old = cache.get(vm.heap).cache.entry(&slot);
            let entry = CacheEntry::new(old.key.clone_with_heap(vm), value.clone_with_heap(vm), old.hash);
            cache.get_mut(vm.heap).cache.replace(slot, entry).drop_with(vm);
        }
        Ok(())
    } else {
        let this = cache.get(vm.heap);
        if this.is_full() {
            this.cache.check_replace_key(vm.heap.tracker())?;
        } else if this.maxsize.is_some() && this.cache.len() >= NO_ENTRY as usize {
            // The new entry's index would not fit in a link.
            return Err(ExcType::allocation_too_large());
        } else {
            this.cache.check_growth(vm.heap.tracker())?;
        }
        let (key, vm) = key_guard.into_parts();
        let entry = CacheEntry::new(key, value.clone_with_heap(vm), hash);
        // Evicting by position runs no user code: finding the entry by key could call `__eq__`,
        // which could change the cache.
        cache.get_mut(vm.heap).insert(entry).drop_with(vm);
        Ok(())
    }
}

/// Builds and hashes a key, preserving keyword order and optional argument types.
/// A leading positional count separates positionals from keyword pairs without
/// CPython's private sentinel. Single untyped int/str arguments bypass the tuple.
fn make_key(positional: &[Value], keywords: &[(Value, Value)], typed: bool, vm: &mut VM<'_>) -> RunResult<Value> {
    // This shortcut distinguishes f(1) from f(1.0), despite their equal arguments.
    if !typed
        && keywords.is_empty()
        && let [only] = positional
        && matches!(only.py_type(vm).native(), Some(Type::Int | Type::Str))
    {
        return Ok(only.clone_with_heap(vm));
    }

    let mut items = TupleVec::new();
    items.push(Value::Int(i64::try_from(positional.len()).unwrap_or(i64::MAX)));
    for arg in positional {
        items.push(arg.clone_with_heap(vm));
    }
    for (name, value) in keywords {
        items.push(name.clone_with_heap(vm));
        items.push(value.clone_with_heap(vm));
    }
    if typed {
        for value in positional.iter().chain(keywords.iter().map(|(_, value)| value)) {
            items.push(type_of_ref(vm, value));
        }
    }

    // CPython hashes the key eagerly (that is what `_HashedSeq` is for), so an
    // unhashable argument is reported as `hash()` reports the key tuple: by the
    // innermost unhashable type, not as a dict key.
    let key = Tuple::allocate(items, vm.heap);
    let mut key_guard = DropGuard::new(key, vm);
    let (key, vm) = key_guard.as_parts_mut();
    plain_hash(key, vm)?;
    Ok(key_guard.into_inner())
}

impl HeapItem for LruCache {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Some(func) = &mut self.func {
            func.py_dec_ref_ids(stack);
        }
        for mut entry in self.cache.take_entries() {
            entry.key.py_dec_ref_ids(stack);
            entry.value.py_dec_ref_ids(stack);
            // drop-lint: ignore drop types::lru_cache::CacheEntry — Both fields hand off and mark their refs before entry drops.
        }
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, LruCache> {
    fn py_call(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        call(self.id(), args, vm)
    }

    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::LruCacheWrapper.into()
    }

    /// Cached functions hash by identity, as CPython's do — the wrapper defines
    /// neither `__eq__` nor `__hash__`.
    fn py_hash(&self, _: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(identity_hash(self.id())))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, _: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        Ok(write!(
            f,
            "<functools._lru_cache_wrapper object at 0x{:x}>",
            self.id().index()
        )?)
    }

    /// `__wrapped__` — the callable being cached.
    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        if attr.static_string(vm) == Some(StaticStrings::DunderWrapped)
            && let Some(func) = self.get(vm.heap).func.as_ref()
        {
            let func = func.clone_with_heap(vm);
            Ok(Some(CallResult::Value(func)))
        } else {
            Ok(None)
        }
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        // __wrapped__ is a stored callable, so it bypasses the native method table.
        if attr.static_string(vm) == Some(StaticStrings::DunderWrapped)
            && let Some(func) = self.get(vm.heap).func.as_ref()
        {
            let func = func.clone_with_heap(vm);
            defer_drop!(func, vm);
            return vm.call_function(func, args);
        }
        Err(ExcType::attribute_error_method(Type::LruCacheWrapper, attr, args, vm))
    }
}

impl<'h> HeapObjectRead<'h, LruCache> {
    /// `CacheInfo(hits=..., misses=..., maxsize=..., currsize=...)`.
    fn cache_info(&self, vm: &mut VM<'h>) -> Value {
        let this = self.get(vm.heap);
        let items = vec![
            count_value(this.hits),
            count_value(this.misses),
            maxsize_value(this.maxsize),
            count_value(this.cache.len() as u64),
        ];
        let info = NamedTuple::new(
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::CacheInfoName)),
            vec![
                EitherStr::Interned(vm.interns.intern_static(StaticStrings::Hits)),
                EitherStr::Interned(vm.interns.intern_static(StaticStrings::Misses)),
                EitherStr::Interned(vm.interns.intern_static(StaticStrings::Maxsize)),
                EitherStr::Interned(vm.interns.intern_static(StaticStrings::Currsize)),
            ],
            items,
        );
        Value::allocate(info, vm.heap)
    }

    /// Empties the cache and resets the hit/miss counters, as CPython does.
    fn cache_clear(&mut self, vm: &mut VM<'h>) {
        let this = self.get_mut(vm.heap);
        this.oldest = NO_ENTRY;
        this.newest = NO_ENTRY;
        let mut entries = take(&mut this.cache);
        entries.take_entries().drop_with(vm);
        let this = self.get_mut(vm.heap);
        this.hits = 0;
        this.misses = 0;
    }

    /// `{'maxsize': ..., 'typed': ...}`.
    fn cache_parameters(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        let this = self.get(vm.heap);
        let pairs = vec![
            (
                Value::InternString(vm.interns.intern_static(StaticStrings::Maxsize)),
                maxsize_value(this.maxsize),
            ),
            (
                Value::InternString(vm.interns.intern_static(StaticStrings::Typed)),
                Value::Bool(this.typed),
            ),
        ];
        Dict::allocate_from_pairs(pairs, vm)
    }
}

/// A cached result and its place in the recency list.
#[derive(Debug)]
pub(crate) struct CacheEntry {
    /// Owned call key and result.
    key: Value,
    value: Value,
    /// Cached key hash; eviction never calls user code.
    hash: u64,
    /// The entry used just before this one, or [`NO_ENTRY`]. Unused in an unbounded cache.
    older: u32,
    /// The entry used just after this one, or [`NO_ENTRY`]. Unused in an unbounded cache.
    newer: u32,
}

impl CacheEntry {
    /// An entry that is not in the recency list yet.
    fn new(key: Value, value: Value, hash: u64) -> Self {
        Self {
            key,
            value,
            hash,
            older: NO_ENTRY,
            newer: NO_ENTRY,
        }
    }
}

impl TableEntry for CacheEntry {
    fn probe_key(&self) -> &Value {
        &self.key
    }

    fn hash(&self) -> u64 {
        self.hash
    }

    fn tombstone() -> Self {
        Self::new(Value::Undefined, Value::Undefined, 0)
    }

    fn is_live(&self) -> bool {
        !matches!(self.key, Value::Undefined)
    }

    fn changed_size_error() -> RunError {
        ExcType::runtime_error_dict_changed_size()
    }
}

impl<C: ContainsHeap> DropWithContext<C> for CacheEntry {
    fn drop_with(self, context: &mut C) {
        self.key.drop_with(context);
        self.value.drop_with(context);
    }
}

impl<'h> TableSource<'h> for HeapObjectRead<'h, LruCache> {
    type Entry = CacheEntry;

    fn table<'r>(&'r self, vm: &'r VM<'h>) -> &'r PyHashTable<CacheEntry> {
        &self.get(vm.heap).cache
    }
}

/// A counter as a Python `int`, saturating rather than wrapping negative.
fn count_value(count: u64) -> Value {
    Value::Int(i64::try_from(count).unwrap_or(i64::MAX))
}

/// `maxsize` as Python sees it: an `int`, or `None` when unbounded.
fn maxsize_value(maxsize: Option<u64>) -> Value {
    maxsize.map_or(Value::None, count_value)
}

pub(crate) struct PyLruCacheImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyLruCacheImpl {
    type Receiver = HeapObjectRead<'heap, LruCache>;

    #[pymethod(CacheInfo)]
    fn cache_info<'h>(this: &mut HeapObjectRead<'h, LruCache>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        Ok({
            args.check_zero_args("_lru_cache_wrapper.cache_info", vm.heap)?;
            this.cache_info(vm)
        })
    }

    #[pymethod(CacheClear)]
    fn cache_clear<'h>(this: &mut HeapObjectRead<'h, LruCache>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        Ok({
            args.check_zero_args("_lru_cache_wrapper.cache_clear", vm.heap)?;
            this.cache_clear(vm);
            Value::None
        })
    }

    #[pymethod(CacheParameters)]
    fn cache_parameters<'h>(
        this: &mut HeapObjectRead<'h, LruCache>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        Ok({
            args.check_zero_args("_lru_cache_wrapper.cache_parameters", vm.heap)?;
            this.cache_parameters(vm)?
        })
    }
}
