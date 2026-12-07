use std::{
    cell::Cell,
    cmp::Ordering,
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
    mem,
};

use monty_macros::pyattrs;

use super::{CmpOrder, PyTrait, iter::collect_owned_iterable};
use crate::{
    args::ArgValues,
    bytecode::{CallResult, ContainsVM, RecursionToken, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    hash::HashValue,
    heap::{ContainsHeap, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead},
    modules::copy::{Memo, PyDeepCopy, deep_copy_slots},
    py_attrs::PyAttrs,
    resource_checks::{check_repeat_size, repeated_len, try_vec_with_capacity},
    types::{
        LazyHeapSet, Slice, Type, TypeRef,
        key_hash::hash_or_culprit,
        list::repr_sequence_fmt,
        sequence::SequenceItems,
        slice::{normalize_sequence_index, value_to_i64_bound},
    },
    value::{VALUE_SIZE, Value},
};

/// Tuple items stay inline up to the capacity allowed by the target's heap slot.
const TUPLE_INLINE_CAPACITY: usize = if cfg!(target_pointer_width = "64") { 3 } else { 2 };

/// Backing storage for a tuple with the given length.
pub(crate) fn tuple_items_allocation_size(len: usize) -> usize {
    if len <= TUPLE_INLINE_CAPACITY {
        0
    } else {
        len.saturating_mul(VALUE_SIZE)
    }
}

/// Inline values for short tuples and a separate buffer for longer ones.
#[derive(Debug, Default)]
enum TupleItems {
    #[default]
    Empty,
    One([Value; 1]),
    Two([Value; 2]),
    #[cfg(target_pointer_width = "64")]
    Three([Value; 3]),
    Many(Vec<Value>),
}

impl TupleItems {
    fn from_exact_iter(mut items: impl ExactSizeIterator<Item = Value>) -> Self {
        match items.len() {
            0 => Self::Empty,
            1 => Self::One([items.next().expect("one item")]),
            2 => Self::Two([items.next().expect("first item"), items.next().expect("second item")]),
            #[cfg(target_pointer_width = "64")]
            3 => Self::Three([
                items.next().expect("first item"),
                items.next().expect("second item"),
                items.next().expect("third item"),
            ]),
            _ => Self::Many(items.collect()),
        }
    }

    fn spill<const N: usize>(prefix: [Value; N], remaining: usize) -> Self {
        let mut values = Vec::with_capacity(N.saturating_add(remaining).max(4));
        values.extend(prefix);
        Self::Many(values)
    }

    fn as_slice(&self) -> &[Value] {
        match self {
            Self::Empty => &[],
            Self::One(items) => items,
            Self::Two(items) => items,
            #[cfg(target_pointer_width = "64")]
            Self::Three(items) => items,
            Self::Many(items) => items,
        }
    }

    fn as_mut_slice(&mut self) -> &mut [Value] {
        match self {
            Self::Empty => &mut [],
            Self::One(items) => items,
            Self::Two(items) => items,
            #[cfg(target_pointer_width = "64")]
            Self::Three(items) => items,
            Self::Many(items) => items,
        }
    }

    fn into_vec(self) -> Vec<Value> {
        match self {
            Self::Empty => Vec::new(),
            Self::One([item]) => vec![item],
            Self::Two([first, second]) => vec![first, second],
            #[cfg(target_pointer_width = "64")]
            Self::Three([first, second, third]) => vec![first, second, third],
            Self::Many(items) => items,
        }
    }
}

impl Extend<Value> for TupleItems {
    fn extend<I: IntoIterator<Item = Value>>(&mut self, values: I) {
        let mut values = values.into_iter();
        loop {
            if let Self::Many(items) = self {
                items.extend(values);
                return;
            }
            let Some(value) = values.next() else { return };
            *self = match mem::take(self) {
                Self::Empty => Self::One([value]),
                Self::One([first]) => Self::Two([first, value]),
                #[cfg(target_pointer_width = "64")]
                Self::Two([first, second]) => Self::Three([first, second, value]),
                #[cfg(not(target_pointer_width = "64"))]
                Self::Two([first, second]) => Self::spill([first, second, value], values.size_hint().0),
                #[cfg(target_pointer_width = "64")]
                Self::Three([first, second, third]) => Self::spill([first, second, third, value], values.size_hint().0),
                Self::Many(_) => unreachable!(),
            };
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for TupleItems {
    fn drop_with(self, ctx: &mut C) {
        match self {
            Self::Empty => (),
            Self::One(items) => items.drop_with(ctx),
            Self::Two(items) => items.drop_with(ctx),
            #[cfg(target_pointer_width = "64")]
            Self::Three(items) => items.drop_with(ctx),
            Self::Many(items) => items.drop_with(ctx),
        }
    }
}

/// Builds a tuple incrementally, storing short results inline.
/// Use a `DropGuard` when adding items can fail after taking heap references.
#[derive(Default)]
pub(crate) struct TupleBuilder(TupleItems);

impl TupleBuilder {
    /// Reserves a buffer only when the expected length exceeds inline capacity.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        if capacity <= TUPLE_INLINE_CAPACITY {
            Self::default()
        } else {
            Self(TupleItems::Many(Vec::with_capacity(capacity)))
        }
    }

    /// Reserves a wide result's buffer and reports an oversized reservation as `MemoryError`.
    pub(crate) fn try_with_capacity(capacity: usize) -> RunResult<Self> {
        if capacity <= TUPLE_INLINE_CAPACITY {
            return Ok(Self::default());
        }
        Ok(Self(TupleItems::Many(try_vec_with_capacity(capacity)?)))
    }

    pub(crate) fn as_slice(&self) -> &[Value] {
        self.0.as_slice()
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [Value] {
        self.0.as_mut_slice()
    }

    pub(crate) fn push(&mut self, value: Value) {
        self.0.extend([value]);
    }

    /// Transfers the collected items to a heap tuple.
    pub(crate) fn finish(self, heap: &Heap) -> Value {
        match self.0 {
            TupleItems::Many(items) if items.len() <= TUPLE_INLINE_CAPACITY => Tuple::allocate(items, heap),
            items => Tuple::allocate_items(items, heap),
        }
    }
}

impl Extend<Value> for TupleBuilder {
    fn extend<I: IntoIterator<Item = Value>>(&mut self, values: I) {
        self.0.extend(values);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for TupleBuilder {
    fn drop_with(self, ctx: &mut C) {
        self.0.drop_with(ctx);
    }
}

// Snapshots store the same item sequence on every target.
impl serde::Serialize for TupleItems {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(self.as_slice(), serializer)
    }
}

impl<'de> serde::Deserialize<'de> for TupleItems {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        <Vec<Value> as serde::Deserialize>::deserialize(deserializer)
            .map(|items| Self::from_exact_iter(items.into_iter()))
    }
}

/// Immutable Python tuple stored on the heap.
///
/// Up to three items on 64-bit targets and two on 32-bit targets stay inline.
/// Pairs from `enumerate()`, `dict.items()`, and function returns need no separate item buffer.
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
    items: TupleItems,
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

impl Tuple {
    /// Returns the heap's shared empty tuple.
    pub(crate) fn empty(heap: &Heap) -> Value {
        heap.get_empty_tuple()
    }

    /// Takes ownership of one item and allocates its tuple.
    pub(crate) fn one(item: Value, heap: &Heap) -> Value {
        Value::allocate(Self::new(TupleItems::One([item])), heap)
    }

    /// Takes ownership of two items and allocates their tuple.
    pub(crate) fn two(items: [Value; 2], heap: &Heap) -> Value {
        Value::allocate(Self::new(TupleItems::Two(items)), heap)
    }

    /// Takes ownership of three items and allocates their tuple.
    /// Stores the items inline on 64-bit targets.
    pub(crate) fn three(items: [Value; 3], heap: &Heap) -> Value {
        Self::allocate(items, heap)
    }

    /// Takes ownership of the items and returns the empty tuple singleton when there are none.
    pub(crate) fn allocate(items: impl IntoIterator<Item = Value, IntoIter: ExactSizeIterator>, heap: &Heap) -> Value {
        Self::allocate_items(TupleItems::from_exact_iter(items.into_iter()), heap)
    }

    /// Builds a tuple in one pass when the iterator length may be unknown.
    pub(crate) fn allocate_from_iter(items: impl IntoIterator<Item = Value>, heap: &Heap) -> Value {
        let mut builder = TupleBuilder::default();
        builder.extend(items);
        builder.finish(heap)
    }

    /// Builds a plain tuple from normalized slice indices.
    pub(crate) fn allocate_slice<'h>(
        (start, stop, step): (i64, i64, i64),
        vm: &mut VM<'h>,
        mut clone_item: impl FnMut(usize, &mut VM<'h>) -> Value,
    ) -> RunResult<Value> {
        let distance = if step > 0 { stop - start } else { start - stop };
        let len = usize::try_from(distance.max(0).unsigned_abs().div_ceil(step.unsigned_abs()))
            .expect("slice length fits in usize");
        vm.heap
            .tracker()
            .check_pending_allocation(tuple_items_allocation_size(len))?;
        let mut guard = DropGuard::new(TupleBuilder::try_with_capacity(len)?, vm);
        let (items, vm) = guard.as_parts_mut();
        let mut index = start;
        for offset in 0..len {
            vm.heap.tracker().check_time_every(offset)?;
            items.push(clone_item(usize::try_from(index).expect("normalized slice index"), vm));
            index = index.saturating_add(step);
        }
        let (items, vm) = guard.into_parts();
        Ok(items.finish(vm.heap))
    }

    fn allocate_items(items: TupleItems, heap: &Heap) -> Value {
        if matches!(&items, TupleItems::Empty) {
            Self::empty(heap)
        } else {
            Value::allocate(Self::new(items), heap)
        }
    }

    /// Takes ownership of the heap references held by the items.
    #[must_use]
    fn new(items: TupleItems) -> Self {
        let contains_refs = items.as_slice().iter().any(|v| matches!(v, Value::Ref(_)));
        Self {
            items,
            contains_refs,
            cached_hash: Cell::new(None),
        }
    }

    /// Borrows the tuple elements.
    #[must_use]
    pub fn as_slice(&self) -> &[Value] {
        self.items.as_slice()
    }

    /// Returns whether the tuple contains any heap references.
    ///
    /// When false, `collect_child_ids` and `py_dec_ref_ids` can skip iteration.
    #[inline]
    #[must_use]
    pub fn contains_refs(&self) -> bool {
        self.contains_refs
    }

    /// Creates a tuple from the `tuple()` constructor call.
    ///
    /// - `tuple()` with no args returns an empty tuple (singleton)
    /// - `tuple(iterable)` creates a tuple from any iterable (list, tuple, range, str, bytes, dict)
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let value = args.get_zero_one_arg("tuple", vm.heap)?;
        match value {
            None => Ok(Self::empty(vm.heap)),
            // Named tuples still need conversion to a plain tuple.
            Some(v @ Value::Ref(id)) if matches!(vm.heap.get(id), HeapData::Tuple(_)) => Ok(v),
            Some(v) => {
                let items = collect_owned_iterable(v, vm)?;
                Ok(Self::allocate_items(items, vm.heap))
            }
        }
    }
}

impl From<Tuple> for Vec<Value> {
    fn from(tuple: Tuple) -> Self {
        tuple.items.into_vec()
    }
}

impl<'h> HeapRead<'h, Tuple> {
    /// Clones the item at the given index with proper refcount management.
    pub(crate) fn clone_item(&self, index: usize, vm: &mut VM<'h>) -> Value {
        self.get(vm.heap).as_slice()[index].clone_with_heap(vm)
    }

    /// Clones every item into a plain `Vec` for the namedtuple orderings in
    /// [`cmp_item_seqs`](crate::types::namedtuple::cmp_item_seqs).
    /// Preflights the slot bytes so an over-budget clone raises `MemoryError`.
    pub(crate) fn cloned_items(&self, vm: &mut VM<'h>) -> RunResult<Vec<Value>> {
        SequenceItems::from_slice(self.get(vm.heap).as_slice()).to_vec(vm.heap)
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
        let items = self.tuple.get(vm.heap).as_slice();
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
        Ok(Some(self.get(vm.heap).as_slice().len()))
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        // Check for slice first (Value::Ref pointing to HeapData::Slice)
        if let Some(slice_obj) = key.get_as::<Slice>(vm.heap) {
            let indices = slice_obj.indices(self.get(vm.heap).as_slice().len())?;
            return Tuple::allocate_slice(indices, vm, |index, vm| self.clone_item(index, vm));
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
        // A tuple equals another tuple; `tuple == namedtuple` is handled by the
        // reflected pass via `NamedTuple::py_eq_impl`.
        let Some(other) = other.read_as::<Tuple>(vm.heap) else {
            return Ok(None);
        };
        if self.get(vm.heap).as_slice().len() != other.get(vm.heap).as_slice().len() {
            return Ok(Some(false));
        }
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((i, a)) = iter.next_with_index(vm)? {
            let b = other.clone_item(i, vm);
            defer_drop!(b, vm);
            if !a.py_eq(b, vm)? {
                return Ok(Some(false));
            }
        }
        Ok(Some(true))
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
        let a_len = self.get(vm.heap).as_slice().len();
        let b_len = other.get(vm.heap).as_slice().len();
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
        let left = self.get(vm.heap).as_slice();
        let right = other.get(vm.heap).as_slice();
        let len = left.len().saturating_add(right.len());
        // Preflight the combined size before cloning either operand.
        vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
        let mut items = TupleBuilder::with_capacity(len);
        items.extend(left.iter().chain(right).map(|item| item.clone_with_heap(vm.heap)));
        Ok(Some(items.finish(vm.heap)))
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
        // The guard releases the clones built so far if the time poll trips.
        let mut result = DropGuard::new(TupleBuilder::try_with_capacity(total)?, vm);
        for rep in 0..count {
            let (items, vm) = result.as_parts_mut();
            // Pushes, not `extend`: its per-call reserve dominates when each pass adds one item.
            for value in self.get(vm.heap).as_slice() {
                items.push(value.clone_with_heap(vm.heap));
            }
            vm.heap.tracker().check_time_every(rep)?;
        }
        let (items, vm) = result.into_parts();
        Ok(Some(items.finish(vm.heap)))
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(!self.get(vm.heap).as_slice().is_empty())
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let len = self.get(vm.heap).as_slice().len();

        if len == 1 {
            // Special case for single-element tuples: include the trailing comma
            //
            // Match `repr_sequence_fmt`'s depth handling so nested one-element
            // tuples can't bypass `max_recursion_depth` and overflow the stack.
            let Ok(mut guard) = vm.recursion_guard() else {
                return Ok(f.write_str("...")?);
            };
            let vm = &mut *guard;
            write!(f, "(")?;
            let item = self.clone_item(0, vm);
            defer_drop!(item, vm);
            item.py_repr_fmt(f, vm, heap_ids)?;
            write!(f, ",)")?;
            return Ok(());
        }

        repr_sequence_fmt(
            '(',
            ')',
            |heap, i| self.get(heap).as_slice().get(i).map(|item| item.clone_with_heap(heap)),
            f,
            vm,
            heap_ids,
        )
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
        for obj in self.items.as_mut_slice() {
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
            TupleBuilder::with_capacity,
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
            .as_slice()
            .iter()
            .enumerate()
            .all(|(index, item)| self.get(vm.heap).as_slice()[index].id() == item.id());
        match existing {
            Some(existing) => Ok(existing),
            None if unchanged => Ok(source.clone_with_heap(vm.heap)),
            None => {
                let (items, vm) = guard.into_parts();
                Ok(items.finish(vm.heap))
            }
        }
    }
}

pub(crate) struct PyTupleImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyTupleImpl {
    type Receiver = HeapRead<'heap, Tuple>;

    /// Implements Python's `tuple.index(value[, start[, end]])` method.
    ///
    /// Returns the index of the first occurrence of value.
    /// Raises ValueError if the value is not found.
    #[pymethod(Index)]
    fn index<'h>(tuple: &HeapRead<'h, Tuple>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let pos_args = args.into_pos_only("tuple.index", vm.heap)?;
        defer_drop!(pos_args, vm);

        let len = tuple.get(vm.heap).as_slice().len();
        let (value, start, end) = match pos_args.as_slice() {
            [] => return Err(ExcType::type_error_at_least("tuple.index", 1, 0)),
            [value] => (value, 0, len),
            [value, start_arg] => {
                let start = normalize_sequence_index(value_to_i64_bound(start_arg, vm)?, len);
                (value, start, len)
            }
            [value, start_arg, end_arg] => {
                let start = normalize_sequence_index(value_to_i64_bound(start_arg, vm)?, len);
                let end = normalize_sequence_index(value_to_i64_bound(end_arg, vm)?, len).max(start);
                (value, start, end)
            }
            other => return Err(ExcType::type_error_at_most("tuple.index", 3, other.len())),
        };

        // Nested short offset searches may never reach an iterator checkpoint.
        vm.heap.tracker().check_time()?;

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
