use std::{
    cell::Cell,
    cmp::Ordering,
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
    mem,
};

use monty_macros::pyattrs;
/// Python tuple type using `SmallVec` for inline storage of small tuples.
///
/// This type provides Python tuple semantics. Tuples are immutable sequences
/// that can contain any Python object. Like lists, tuples properly handle
/// reference counting for heap-allocated values.
///
/// # Optimization
/// Uses `SmallVec<[Value; 2]>` to store up to 2 elements inline without heap
/// allocation. This benefits common cases like 2-tuples from `enumerate()`,
/// `dict.items()`, and function return values.
///
/// # Implemented Methods
/// - `index(value[, start[, end]])` - Find first index of value
/// - `count(value)` - Count occurrences
///
/// All tuple methods from Python's builtins are implemented.
use smallvec::{SmallVec, smallvec};

use super::{CmpOrder, PyTrait, iter::collect_owned_iterable};
use crate::{
    args::ArgValues,
    builtins::Builtins,
    bytecode::{CallResult, ContainsVM, RecursionToken, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::FrozenFunction,
    hash::HashValue,
    heap::{
        DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead, HeapReadOutput,
        HeapReader,
    },
    modules::copy::{Memo, PyDeepCopy, deep_copy_slots},
    py_attrs::PyAttrs,
    resource_checks::{check_repeat_size, repeated_len},
    types::{
        LazyHeapSet, Slice, Type, TypeRef,
        key_hash::hash_or_culprit,
        list::repr_sequence_fmt,
        slice::{normalize_sequence_index, sequence_index_args, slice_collect_iterator},
    },
    value::{VALUE_SIZE, Value},
};

/// Inline capacity for small tuples. Tuples with 2 or fewer elements avoid
/// heap allocation for the items storage.
const TUPLE_INLINE_CAPACITY: usize = 2;

/// Storage type for tuple items. Uses SmallVec to inline small tuples.
pub(crate) type TupleVec = SmallVec<[Value; TUPLE_INLINE_CAPACITY]>;

/// Backing storage for a `TupleVec` reserved with `with_capacity(len)`.
pub(crate) fn tuple_items_allocation_size(len: usize) -> usize {
    if len <= TUPLE_INLINE_CAPACITY {
        0
    } else {
        len.saturating_mul(VALUE_SIZE)
    }
}

/// Python tuple value stored on the heap.
///
/// Uses `SmallVec<[Value; 2]>` internally to avoid separate heap allocation
/// for tuples with 2 or fewer elements. This is a significant optimization
/// since small tuples are very common (enumerate, dict items, returns, etc.).
///
/// # Reference Counting
/// When a tuple is freed, all contained heap references have their refcounts
/// decremented via `push_stack_ids`.
///
/// # GC Optimization
/// The `contains_refs` flag tracks whether the tuple contains any `Value::Ref` items.
/// This allows `collect_child_ids` and `py_dec_ref_ids` to skip iteration when the
/// tuple contains only primitive values (ints, bools, None, etc.).
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Tuple {
    #[serde(rename = "I")]
    items: TupleVec,
    /// True if any item in the tuple is a `Value::Ref`. Set at creation time
    /// since tuples are immutable.
    #[serde(rename = "C")]
    contains_refs: bool,
    /// Lazily-computed Python hash. Tuples are immutable so this is
    /// computed on first `py_hash` and reused thereafter. Skipped on
    /// serde — recomputable from `items` and we don't want to lock the
    /// snapshot format to the current hash function.
    #[serde(skip)]
    cached_hash: Cell<Option<HashValue>>,
}

/// Collects before converting to a tuple, so iteration can suspend.
pub(crate) const TUPLE_SOURCE: &str = r"
def __monty_tuple(object, tuple_type):
    return tuple_type([item for item in object])
";

impl Tuple {
    /// Returns the heap's shared empty tuple.
    pub(crate) fn empty(heap: &Heap) -> Value {
        heap.get_empty_tuple()
    }

    /// Takes ownership of one item and allocates its tuple.
    pub(crate) fn one(item: Value, heap: &Heap) -> Value {
        Self::allocate(smallvec![item], heap)
    }

    /// Takes ownership of two items and allocates their tuple.
    pub(crate) fn two([first, second]: [Value; 2], heap: &Heap) -> Value {
        Self::allocate(smallvec![first, second], heap)
    }

    /// Takes ownership of three items and allocates their tuple.
    pub(crate) fn three([first, second, third]: [Value; 3], heap: &Heap) -> Value {
        Self::allocate(smallvec![first, second, third], heap)
    }

    /// Takes ownership of the items and returns the empty tuple singleton when there are none.
    pub(crate) fn allocate(items: TupleVec, heap: &Heap) -> Value {
        if items.is_empty() {
            Self::empty(heap)
        } else {
            let contains_refs = items.iter().any(|v| matches!(v, Value::Ref(_)));
            Value::allocate(
                Self {
                    items,
                    contains_refs,
                    cached_hash: Cell::new(None),
                },
                heap,
            )
        }
    }

    /// Returns a reference to the underlying SmallVec.
    #[must_use]
    pub fn as_slice(&self) -> &[Value] {
        &self.items
    }

    /// Returns whether the tuple contains any heap references.
    ///
    /// When false, `collect_child_ids` and `py_dec_ref_ids` can skip iteration.
    #[inline]
    #[must_use]
    pub fn contains_refs(&self) -> bool {
        self.contains_refs
    }

    /// Returns the empty tuple singleton when called without an argument.
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
        // Just tuple()
        let Some(source) = args.get_zero_one_arg("tuple", vm.heap)? else {
            return Ok(CallResult::Value(Self::empty(vm.heap)));
        };

        let mut input = DropGuard::new(source, vm);
        let (source, vm) = input.as_parts_mut();

        // Synchronous path
        if let Some(value) = Self::try_init_sync(vm, source)? {
            return Ok(CallResult::Value(value));
        }

        // Suspendable path
        let (source, vm) = input.into_parts();
        vm.call_frozen_exact(
            FrozenFunction::Tuple,
            [source, Value::Builtin(Builtins::Type(Type::Tuple))],
        )
    }

    /// Runs synchronously in these cases. `Ok(None)` leaves the source for the fallback.
    ///
    /// - A plain tuple, returned as-is.
    /// - An iterable that needs no Python execution or suspension.
    fn try_init_sync(vm: &mut VM<'_>, source: &mut Value) -> RunResult<Option<Value>> {
        if source.get_as::<Self>(vm.heap).is_some() {
            return Ok(Some(mem::replace(source, Value::Undefined)));
        }
        if source.py_type(vm).is_sync_iterable() {
            let source = mem::replace(source, Value::Undefined);
            let items = collect_owned_iterable(source, vm)?;
            return Ok(Some(Self::allocate(items, vm.heap)));
        }
        Ok(None)
    }
}

impl From<Tuple> for Vec<Value> {
    fn from(tuple: Tuple) -> Self {
        tuple.items.into_vec()
    }
}

impl From<Tuple> for TupleVec {
    fn from(tuple: Tuple) -> Self {
        tuple.items
    }
}

impl<'h> HeapRead<'h, Tuple> {
    /// Clones the item at the given index with proper refcount management.
    pub(crate) fn clone_item(&self, index: usize, vm: &mut VM<'h>) -> Value {
        self.get(vm.heap).items[index].clone_with_heap(vm)
    }

    /// Compares this tuple's items with those of another tuple or named tuple.
    fn eq_items(
        &self,
        other_len: usize,
        other_item: impl Fn(usize, &mut VM<'h>) -> Value,
        vm: &mut VM<'h>,
    ) -> RunResult<bool> {
        if self.get(vm.heap).items.len() != other_len {
            return Ok(false);
        }
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((i, a)) = iter.next_with_index(vm)? {
            let b = other_item(i, vm);
            defer_drop!(b, vm);
            if !a.py_eq(b, vm)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Clones every item into a plain `Vec`, for the namedtuple orderings in
    /// [`cmp_item_seqs`](crate::types::namedtuple::cmp_item_seqs).
    pub(crate) fn cloned_items(&self, vm: &mut VM<'h>) -> RunResult<Vec<Value>> {
        Ok(self.clone_all_items(vm)?.into_vec())
    }

    /// Clones all items from this tuple with proper refcount management.
    ///
    /// Preflights the slot bytes so an over-budget clone raises a graceful
    /// `MemoryError` instead of bursting past the allocator's hard limit.
    fn clone_all_items(&self, vm: &mut VM<'h>) -> RunResult<TupleVec> {
        let len = self.get(vm.heap).items.len();
        vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
        let mut result = TupleVec::with_capacity(len);
        for i in 0..len {
            result.push(self.clone_item(i, vm));
        }
        Ok(result)
    }

    /// Returns a stack-borrowed lending iterator over the tuple's items,
    /// holding a recursion-depth token for its entire lifetime.
    ///
    /// Named `iter` despite returning a non-stdlib lending iterator (see
    /// [`TupleIter`]) because that's the obvious entry point for "iterate
    /// this container".
    #[expect(clippy::iter_not_returning_iterator)]
    pub(crate) fn iter(&self, vm: &mut VM<'h>) -> RunResult<TupleIter<'_, 'h>> {
        TupleIter::new(self, vm)
    }

    /// Hashes the tuple, or returns the type name of the innermost item that
    /// will not hash, as CPython's `TypeError` names it.
    ///
    /// Finding the culprit in the same pass keeps a user `__hash__` on an
    /// earlier item from running twice. Only a successful hash is cached.
    pub(crate) fn hash_or_culprit(&self, vm: &mut VM<'h>) -> RunResult<Result<HashValue, String>> {
        if let Some(cached) = self.get(vm.heap).cached_hash.get() {
            return Ok(Ok(cached));
        }
        let mut hasher = DefaultHasher::new();
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some(item) = iter.next(vm)? {
            match hash_or_culprit(item, vm)? {
                Ok(hash) => hash.hash(&mut hasher),
                Err(culprit) => return Ok(Err(culprit)),
            }
        }
        let hash = HashValue::new(hasher.finish());
        self.get(vm.heap).cached_hash.set(Some(hash));
        Ok(Ok(hash))
    }
}

/// Stack-borrowed lending iterator over a [`Tuple`]'s items.
///
/// Borrows a [`HeapRead`] for its lifetime, so the heap entry is pinned by
/// the reader count for the duration of iteration — no extra refcount on
/// the container is needed.
///
/// **Lending shape.** [`next`](Self::next) returns `Option<&Value>`. The
/// iterator itself owns the most-recently-yielded item in its `current`
/// slot (using [`Value::Undefined`] as the empty sentinel) and drops the
/// previous item at the start of each `next` call, so call sites do **not**
/// need a per-item `defer_drop!`. The held item is also dropped when the
/// iterator is released via [`DropWithContext`].
///
/// **Recursion guard.** Acquires a [`RecursionToken`] at construction and
/// releases it via [`DropWithContext`]. The iterator MUST be wrapped in
/// [`defer_drop_mut!`] so the token (and any in-flight item) is released
/// on every exit path. Unlike list / dict / set iteration, tuples are
/// immutable so size never changes during iteration, but the token still
/// belongs here — tuple iteration almost always feeds into operations that
/// recurse (`py_eq`, `py_hash`, `py_repr`, JSON serialization), and the
/// token bounds the otherwise-unprotected native stack depth.
pub(crate) struct TupleIter<'a, 'h> {
    tuple: &'a HeapRead<'h, Tuple>,
    index: usize,
    token: RecursionToken,
    /// Most-recently-yielded item. `Value::Undefined` when nothing is held —
    /// drops on that variant are no-ops, so `next` can unconditionally drop
    /// the previous slot before fetching the new one.
    current: Value,
}

impl<'a, 'h> TupleIter<'a, 'h> {
    fn new(tuple: &'a HeapRead<'h, Tuple>, vm: &mut VM<'h>) -> RunResult<Self> {
        let token = vm.recursion_token()?;
        Ok(Self {
            tuple,
            index: 0,
            token,
            current: Value::Undefined,
        })
    }

    /// Advances the iterator and returns a borrow of the next item, or
    /// `Ok(None)` when the tuple is exhausted.
    ///
    /// The returned reference is valid until the next call to `next` (or
    /// until the iterator itself is dropped), at which point the held item
    /// is released.
    ///
    /// Performs an amortized time-limit check (a clock read every 64th
    /// call) so long Rust-side loops cannot bypass the configured timeout.
    pub(crate) fn next<'i>(&'i mut self, vm: &mut VM<'h>) -> RunResult<Option<&'i Value>> {
        // Drop the previously-yielded item (no-op when `current` is `Undefined`).
        mem::replace(&mut self.current, Value::Undefined).drop_with(vm.heap);
        vm.heap.tracker().check_time_every(self.index)?;
        let items = &self.tuple.get(vm.heap).items;
        if self.index >= items.len() {
            return Ok(None);
        }
        self.current = items[self.index].clone_with_heap(vm.heap);
        self.index += 1;
        Ok(Some(&self.current))
    }

    /// Like [`next`](Self::next), but also returns the 0-based position of the
    /// yielded item — useful for `zip`-style sibling-container access (e.g.
    /// element-wise comparison against another tuple) and for search methods
    /// that return the match position.
    pub(crate) fn next_with_index<'i>(&'i mut self, vm: &mut VM<'h>) -> RunResult<Option<(usize, &'i Value)>> {
        // Capture before `next` increments `self.index`.
        let position = self.index;
        Ok(self.next(vm)?.map(|item| (position, item)))
    }
}

impl<'h, C: ContainsVM<'h>> DropWithContext<C> for TupleIter<'_, 'h> {
    fn drop_with(self, container: &mut C) {
        self.current.drop_with(container);
        self.token.drop_with(container);
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Tuple> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    /// Linear search by equality, stored element on the left of `==` as CPython's
    /// `tuplecontains` does. `TupleIter` owns each yielded item, so a user
    /// `__eq__` re-entering the VM cannot invalidate the walk.
    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some(el) = iter.next(vm)? {
            if el.py_eq(item, vm)? {
                return Ok(Some(true));
            }
        }
        Ok(Some(false))
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Tuple.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(TupleIterator::from_tuple(self.id(), vm)))
    }

    fn py_len(&self, vm: &VM<'h>) -> RunResult<Option<usize>> {
        Ok(Some(self.get(vm.heap).items.len()))
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        // Check for slice first (Value::Ref pointing to HeapData::Slice)
        if let Some(slice_obj) = key.get_as::<Slice>(vm.heap) {
            let items =
                slice_collect_iterator(vm, slice_obj, self.get(vm.heap).items.iter(), |v| v.clone_with_heap(vm))?;
            return Ok(Tuple::allocate(items, vm.heap));
        }

        // Extract integer index, accepting Int, Bool (True=1, False=0), and LongInt
        let index = key.as_index(vm, Type::Tuple)?;
        let len = self.get(vm.heap).as_slice().len();
        let len_i64 = i64::try_from(len).expect("tuple length exceeds i64::MAX");
        let normalized = if index < 0 { index + len_i64 } else { index };

        if normalized < 0 || normalized >= len_i64 {
            return Err(ExcType::tuple_index_error());
        }

        let idx = usize::try_from(normalized).expect("tuple index validated non-negative");
        Ok(self.clone_item(idx, vm))
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        // A tuple equals any tuple with the same items, a named tuple included.
        match other.read_heap(vm) {
            Some(HeapReadOutput::Tuple(other)) => {
                let len = other.get(vm.heap).items.len();
                self.eq_items(len, |i, vm| other.clone_item(i, vm), vm).map(Some)
            }
            Some(HeapReadOutput::NamedTuple(other)) => {
                let len = other.get(vm.heap).len();
                self.eq_items(len, |i, vm| other.clone_item(i, vm), vm).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Hashes the tuple as the combined hash of its elements.
    ///
    /// Identical to `NamedTuple::py_hash`, so a `Tuple` and a `NamedTuple` with
    /// the same elements hash equally — required because they compare equal
    /// (matching CPython, where `NamedTuple` is a `tuple` subclass).
    ///
    /// See [`HeapRead::hash_or_culprit`], which also names an unhashable item.
    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(self.hash_or_culprit(vm)?.ok())
    }

    /// Lexicographic comparison for tuples.
    ///
    /// Compares element-by-element left-to-right. The first non-equal pair
    /// determines the result. If all compared elements are equal, the shorter
    /// tuple is considered less than the longer one — matching Python semantics:
    /// `(1, 2) < (1, 2, 3)` is `True`.
    ///
    /// The result of the first differing pair propagates directly: a `NaN`
    /// element yields [`CmpOrder::Unordered`] (`(nan,) < (1,)` is `False`, not a
    /// `TypeError`), while a type-mismatched element yields
    /// [`CmpOrder::Incomparable`] (`(1,) < ('a',)` raises) — this element-level
    /// distinction is exactly why [`CmpOrder`] exists.
    fn py_cmp(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<CmpOrder> {
        let a_len = self.get(vm.heap).items.len();
        let b_len = other.get(vm.heap).items.len();
        let min_len = a_len.min(b_len);
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((i, av)) = iter.next_with_index(vm)? {
            if i >= min_len {
                // `self` was longer than `other`; remaining items don't
                // participate in element-wise comparison.
                break;
            }
            let bv = other.clone_item(i, vm);
            defer_drop!(bv, vm);
            match av.py_cmp(bv, vm)? {
                CmpOrder::Ordered(Ordering::Equal) => {}
                CmpOrder::Ordered(ord) => return Ok(CmpOrder::Ordered(ord)),
                // A `NaN` element: elements are never `==`-equal to a `NaN`, so
                // this is the first differing pair and the tuple is unordered.
                CmpOrder::Unordered => return Ok(CmpOrder::Unordered),
                CmpOrder::Incomparable => {
                    // The elements don't support ordering. CPython checks
                    // `__eq__` first and only calls `__lt__` for non-equal
                    // pairs, so equal-but-unorderable elements (e.g.
                    // `None == None`) are treated as equal and don't block the
                    // comparison; a genuinely differing pair makes the tuple
                    // incomparable.
                    if !av.py_eq(bv, vm)? {
                        return Ok(CmpOrder::Incomparable);
                    }
                }
            }
        }
        Ok(CmpOrder::Ordered(a_len.cmp(&b_len)))
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(other) = other.read_as::<Tuple>(vm.heap) else {
            return Ok(None);
        };
        // The guard releases our clones if cloning `other` hits the memory limit.
        let mut items = DropGuard::new(self.clone_all_items(vm)?, vm);
        let (left, vm) = items.as_parts_mut();
        left.extend(other.clone_all_items(vm)?);
        let (items, vm) = items.into_parts();
        Ok(Some(Tuple::allocate(items, vm.heap)))
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(None);
        };
        let len = self.get(vm.heap).as_slice().len();
        if count == 0 || len == 0 {
            return Ok(Some(Tuple::empty(vm.heap)));
        }
        let total = repeated_len(len, count, VALUE_SIZE)?;
        check_repeat_size(len.saturating_mul(VALUE_SIZE), count, vm.heap.tracker())?;
        let mut items = TupleVec::new();
        items
            .try_reserve_exact(total)
            .map_err(|_| ExcType::allocation_too_large())?;
        // The guard releases the clones built so far if the time poll trips.
        let mut result = DropGuard::new(items, vm);
        for rep in 0..count {
            let (items, vm) = result.as_parts_mut();
            // Pushes, not `extend`: its per-call reserve dominates when each pass adds one item.
            for value in self.get(vm.heap).as_slice() {
                items.push(value.clone_with_heap(vm.heap));
            }
            vm.heap.tracker().check_time_every(rep)?;
        }
        let (items, vm) = result.into_parts();
        Ok(Some(Tuple::allocate(items, vm.heap)))
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(!self.get(vm.heap).items.is_empty())
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        repr_tuple_fmt(
            self.get(vm.heap).as_slice().len(),
            |heap, i| self.get(heap).as_slice().get(i).map(|item| item.clone_with_heap(heap)),
            f,
            vm,
            heap_ids,
        )
    }
}

/// Writes the repr of a tuple's items, shared by `tuple` and `tuple.__repr__` on a named tuple.
pub(crate) fn repr_tuple_fmt<'h>(
    len: usize,
    get_item: impl Fn(&HeapReader<'h>, usize) -> Option<Value>,
    f: &mut impl Write,
    vm: &mut VM<'h>,
    heap_ids: &mut LazyHeapSet,
) -> RunResult<()> {
    if len == 1 {
        // A one-item tuple takes a trailing comma. Match `repr_sequence_fmt`'s depth handling so
        // nested one-item tuples can't bypass `max_recursion_depth` and overflow the stack.
        let Ok(mut guard) = vm.recursion_guard() else {
            return Ok(f.write_str("...")?);
        };
        let vm = &mut *guard;
        f.write_char('(')?;
        if let Some(item) = get_item(vm.heap, 0) {
            defer_drop!(item, vm);
            item.py_repr_fmt(f, vm, heap_ids)?;
        }
        Ok(f.write_str(",)")?)
    } else {
        repr_sequence_fmt('(', ')', get_item, f, vm, heap_ids)
    }
}

impl HeapItem for Tuple {
    /// Pushes all heap IDs contained in this tuple onto the stack.
    ///
    /// Called during garbage collection to decrement refcounts of nested values.
    /// When `memory-model-checks` is enabled, also marks all Values as Dereferenced.
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        // Skip iteration if no refs - GC optimization for tuples of primitives
        if !self.contains_refs {
            return;
        }
        for obj in &mut self.items {
            if let Value::Ref(id) = obj {
                stack.push(*id);
                #[cfg(feature = "memory-model-checks")]
                obj.dec_ref_forget();
            }
        }
    }
}

/// Iterator over tuple and named-tuple storage.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct TupleIterator {
    source: TupleIteratorSource,
    index: usize,
}

/// Identifies tuple-like storage retained by a tuple iterator.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum TupleIteratorSource {
    Tuple(HeapId),
    NamedTuple(HeapId),
}

impl TupleIterator {
    /// Allocates an iterator retaining a tuple.
    pub(crate) fn from_tuple(id: HeapId, vm: &mut VM<'_>) -> Value {
        Self::allocate(TupleIteratorSource::Tuple(id), vm)
    }

    /// Allocates an iterator retaining a named tuple.
    pub(crate) fn from_named_tuple(id: HeapId, vm: &mut VM<'_>) -> Value {
        Self::allocate(TupleIteratorSource::NamedTuple(id), vm)
    }

    /// Returns the number of tuple items not yet yielded.
    pub(crate) fn size_hint(&self, heap: &Heap) -> usize {
        let len = match self.source {
            TupleIteratorSource::Tuple(id) => match heap.get(id) {
                HeapData::Tuple(tuple) => tuple.as_slice().len(),
                _ => unreachable!("tuple iterator must retain a tuple"),
            },
            TupleIteratorSource::NamedTuple(id) => match heap.get(id) {
                HeapData::NamedTuple(tuple) => tuple.len(),
                _ => unreachable!("tuple iterator must retain a named tuple"),
            },
        };
        len.saturating_sub(self.index)
    }

    /// Returns the retained source id for GC tracing.
    pub(crate) fn source_id(&self) -> HeapId {
        match self.source {
            TupleIteratorSource::Tuple(id) | TupleIteratorSource::NamedTuple(id) => id,
        }
    }

    /// Allocates an iterator and retains its source.
    fn allocate(source: TupleIteratorSource, vm: &mut VM<'_>) -> Value {
        let source_id = match source {
            TupleIteratorSource::Tuple(id) | TupleIteratorSource::NamedTuple(id) => id,
        };
        let iterator = Value::allocate(Self { source, index: 0 }, vm.heap);
        vm.heap.inc_ref(source_id);
        iterator
    }
}

impl HeapItem for TupleIterator {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        stack.push(self.source_id());
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, TupleIterator> {
    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::TupleIterator.into()
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let (source_id, index) = {
            let iter = self.get(vm.heap);
            (iter.source_id(), iter.index)
        };
        let item = match vm.heap.get(source_id) {
            HeapData::Tuple(tuple) => tuple.as_slice().get(index),
            HeapData::NamedTuple(tuple) => tuple.as_vec().get(index),
            _ => unreachable!("tuple iterator must retain tuple-like storage"),
        }
        .map(|value| value.clone_with_heap(vm.heap));
        if item.is_some() {
            self.get_mut(vm.heap).index += 1;
        }
        Ok(item.map(CallResult::Value))
    }
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, Tuple> {
    /// Copies a tuple, rebuilding it only when deep-copying changed an item — so
    /// a tuple of immutables copies to itself, as in CPython.
    #[inline(never)]
    fn py_deep_copy(&self, source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let items = deep_copy_slots(
            self.get(vm.heap).as_slice().len(),
            memo,
            vm,
            TupleVec::with_capacity,
            |index, vm| self.clone_item(index, vm),
        )?;
        // The items are guarded from here on: the memo read below can fail, and
        // two of the three outcomes discard them.
        let mut guard = DropGuard::new(items, vm);
        let (items, vm) = guard.as_parts_mut();
        // A tuple is memoized only after its items are done, so a cycle running
        // back through a mutable item copies this tuple in full before the
        // outer call returns. CPython's `_deepcopy_tuple` re-reads the memo
        // here and hands back that copy, leaving the cycle closed on one tuple
        // rather than on a second one built from these items.
        let existing = memo.get(source, vm)?;
        let unchanged = items
            .iter()
            .enumerate()
            .all(|(index, item)| self.get(vm.heap).as_slice()[index].id() == item.id());
        match existing {
            Some(existing) => Ok(existing),
            None if unchanged => Ok(source.clone_with_heap(vm.heap)),
            None => {
                let (items, vm) = guard.into_parts();
                Ok(Tuple::allocate(items, vm.heap))
            }
        }
    }
}

pub(crate) struct PyTupleImpl;

#[pyattrs(pytrait_adapters(
    __len__,
    __getitem__,
    __contains__,
    __hash__,
    __eq__,
    __ne__,
    __lt__,
    __le__,
    __gt__,
    __ge__,
    __add__,
    __mul__,
    __rmul__,
    __repr__
))]
impl<'heap> PyAttrs<'heap> for PyTupleImpl {
    type Receiver = HeapObjectRead<'heap, Tuple>;

    /// Implements Python's `tuple.index(value[, start[, end]])` method.
    ///
    /// Returns the index of the first occurrence of value.
    /// Raises ValueError if the value is not found.
    #[pymethod(Index)]
    fn index<'h>(tuple: &HeapRead<'h, Tuple>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (value, start, stop) = sequence_index_args(args, "tuple.index", vm)?;
        defer_drop!(value, vm);
        let len = tuple.get(vm.heap).as_slice().len();
        let start = normalize_sequence_index(start, len);
        let end = normalize_sequence_index(stop, len).max(start);

        let mut iter = tuple.iter(vm)?;
        // Excluded prefix entries need neither equality calls nor reference-count traffic.
        iter.index = start;
        defer_drop_mut!(iter, vm);
        while let Some((idx, item)) = iter.next_with_index(vm)? {
            if idx >= end {
                // No further matches possible inside [start, end).
                break;
            }
            if value.py_eq(item, vm)? {
                let idx_i64 = i64::try_from(idx).expect("index exceeds i64::MAX");
                return Ok(Value::Int(idx_i64));
            }
        }

        Err(ExcType::value_error_not_in_tuple())
    }

    /// Implements Python's `tuple.count(value)` method.
    ///
    /// Returns the number of occurrences of value in the tuple.
    #[pymethod(Count)]
    fn count<'h>(tuple: &HeapRead<'h, Tuple>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("tuple.count", vm.heap)?;
        defer_drop!(value, vm);

        let mut count = 0usize;
        let iter = tuple.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some(item) = iter.next(vm)? {
            if value.py_eq(item, vm)? {
                count += 1;
            }
        }

        let count_i64 = i64::try_from(count).expect("count exceeds i64::MAX");
        Ok(Value::Int(count_i64))
    }
}
