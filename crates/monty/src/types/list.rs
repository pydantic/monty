use std::{cmp::Ordering, fmt::Write, mem};

use monty_macros::pyattrs;
use monty_types::ResourceError;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use super::{
    CmpOrder, PyTrait,
    iter::{collect_owned_iterable, collect_python_iterator},
};
use crate::{
    args::ArgValues,
    bytecode::{CallResult, ContainsVM, RecursionToken, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    expressions::CmpOperator,
    heap::{
        DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead, HeapReadMut,
        HeapReadOutput, HeapReader,
    },
    modules::copy::{Memo, PyDeepCopy, deep_copy},
    py_attrs::{self, PyAttrs},
    py_value::PyValue,
    resource_checks::{check_repeat_size, check_value_buffer_growth, repeated_len, try_vec_with_capacity},
    sorting::parse_and_sort,
    types::{
        Instance, LazyHeapSet, Slice, Type, TypeRef,
        sequence::SequenceItems,
        slice::{normalize_sequence_index, slice_collect_iterator, value_to_i64_bound},
    },
    value::{VALUE_SIZE, Value},
};

/// Python list type, wrapping a Vec of Values.
///
/// This type provides Python list semantics including dynamic growth,
/// reference counting for heap values, and standard list methods.
///
/// # Implemented Methods
/// - `append(item)` - Add item to end
/// - `insert(index, item)` - Insert item at index
/// - `pop([index])` - Remove and return item (default: last)
/// - `remove(value)` - Remove first occurrence of value
/// - `clear()` - Remove all items
/// - `copy()` - Shallow copy
/// - `extend(iterable)` - Append items from iterable
/// - `index(value[, start[, end]])` - Find first index of value
/// - `count(value)` - Count occurrences
/// - `reverse()` - Reverse in place
/// - `sort([key][, reverse])` - Sort in place
///
/// Note: `sort(key=...)` supports builtin key functions (len, abs, etc.)
/// but not user-defined functions. This is handled at VM level for access
/// to function calling machinery.
///
/// All list methods from Python's builtins are implemented.
///
/// # Reference Counting
/// When values are added to the list (via append, insert, etc.), their
/// reference counts are incremented if they are heap-allocated (Ref variants).
/// This ensures values remain valid while referenced by the list.
///
/// # GC Optimization
/// The `contains_refs` flag tracks whether the list contains any `Value::Ref` items.
/// This allows `collect_child_ids` and `py_dec_ref_ids` to skip iteration when the
/// list contains only primitive values (ints, bools, None, etc.), significantly
/// improving GC performance for lists of primitives.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct List {
    #[serde(rename = "I")]
    items: Vec<Value>,
    /// True if any item in the list is a `Value::Ref`. Used to skip iteration
    /// in `collect_child_ids` and `py_dec_ref_ids` when no refs are present.
    #[serde(rename = "C")]
    contains_refs: bool,
}

impl List {
    /// Creates a new list from a vector of values.
    ///
    /// Automatically computes the `contains_refs` flag by checking if any value
    /// is a `Value::Ref`.
    ///
    /// Note: This does NOT increment reference counts - the caller must
    /// ensure refcounts are properly managed.
    #[must_use]
    pub fn new(vec: Vec<Value>) -> Self {
        let contains_refs = vec.iter().any(|v| matches!(v, Value::Ref(_)));
        Self {
            items: vec,
            contains_refs,
        }
    }

    #[must_use]
    pub(crate) fn items(&self) -> SequenceItems<'_> {
        SequenceItems::from_slice(&self.items)
    }

    pub(crate) fn swap(&mut self, i: usize, j: usize) {
        self.items.swap(i, j);
    }

    /// Transfers owned items and records any new child references.
    pub(crate) fn extend_owned(&mut self, items: impl IntoIterator<Item = Value>) {
        let start = self.items.len();
        self.items.extend(items);
        self.contains_refs = self.contains_refs || self.items[start..].iter().any(|item| matches!(item, Value::Ref(_)));
    }

    /// Returns the number of elements in the list.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Visits each owned heap reference once per occurrence, as in `py_dec_ref_ids`.
    pub(crate) fn for_each_child_id(&self, on_child: impl FnMut(HeapId)) {
        if self.contains_refs {
            self.items.iter().filter_map(Value::ref_id).for_each(on_child);
        }
    }
}

impl<'h> HeapReadMut<'h, List> {
    /// Collects replacements before assignment to support self-assignment and avoid
    /// partial writes on iterator failure. Bounds are normalized after collection
    /// because the iterator may have resized the target.
    fn setitem_slice(&self, slice: &super::Slice, value: &Value, vm: &mut VM<'h>) -> RunResult<()> {
        // Reject a zero step before executing the replacement iterator.
        slice.indices(self.get(vm.heap).len())?;

        // Collect replacements before mutation to support self-assignment.
        let items = match value.read_heap(vm) {
            Some(HeapReadOutput::List(list)) => list.clone_all_items(vm)?,
            Some(HeapReadOutput::Tuple(tuple)) => tuple.cloned_items(vm)?,
            _ => {
                let iterator = value
                    .py_iter(vm)
                    .and_then(|call| call.require_synchronous(vm))
                    .map_err(|error| {
                        if matches!(&error, RunError::Exc(raise) if raise.exc.exc_type() == ExcType::TypeError) {
                            ExcType::type_error("must assign iterable to extended slice")
                        } else {
                            error
                        }
                    })?;
                collect_python_iterator(iterator, vm)?
            }
        };
        defer_drop_mut!(items, vm);

        // Iteration may have changed the target list's length.
        let (start, stop, step) = slice.indices(self.get(vm.heap).len())?;
        let count = if step > 0 && start < stop {
            usize::try_from((stop - start - 1) / step + 1).expect("slice length fits usize")
        } else if step < 0 && start > stop {
            usize::try_from((start - stop - 1).unsigned_abs() / step.unsigned_abs() + 1)
                .expect("slice length fits usize")
        } else {
            0
        };

        // Only step 1 permits resizing; other steps require one value per selected position.
        if step != 1 && items.len() != count {
            return Err(ExcType::value_error(format!(
                "attempt to assign sequence of size {} to extended slice of size {count}",
                items.len()
            )));
        }

        if items.len() == count {
            let list = self.get_mut(vm.heap);
            list.contains_refs |= items.iter().any(|item| matches!(item, Value::Ref(_)));
            if step == 1 {
                let start = usize::try_from(start).expect("positive slice start is non-negative");
                list.items[start..start + count].swap_with_slice(items);
            } else {
                let mut index = i128::from(start);
                for item in items.iter_mut() {
                    mem::swap(
                        &mut list.items[usize::try_from(index).expect("slice index is within the list")],
                        item,
                    );
                    index += i128::from(step);
                }
            }
        } else {
            let growth = items.len().saturating_sub(count);
            vm.heap
                .tracker()
                .check_allocation(growth.saturating_add(count).saturating_mul(VALUE_SIZE))?;

            let list = self.get_mut(vm.heap);
            list.contains_refs |= items.iter().any(|item| matches!(item, Value::Ref(_)));
            let start = usize::try_from(start).expect("positive slice start is non-negative");
            let removed: Vec<Value> = list.items.splice(start..start + count, items.drain(..)).collect();
            removed.drop_with(vm);
        }

        Ok(())
    }

    /// Releases the selected items before compacting the list in one pass.
    /// Dropping references does not run Python, so the temporary holes are not visible.
    fn delitem_slice(&self, slice: &Slice, vm: &mut VM<'h>) -> RunResult<()> {
        let (start, stop, step) = slice.indices(self.get(vm.heap).len())?;
        let mut index = start;
        let mut first_removed: Option<usize> = None;
        while if step > 0 { index < stop } else { index > stop } {
            let slot = usize::try_from(index).expect("slice index is non-negative");
            let item = mem::replace(&mut self.get_mut(vm.heap).items[slot], Value::Undefined);
            item.drop_with(vm);
            first_removed = Some(first_removed.map_or(slot, |first| first.min(slot)));
            index = index.saturating_add(step);
        }
        if let Some(first) = first_removed {
            let items = &mut self.get_mut(vm.heap).items;
            if step.unsigned_abs() == 1 {
                let end = if step > 0 { stop } else { start + 1 };
                let end = usize::try_from(end).expect("slice end is non-negative");
                drop(items.drain(first..end));
            } else {
                let mut write = first;
                for read in first + 1..items.len() {
                    if !matches!(items[read], Value::Undefined) {
                        items.swap(write, read);
                        write += 1;
                    }
                }
                items.truncate(write);
            }
        }
        Ok(())
    }

    /// Appends an element to the end of the list.
    ///
    /// The caller transfers ownership of `item` to the list. The item's refcount
    /// is NOT incremented here - the caller is responsible for ensuring the refcount
    /// was already incremented (e.g., via `clone_with_heap` or `evaluate_use`).
    ///
    /// A push that would grow the buffer past the memory limit fails with
    /// `MemoryError` and drops `item`, so the ownership transfer holds either way.
    pub fn append(&self, vm: &mut VM<'h>, item: Value) -> RunResult<()> {
        // Track whether the list now contains heap refs so child-walk fast paths
        // can short-circuit; cycle-collector seeding is handled by `dec_ref`,
        // not at mutation time.
        let is_ref = matches!(item, Value::Ref(_));
        let this = self.get_mut(vm.heap);
        if is_ref {
            this.contains_refs = true;
        }
        // Ownership transfer - refcount was already handled by caller
        let (len, capacity) = (this.items.len(), this.items.capacity());
        if len < capacity {
            this.items.push(item);
            Ok(())
        } else {
            let item = check_value_buffer_growth(vm, len, capacity, item)?;
            self.get_mut(vm.heap).items.push(item);
            Ok(())
        }
    }

    /// Inserts an element at the specified index.
    ///
    /// The caller transfers ownership of `item` to the list. The item's refcount
    /// is NOT incremented here - the caller is responsible for ensuring the refcount
    /// was already incremented.
    ///
    /// Like [`append`](Self::append), an insert that would grow the buffer past the
    /// memory limit fails with `MemoryError` and drops `item`.
    ///
    /// # Arguments
    /// * `index` - The position to insert at (0-based). If index >= len(),
    ///   the item is appended to the end (matching Python semantics).
    pub fn insert(&self, vm: &mut VM<'h>, index: usize, item: Value) -> RunResult<()> {
        let items = &self.get(vm.heap).items;
        let (len, capacity) = (items.len(), items.capacity());
        let item = if len < capacity {
            item
        } else {
            check_value_buffer_growth(vm, len, capacity, item)?
        };
        // Track whether the list now contains heap refs so child-walk fast paths
        // can short-circuit; cycle-collector seeding is handled by `dec_ref`.
        if matches!(item, Value::Ref(_)) {
            self.get_mut(vm.heap).contains_refs = true;
        }
        // Ownership transfer - refcount was already handled by caller
        // Python's insert() appends if index is out of bounds
        let this = self.get_mut(vm.heap);
        if index >= this.items.len() {
            this.items.push(item);
        } else {
            this.items.insert(index, item);
        }
        Ok(())
    }
}

impl List {
    /// Creates a list from the `list()` constructor call.
    ///
    /// - `list()` with no args returns an empty list
    /// - `list(iterable)` creates a list from any iterable (list, tuple, range, str, bytes, dict)
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let value = args.get_zero_one_arg("list", vm.heap)?;
        match value {
            None => Ok(Value::allocate(Self::new(Vec::new()), vm.heap)),
            Some(v) => {
                let items = collect_owned_iterable(v, vm)?;
                Ok(Value::allocate(Self::new(items), vm.heap))
            }
        }
    }
}

fn list_new(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (class, rest) = match py_attrs::take_receiver(args) {
        Ok(parts) => parts,
        Err(args) => {
            args.drop_with(vm);
            return Err(ExcType::type_error("list.__new__(): not enough arguments"));
        }
    };
    rest.drop_with(vm);
    defer_drop!(class, vm);
    match TypeRef::from_value(class, vm.heap) {
        Some(TypeRef::Native(Type::List)) => Ok(Value::allocate(List::default(), vm.heap)),
        Some(ty @ TypeRef::Class(id)) if ty.native_base(vm.heap) == Type::List => {
            vm.heap.inc_ref(id);
            let storage = Value::allocate(List::default(), vm.heap);
            Ok(Value::allocate(Instance::with_native_value(id, storage), vm.heap))
        }
        Some(ty) => Err(ExcType::type_error(format!(
            "list.__new__({}): {} is not a subtype of list",
            ty.dunder_name(vm.heap, vm.interns),
            ty.dunder_name(vm.heap, vm.interns)
        ))),
        None => Err(ExcType::type_error(format!(
            "list.__new__(X): X is not a type object ({})",
            class.py_type_name(vm)
        ))),
    }
}

pub(crate) fn read_list_storage<'h>(value: &Value, heap: &HeapReader<'h>) -> Option<HeapObjectRead<'h, List>> {
    value.read_as::<List>(heap).or_else(|| {
        let id = value.get_as::<Instance>(heap)?.native_list(heap)?;
        heap.read_as(id)
    })
}

pub(crate) fn list_storage_id(id: HeapId, heap: &Heap) -> Option<HeapId> {
    match heap.get(id) {
        HeapData::List(_) => Some(id),
        HeapData::Instance(instance) => instance.native_list(heap),
        _ => None,
    }
}

impl<'h> HeapRead<'h, List> {
    /// Handles slice-based indexing for lists.
    ///
    /// Returns a new list containing the selected elements.
    fn getitem_slice(&self, slice: &super::Slice, vm: &VM<'h>) -> RunResult<Value> {
        let items = slice_collect_iterator(vm, slice, self.get(vm.heap).items.iter(), |item| {
            item.clone_with_heap(vm.heap)
        })?;
        Ok(Value::allocate(List::new(items), vm.heap))
    }

    /// Clones the item at the given index with proper refcount management.
    ///
    /// Panics if `index` is out of bounds, so only use it where the length was
    /// read without a user callback running since — the comparison walks below
    /// use [`Self::try_clone_item`] instead.
    pub(crate) fn clone_item(&self, index: usize, vm: &mut VM<'h>) -> Value {
        self.get(vm.heap).items[index].clone_with_heap(vm.heap)
    }

    /// Clones the item at `index`, or `None` once the list has shrunk past it.
    ///
    /// For walks that run Python between steps and so cannot trust a length
    /// read earlier: the comparison walks index the *other* list directly
    /// while a user `__eq__` may be shrinking it, and `copy.deepcopy` runs a
    /// `__deepcopy__` hook between items.
    pub(crate) fn try_clone_item(&self, index: usize, vm: &mut VM<'h>) -> Option<Value> {
        self.get(vm.heap)
            .items
            .get(index)
            .map(|item| item.clone_with_heap(vm.heap))
    }

    /// Lexicographic comparison for lists — the ordering behind `<`/`<=`/`>`/`>=`.
    ///
    /// Element-by-element left-to-right; the first non-equal pair decides. If all
    /// compared elements are equal, the shorter list is less (`[1] < [1, 2]`).
    /// The first differing pair's [`CmpOrder`] propagates: a `NaN` element makes
    /// the list [`CmpOrder::Unordered`] (`[nan] < [1]` is `False`), a
    /// type-mismatched element makes it [`CmpOrder::Incomparable`] (`[1] < ['a']`
    /// raises `TypeError`). Mirrors [`Tuple::py_cmp`](super::Tuple) — the
    /// `ListIter` holds the recursion token that bounds nested-container depth.
    pub(crate) fn py_cmp(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<CmpOrder> {
        let a_len = self.get(vm.heap).items.len();
        let b_len = other.get(vm.heap).items.len();
        let min_len = a_len.min(b_len);
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((i, av)) = iter.next_with_index(vm)? {
            if i >= min_len {
                break;
            }
            // `other` may have been shrunk past `i` by a user comparison on a
            // previous iteration; CPython stops at whichever list ran out.
            let Some(bv) = other.try_clone_item(i, vm) else {
                break;
            };
            defer_drop!(bv, vm);
            match av.py_cmp(bv, vm)? {
                CmpOrder::Ordered(Ordering::Equal) => {}
                CmpOrder::Ordered(ord) => return Ok(CmpOrder::Ordered(ord)),
                // A `NaN` element is never `==`-equal, so it is the first
                // differing pair and the list is unordered (yields `False`).
                CmpOrder::Unordered => return Ok(CmpOrder::Unordered),
                // CPython checks `__eq__` first and only orders non-equal pairs, so
                // equal-but-unorderable elements (e.g. `None == None`) don't block.
                CmpOrder::Incomparable => {
                    if !av.py_eq(bv, vm)? {
                        return Ok(CmpOrder::Incomparable);
                    }
                }
            }
        }
        // Re-read: a user comparison may have resized either list, and CPython
        // settles an all-equal prefix on the lengths as they are now.
        let a_len = self.get(vm.heap).items.len();
        let b_len = other.get(vm.heap).items.len();
        Ok(CmpOrder::Ordered(a_len.cmp(&b_len)))
    }

    /// Clones all items from this list with proper refcount management.
    ///
    /// Preflights the slot bytes so an over-budget clone raises a graceful
    /// `MemoryError` instead of bursting past the allocator's hard limit.
    pub(crate) fn clone_all_items(&self, vm: &mut VM<'h>) -> RunResult<Vec<Value>> {
        self.get(vm.heap).items().to_vec(vm.heap)
    }

    /// Returns a stack-borrowed lending iterator over the list's items,
    /// holding a recursion-depth token for its entire lifetime.
    ///
    /// Named `iter` despite returning a non-stdlib lending iterator (see
    /// [`ListIter`]) because that's the obvious entry point for "iterate
    /// this container" — the lending shape is documented on the returned
    /// type, and exposing `next(vm)` makes it self-evident the result is
    /// not a [`Iterator`](core::iter::Iterator).
    #[expect(clippy::iter_not_returning_iterator)]
    pub(crate) fn iter(&self, vm: &mut VM<'h>) -> RunResult<ListIter<'_, 'h>> {
        ListIter::new(self, vm)
    }
}

/// Stack-borrowed lending iterator over a [`List`]'s items.
///
/// Borrows a [`HeapRead`] for its lifetime, retaining its object guard or
/// protected source — no extra refcount on the container is needed.
///
/// **Lending shape.** [`next`](Self::next) returns `Option<&Value>` rather
/// than `Option<Value>`. The iterator itself owns the most-recently-yielded
/// item in its `current` slot (using [`Value::Undefined`] as the empty
/// sentinel) and drops the previous item at the start of each `next` call.
/// The held item is also dropped when the iterator itself is released via
/// [`DropWithContext`]. This means call sites do **not** need a per-item
/// `defer_drop!`; the iter manages every item it hands out.
///
/// **Recursion guard.** Acquires a [`RecursionToken`] at construction and
/// releases it via [`DropWithContext`]. The iterator MUST be wrapped in
/// [`defer_drop_mut!`] so the token (and any in-flight item) is released on
/// every exit path (success, early `return`, error via `?`). The token is
/// intentionally non-optional — every iteration of a Python container can
/// transitively trigger `py_eq` / `py_hash` / `py_repr` / `py_cmp` /
/// dict-or-set membership, all of which recurse on cyclic structures.
///
/// **Mutation safety.** The list length is re-read on every call to `next`,
/// so items appended during iteration may be visited and shrinking past the
/// current index halts iteration cleanly rather than panicking on an
/// out-of-bounds index.
pub(crate) struct ListIter<'a, 'h> {
    list: &'a HeapRead<'h, List>,
    index: usize,
    token: RecursionToken,
    /// Most-recently-yielded item. `Value::Undefined` when nothing is held —
    /// drops on that variant are no-ops, so `next` can unconditionally drop
    /// the previous slot before fetching the new one.
    current: Value,
}

impl<'a, 'h> ListIter<'a, 'h> {
    fn new(list: &'a HeapRead<'h, List>, vm: &mut VM<'h>) -> RunResult<Self> {
        let token = vm.recursion_token()?;
        Ok(Self {
            list,
            index: 0,
            token,
            current: Value::Undefined,
        })
    }

    /// Advances the iterator and returns a borrow of the next item, or
    /// `Ok(None)` when the list is exhausted (or has shrunk below the
    /// current index).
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
        if self.index >= self.list.get(vm.heap).len() {
            return Ok(None);
        }
        self.current = self.list.get(vm.heap).items[self.index].clone_with_heap(vm.heap);
        self.index += 1;
        Ok(Some(&self.current))
    }

    /// Like [`next`](Self::next), but also returns the 0-based position of
    /// the yielded item — useful for `zip`-style sibling-container access,
    /// returning the matching position from search methods, or applying
    /// per-position range checks.
    ///
    /// The position is the index of the item being returned (not the next
    /// one to read), so the first yielded item has position 0.
    pub(crate) fn next_with_index<'i>(&'i mut self, vm: &mut VM<'h>) -> RunResult<Option<(usize, &'i Value)>> {
        // Capture before `next` increments `self.index`.
        let position = self.index;
        Ok(self.next(vm)?.map(|item| (position, item)))
    }
}

impl<'h, C: ContainsVM<'h>> DropWithContext<C> for ListIter<'_, 'h> {
    fn drop_with(self, container: &mut C) {
        self.current.drop_with(container);
        self.token.drop_with(container);
    }
}

impl<'h> HeapObjectRead<'h, List> {
    fn compare_order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = read_list_storage(other, vm.heap) else {
            return Ok(None);
        };
        Ok(match self.py_cmp(&other, vm)? {
            CmpOrder::Ordered(order) => Some(match op {
                CmpOperator::Lt => order.is_lt(),
                CmpOperator::LtE => order.is_le(),
                CmpOperator::Gt => order.is_gt(),
                CmpOperator::GtE => order.is_ge(),
                _ => unreachable!("list order requires an ordering operator"),
            }),
            CmpOrder::Unordered => Some(false),
            CmpOrder::Incomparable => None,
        })
    }

    pub(crate) fn initialize(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<()> {
        let iterable = args.get_zero_one_arg("list", vm.heap)?;
        defer_drop!(iterable, vm);
        let items = mem::take(&mut self.get_mut(vm.heap).items);
        self.get_mut(vm.heap).contains_refs = false;
        items.drop_with(vm);
        if let Some(iterable) = iterable {
            self.py_iadd_impl(iterable, vm)?;
        }
        Ok(())
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, List> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    /// Linear search by equality, stored element on the left of `==` as CPython's
    /// `list_contains` does. `ListIter` re-reads the length on every step, so a
    /// user `__eq__` re-entering the VM and shrinking the list halts the walk
    /// cleanly instead of indexing out of bounds.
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
        Type::List.into()
    }

    fn py_len(&self, vm: &VM<'h>) -> RunResult<Option<usize>> {
        Ok(Some(self.get(vm.heap).items.len()))
    }

    fn py_cmp(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<CmpOrder> {
        HeapRead::py_cmp(self, other, vm)
    }

    fn py_cmp_op(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        if other.list_subclass_id(vm.heap).is_some() {
            self.compare_order(other, op, vm)
        } else {
            Ok(None)
        }
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        // Check for slice first (Value::Ref pointing to HeapData::Slice)
        if let Some(slice) = key.get_as::<Slice>(vm.heap) {
            return self.getitem_slice(slice, vm);
        }

        // Extract integer index, accepting Int, Bool (True=1, False=0), and LongInt
        let index = key.as_index(vm, Type::List)?;

        // Convert to usize, handling negative indices (Python-style: -1 = last element)
        let len = i64::try_from(self.get(vm.heap).len()).expect("list length exceeds i64::MAX");
        let normalized_index = if index < 0 { index + len } else { index };

        // Bounds check
        if normalized_index < 0 || normalized_index >= len {
            return Err(ExcType::list_index_error());
        }

        // Return clone of the item with proper refcount increment
        // Safety: normalized_index is validated to be in [0, len) above
        let idx = usize::try_from(normalized_index).expect("list index validated non-negative");
        Ok(self.get(vm.heap).items[idx].clone_with_heap(vm))
    }

    fn py_setitem(&mut self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        defer_drop!(key, vm);
        defer_drop_mut!(value, vm);

        if let Some(slice) = key.get_as::<Slice>(vm.heap) {
            let slice = slice.clone();
            return self.setitem_slice(&slice, value, vm);
        }

        let index = match key.py_value(vm) {
            PyValue::Int(integer) => integer.to_i64(vm).ok_or_else(ExcType::index_error_int_too_large)?,
            PyValue::Bool(value) => i64::from(value),
            _ => {
                let key_type = key.py_type_name(vm);
                return Err(ExcType::type_error_indices(Type::List, &key_type));
            }
        };

        // Normalize negative indices (Python-style: -1 = last element)
        let len = i64::try_from(self.get(vm.heap).len()).expect("list length exceeds i64::MAX");
        let normalized_index = if index < 0 { index + len } else { index };

        // Bounds check
        if normalized_index < 0 || normalized_index >= len {
            return Err(ExcType::list_assignment_index_error());
        }

        let idx = usize::try_from(normalized_index).expect("index validated non-negative");

        // Update contains_refs if storing a Ref (must check before swap,
        // since after swap `value` holds the old item)
        if matches!(*value, Value::Ref(_)) {
            self.get_mut(vm.heap).contains_refs = true;
        }

        // Replace value (old one dropped by defer_drop_mut guard)
        mem::swap(&mut self.get_mut(vm.heap).items[idx], value);

        Ok(())
    }

    fn py_delitem(&self, key: Value, vm: &mut VM<'h>) -> RunResult<()> {
        defer_drop!(key, vm);
        if let Some(slice) = key.get_as::<Slice>(vm.heap).cloned() {
            self.delitem_slice(&slice, vm)
        } else {
            let index = key.as_index(vm, Type::List)?;
            let len = i64::try_from(self.get(vm.heap).len()).expect("list length exceeds i64::MAX");
            let index = if index < 0 { index + len } else { index };
            if !(0..len).contains(&index) {
                return Err(ExcType::list_assignment_index_error());
            }
            let idx = usize::try_from(index).expect("index validated non-negative");
            let item = self.get_mut(vm.heap).items.remove(idx);
            item.drop_with(vm);
            Ok(())
        }
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = read_list_storage(other, vm.heap) else {
            return Ok(None);
        };
        if self.get(vm.heap).items.len() != other.get(vm.heap).items.len() {
            return Ok(Some(false));
        }
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((i, a)) = iter.next_with_index(vm)? {
            // `ListIter` re-reads `self`'s length each step, but `other` is
            // indexed directly and a user `__eq__` may have shrunk it.
            let Some(b) = other.try_clone_item(i, vm) else {
                break;
            };
            defer_drop!(b, vm);
            if !a.py_eq(b, vm)? {
                return Ok(Some(false));
            }
        }
        // Equal element-wise as far as both lists still reach; a mutating
        // `__eq__` can leave them different lengths, which CPython reports as
        // not equal.
        Ok(Some(self.get(vm.heap).items.len() == other.get(vm.heap).items.len()))
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(!self.get(vm.heap).items.is_empty())
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        repr_sequence_fmt(
            '[',
            ']',
            |heap, i| self.get(heap).items.get(i).map(|item| item.clone_with_heap(heap)),
            f,
            vm,
            heap_ids,
        )
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(other) = read_list_storage(other, vm.heap) else {
            return Ok(None);
        };
        // The guard releases our clones if cloning `other` hits the memory limit.
        let mut items = DropGuard::new(self.clone_all_items(vm)?, vm);
        let (left, vm) = items.as_parts_mut();
        left.extend(other.clone_all_items(vm)?);
        let (items, vm) = items.into_parts();
        Ok(Some(Value::allocate(List::new(items), vm.heap)))
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(None);
        };
        let len = self.get(vm.heap).len();
        // An empty operand yields `[]` however large `count` is; without this the
        // loop below would spin `count` times over nothing.
        if count == 0 || len == 0 {
            return Ok(Some(Value::allocate(List::new(Vec::new()), vm.heap)));
        }
        let total = repeated_len(len, count, VALUE_SIZE)?;
        check_repeat_size(len.saturating_mul(VALUE_SIZE), count, vm.heap.tracker())?;
        // The guard releases the clones built so far if the time poll trips.
        let mut result = DropGuard::new(try_vec_with_capacity(total)?, vm);
        for rep in 0..count {
            let (items, vm) = result.as_parts_mut();
            items.extend(self.get(vm.heap).items().cloned(vm.heap));
            vm.heap.tracker().check_time_every(rep)?;
        }
        let (items, vm) = result.into_parts();
        Ok(Some(Value::allocate(List::new(items), vm.heap)))
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    /// Extends in place from a list or synchronous iterable, preserving aliases.
    fn py_iadd_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        // Lists use bulk copying; other operands follow the iterator protocol, including its errors.
        let other_id = other.ref_id().and_then(|id| match vm.heap.get(id) {
            HeapData::List(_) => Some(id),
            HeapData::Instance(instance) => instance.native_list(vm.heap).filter(|id| *id == self.id()),
            _ => None,
        });
        let Some(other_id) = other_id else {
            // Append as the source yields so an iterator error keeps earlier additions.
            let iterator = other.py_iter(vm)?.require_synchronous(vm)?;
            defer_drop!(iterator, vm);
            let mut iterator = iterator.read(vm);

            // Preflight the size hint; append still checks growth if the iterator yields more.
            let hint = iterator.iter_size_hint(vm);
            vm.heap.tracker().check_allocation(hint.saturating_mul(VALUE_SIZE))?;

            while let Some(item) = iterator.py_next(vm)? {
                self.append(vm, item)?;
            }
            return Ok(true);
        };

        if other_id == self.id() {
            // Snapshot before extending so `a += a` copies only the original items.
            // Budget for both the snapshot and target growth before acquiring owned references.
            let len = self.get(vm.heap).items.len();
            vm.heap.tracker().check_allocation(len.saturating_mul(2 * VALUE_SIZE))?;
            self.get_mut(vm.heap)
                .items
                .try_reserve_exact(len)
                .map_err(|_| ExcType::allocation_too_large())?;
            let items = self.clone_all_items(vm)?;
            // Duplicating existing elements cannot change whether this list contains heap references.
            self.get_mut(vm.heap).items.extend(items);
        } else {
            // Read source list via HeapRead, clone items into a temporary Vec.
            // Checked at 2× — the clone plus the target growth — see above.
            let source = vm.heap.read(other_id);
            let HeapReadOutput::List(source_list) = source else {
                return Ok(false);
            };
            let source_len = source_list.get(vm.heap).len();
            vm.heap
                .tracker()
                .check_allocation(source_len.saturating_mul(2 * VALUE_SIZE))?;
            // Exact reservation avoids doubling a full list for a small source.
            self.get_mut(vm.heap)
                .items
                .try_reserve_exact(source_len)
                .map_err(|_| ExcType::allocation_too_large())?;
            let source_items = source_list.clone_all_items(vm)?;
            self.get_mut(vm.heap).extend_owned(source_items);
        }

        Ok(true)
    }

    /// Repeats for integer or `__index__` counts, retaining identity and shared elements.
    fn py_imul_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(false);
        };

        // `__index__` can resize this list; read its length only after conversion.
        let len = self.get(vm.heap).items.len();
        // These no-op repetitions need neither allocation nor reference-count changes.
        if count == 1 || len == 0 {
            return Ok(true);
        }

        // Clear the existing list rather than replacing it, so aliases also see an empty list.
        // Detach the items before releasing their references, which may include the list itself.
        if count == 0 {
            let items = mem::take(&mut self.get_mut(vm.heap).items);
            self.get_mut(vm.heap).contains_refs = false;
            items.drop_with(vm);
            return Ok(true);
        }

        // Check and reserve the entire result before appending, so allocation failure leaves it unchanged.
        check_repeat_size(len.saturating_mul(VALUE_SIZE), count, vm.heap.tracker())?;
        let total = len.checked_mul(count).ok_or_else(ExcType::allocation_too_large)?;
        self.get_mut(vm.heap)
            .items
            .try_reserve_exact(total - len)
            .map_err(|_| ExcType::allocation_too_large())?;

        // Grow from the original prefix without a snapshot; only the vector's storage may move.
        // Cloning preserves element identity; `contains_refs` stays valid because every element is already present.
        for index in len..total {
            let item = self.get(vm.heap).items[index % len].clone_with_heap(vm.heap);
            self.get_mut(vm.heap).items.push(item);
            vm.heap.tracker().check_time_every(index)?;
        }
        Ok(true)
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let list_id = self.id();
        let iterator = Value::allocate(ListIterator::new(list_id), vm.heap);
        vm.heap.inc_ref(list_id);
        Ok(CallResult::Value(iterator))
    }
}

impl HeapItem for List {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        // Skip iteration if no refs - major GC optimization for lists of primitives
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

/// Writes a formatted sequence of values to a formatter.
///
/// This helper function is used to implement `__repr__` for sequence types like
/// lists and tuples. It writes items as comma-separated repr interns.
///
/// There is no length parameter: `get_item` is asked for indices from 0 until
/// it returns `None`. For an immutable sequence (tuple) that is simply its
/// fixed end; for a mutable one (list) it means a user `__repr__` growing or
/// shrinking the sequence mid-format is observed rather than panicking on a
/// stale bound — CPython's list repr re-checks the live length the same way.
///
/// # Arguments
/// * `start` - The opening character (e.g., '[' for lists, '(' for tuples)
/// * `end` - The closing character (e.g., ']' for lists, ')' for tuples)
/// * `get_item` - Returns an owned clone of the i-th value via brief heap access,
///   or `None` once `i` is out of range. The clone keeps the item alive across
///   user `__repr__` calls that may remove it from the container.
/// * `f` - The formatter to write to
/// * `vm` - The VM for resolving value references and looking up interned strings
/// * `heap_ids` - Set of heap IDs being repr'd (for cycle detection)
pub(crate) fn repr_sequence_fmt<'h>(
    start: char,
    end: char,
    get_item: impl Fn(&HeapReader<'h>, usize) -> Option<Value>,
    f: &mut impl Write,
    vm: &mut VM<'h>,
    heap_ids: &mut LazyHeapSet,
) -> RunResult<()> {
    // Check depth limit before recursing
    let Ok(mut guard) = vm.recursion_guard() else {
        return Ok(f.write_str("...")?);
    };
    let vm = &mut *guard;

    f.write_char(start)?;
    // The item is fetched before the separator is written so nothing is emitted
    // for an index that turned out to be out of range. `repr_should_truncate` bounds
    // reprs that keep growing the sequence from inside a user `__repr__`.
    for i in 0.. {
        let Some(item) = get_item(vm.heap, i) else { break };
        defer_drop!(item, vm);
        if i > 0 {
            if repr_should_truncate(i, vm)? {
                f.write_str(", ...[timeout]")?;
                break;
            }
            f.write_str(", ")?;
        }
        item.py_repr_fmt(f, vm, heap_ids)?;
    }
    f.write_char(end)?;

    Ok(())
}

/// Writes the comma-separated reprs of an already-snapshotted item slice.
///
/// The slice is a refcount-bumped snapshot owned by the caller (deque, set),
/// so items are formatted by reference with no per-item clone; the caller owns
/// the recursion guard and any surrounding brackets. Live containers must go
/// through [`repr_sequence_fmt`] instead, which re-fetches (and clones) each
/// item so a mutating user `__repr__` is observed safely.
pub(crate) fn repr_items_fmt(
    items: &[Value],
    f: &mut impl Write,
    vm: &mut VM<'_>,
    heap_ids: &mut LazyHeapSet,
) -> RunResult<()> {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            if repr_should_truncate(i, vm)? {
                f.write_str(", ...[timeout]")?;
                break;
            }
            f.write_str(", ")?;
        }
        item.py_repr_fmt(f, vm, heap_ids)?;
    }
    Ok(())
}

/// Polls the time and memory soft limits every 64th item of a container repr.
///
/// `Ok(true)` means the time limit ran out, so the caller writes `", ...[timeout]"`
/// and stops (tested in `resource_limits.rs`). A memory error propagates instead,
/// since a truncated repr would let the feed carry on past `max_memory`.
pub(crate) fn repr_should_truncate(i: usize, vm: &VM<'_>) -> RunResult<bool> {
    match vm.heap.tracker().check_memory_time_every(i) {
        Ok(()) => Ok(false),
        Err(ResourceError::Time { .. }) => Ok(true),
        Err(err) => Err(err.into()),
    }
}

/// Iterates over a list while observing changes to its current contents.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ListIterator {
    /// Owned reference to the list under iteration.
    list: HeapId,
    /// Index of the next item to yield.
    index: usize,
}

impl ListIterator {
    /// Creates an iterator which takes ownership of one reference to `list`.
    pub(crate) fn new(list: HeapId) -> Self {
        Self { list, index: 0 }
    }

    /// Returns the list kept alive by this iterator.
    pub(crate) fn list_id(&self) -> HeapId {
        self.list
    }

    /// Returns the number of items remaining in the list's current contents.
    pub(crate) fn size_hint(&self, heap: &Heap) -> usize {
        let HeapData::List(list) = heap.get(self.list) else {
            unreachable!("list iterator must reference a list")
        };
        list.len().saturating_sub(self.index)
    }
}

impl HeapItem for ListIterator {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        stack.push(self.list);
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, ListIterator> {
    fn py_is_iterator(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::ListIterator.into()
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let (list_id, index) = {
            let iterator = self.get(vm.heap);
            (iterator.list, iterator.index)
        };
        let item = match vm.heap.get(list_id) {
            HeapData::List(list) => list.items.get(index).map(|item| item.clone_with_heap(vm.heap)),
            _ => unreachable!("list iterator must reference a list"),
        };
        if item.is_some() {
            self.get_mut(vm.heap).index += 1;
        }
        Ok(item.map(CallResult::Value))
    }
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, List> {
    /// Copies into a shell memoized before its items are, so a list holding
    /// itself resolves to the shell rather than recursing forever.
    #[inline(never)]
    fn py_deep_copy(&self, source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let copy_id = vm.heap.allocate(HeapData::List(List::new(Vec::new())));
        let mut guard = DropGuard::new(Value::Ref(copy_id), vm);
        let (copy, vm) = guard.as_parts_mut();
        memo.insert(source, copy, vm)?;
        self.deep_copy_items_into(copy_id, memo, vm)?;
        Ok(guard.into_inner())
    }
}

impl<'h> HeapRead<'h, List> {
    pub(crate) fn deep_copy_items_into(&self, copy_id: HeapId, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<()> {
        let len = self.get(vm.heap).len();
        let dest = vm.heap.read_as::<List>(copy_id).expect("copy owns list storage");
        vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
        // The length is never cached across a step: copying an item runs Python
        // (a `__deepcopy__` hook, or a `__hash__` reached while filling a nested
        // dict), which can shrink the source. Reading it live also visits items
        // appended mid-walk, which is what CPython's `for a in x` does.
        for index in 0.. {
            vm.heap.tracker().check_time_every(index)?;
            let Some(item) = self.try_clone_item(index, vm) else {
                break;
            };
            defer_drop!(item, vm);
            let copied = deep_copy(item, memo, vm)?;
            dest.append(vm, copied)?;
        }
        Ok(())
    }
}

pub(crate) struct PyListImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyListImpl {
    type Receiver = HeapObjectRead<'heap, List>;

    #[pystaticmethod(DunderNew)]
    fn __new__(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
        list_new(vm, args)
    }

    #[pymethod(DunderInit)]
    fn __init__<'h>(list: &mut HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        list.initialize(args, vm)?;
        Ok(Value::None)
    }

    #[pymethod(DunderLen)]
    fn __len__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("list.__len__", vm.heap)?;
        Ok(Value::Int(
            i64::try_from(list.get(vm.heap).len()).map_err(|_| ExcType::overflow_c_ssize_t())?,
        ))
    }

    #[pymethod(DunderIter)]
    fn __iter__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        args.check_zero_args("list.__iter__", vm.heap)?;
        list.py_iter(vm)
    }

    #[pymethod(DunderGetitem)]
    fn __getitem__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let key = args.get_one_arg("list.__getitem__", vm.heap)?;
        defer_drop!(key, vm);
        list.py_getitem(key, vm)
    }

    #[pymethod(DunderSetitem)]
    fn __setitem__<'h>(list: &mut HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (key, value) = args.get_two_args("list.__setitem__", vm.heap)?;
        list.py_setitem(key, value, vm)?;
        Ok(Value::None)
    }

    #[pymethod(DunderContains)]
    fn __contains__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let item = args.get_one_arg("list.__contains__", vm.heap)?;
        defer_drop!(item, vm);
        Ok(Value::Bool(list.py_contains_impl(item, vm)?.unwrap_or(false)))
    }

    #[pymethod(DunderEq)]
    fn __eq__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__eq__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(list.py_eq_impl(other, vm)?.map_or(Value::NotImplemented, Value::Bool))
    }

    #[pymethod(DunderLt)]
    fn __lt__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__lt__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(list
            .compare_order(other, CmpOperator::Lt, vm)?
            .map_or(Value::NotImplemented, Value::Bool))
    }

    #[pymethod(DunderLe)]
    fn __le__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__le__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(list
            .compare_order(other, CmpOperator::LtE, vm)?
            .map_or(Value::NotImplemented, Value::Bool))
    }

    #[pymethod(DunderGt)]
    fn __gt__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__gt__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(list
            .compare_order(other, CmpOperator::Gt, vm)?
            .map_or(Value::NotImplemented, Value::Bool))
    }

    #[pymethod(DunderGe)]
    fn __ge__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__ge__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(list
            .compare_order(other, CmpOperator::GtE, vm)?
            .map_or(Value::NotImplemented, Value::Bool))
    }

    #[pymethod(DunderRepr)]
    fn __repr__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("list.__repr__", vm.heap)?;
        PyValue::from_heap(list.id(), vm.heap).py_repr(vm)
    }

    #[pymethod(DunderAdd)]
    fn __add__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__add__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(list.py_add_impl(other, vm)?.unwrap_or(Value::NotImplemented))
    }

    #[pymethod(DunderMul)]
    fn __mul__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__mul__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(list.py_mul_impl(other, vm)?.unwrap_or(Value::NotImplemented))
    }

    #[pymethod(DunderRmul)]
    fn __rmul__<'h>(list: &HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__rmul__", vm.heap)?;
        defer_drop!(other, vm);
        Ok(list.py_rmul_impl(other, vm)?.unwrap_or(Value::NotImplemented))
    }

    #[pymethod(DunderIadd)]
    fn __iadd__<'h>(list: &mut HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__iadd__", vm.heap)?;
        defer_drop!(other, vm);
        if list.py_iadd_impl(other, vm)? {
            Ok(list.clone_value(vm.heap))
        } else {
            Ok(Value::NotImplemented)
        }
    }

    #[pymethod(DunderImul)]
    fn __imul__<'h>(list: &mut HeapObjectRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("list.__imul__", vm.heap)?;
        defer_drop!(other, vm);
        if list.py_imul_impl(other, vm)? {
            Ok(list.clone_value(vm.heap))
        } else {
            Ok(Value::NotImplemented)
        }
    }

    #[pymethod(Append)]
    fn append<'h>(list: &HeapReadMut<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let item = args.get_one_arg("list.append", vm.heap)?;
        list.append(vm, item)?;
        Ok(Value::None)
    }

    /// Implements Python's `list.insert(index, item)` method.
    #[pymethod(Insert)]
    fn insert<'h>(list: &HeapReadMut<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (index_obj, item) = args.get_two_args("insert", vm.heap)?;
        defer_drop!(index_obj, vm);
        let mut item_guard = DropGuard::new(item, vm);
        let vm = item_guard.ctx();
        // Python's insert() handles negative indices by adding len
        // If still negative after adding len, clamps to 0
        // If >= len, appends to end
        let index_i64 = index_obj.as_int(vm)?;
        let len = list.get(vm.heap).items.len();
        let len_i64 = i64::try_from(len).expect("list length exceeds i64::MAX");
        let index = if index_i64 < 0 {
            // Negative index: add length, clamp to 0 if still negative
            let adjusted = index_i64 + len_i64;
            usize::try_from(adjusted).unwrap_or(0)
        } else {
            // Positive index: clamp to len if too large
            usize::try_from(index_i64).unwrap_or(len)
        };
        let (item, heap) = item_guard.into_parts();
        list.insert(heap, index, item)?;
        Ok(Value::None)
    }

    /// Implements Python's `list.pop([index])` method.
    ///
    /// Removes the item at the given index (default: -1) and returns it.
    /// Raises IndexError if the list is empty or the index is out of range.
    #[pymethod(Pop)]
    fn pop<'h>(list: &HeapReadMut<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let index_arg = args.get_zero_one_arg("list.pop", vm.heap)?;

        // Validate index type FIRST (if provided), matching Python's validation order.
        // Python raises TypeError for bad index type even on empty list.
        let index_i64 = if let Some(v) = index_arg {
            let result = v.as_int(vm);
            v.drop_with(vm);
            result?
        } else {
            -1
        };

        // THEN check empty list
        if list.get(vm.heap).items.is_empty() {
            return Err(ExcType::index_error_pop_empty_list());
        }

        // Normalize index
        let len = list.get(vm.heap).items.len();
        let len_i64 = i64::try_from(len).expect("list length exceeds i64::MAX");
        let normalized = if index_i64 < 0 { index_i64 + len_i64 } else { index_i64 };

        // Bounds check
        if normalized < 0 || normalized >= len_i64 {
            return Err(ExcType::index_error_pop_out_of_range());
        }

        // Remove and return the item
        let idx = usize::try_from(normalized).expect("index validated non-negative");
        Ok(list.get_mut(vm.heap).items.remove(idx))
    }

    /// Implements Python's `list.remove(value)` method.
    ///
    /// Removes the first occurrence of value. Raises ValueError if not found.
    #[pymethod(Remove)]
    fn remove<'h>(list: &HeapReadMut<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("list.remove", vm.heap)?;
        defer_drop!(value, vm);

        let mut found_idx = None;
        {
            let iter = list.iter(vm)?;
            defer_drop_mut!(iter, vm);
            while let Some((i, item)) = iter.next_with_index(vm)? {
                if value.py_eq(item, vm)? {
                    found_idx = Some(i);
                    break;
                }
            }
        }

        match found_idx {
            Some(idx) => {
                // A matching user `__eq__` may itself have shrunk the list, leaving
                // `idx` stale; CPython clamps the deletion (`list_ass_slice`), so a
                // gone index removes nothing rather than panicking.
                let this = list.get_mut(vm.heap);
                if idx < this.items.len() {
                    let removed = this.items.remove(idx);
                    removed.drop_with(vm.heap);
                }
                Ok(Value::None)
            }
            None => Err(ExcType::value_error_remove_not_in_list()),
        }
    }

    /// Implements Python's `list.clear()` method.
    ///
    /// Removes all items from the list.
    #[pymethod(Clear)]
    fn clear<'h>(list: &HeapReadMut<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("list.clear", vm.heap)?;
        mem::take(&mut list.get_mut(vm.heap).items).drop_with(vm);
        // Note: contains_refs stays true even if all refs removed, per conservative GC strategy
        Ok(Value::None)
    }

    /// Implements Python's `list.copy()` method.
    ///
    /// Returns a shallow copy of the list, preflighting the slot bytes like
    /// `clone_all_items` so a huge copy fails with a graceful `MemoryError`.
    #[pymethod(Copy)]
    fn copy<'h>(list: &HeapRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("list.copy", vm.heap)?;
        let items = list.get(vm.heap).items().to_vec(vm.heap)?;
        Ok(Value::allocate(List::new(items), vm.heap))
    }

    /// Implements Python's `list.extend(iterable)` method.
    ///
    /// Extends the list by appending all items from the iterable.
    #[pymethod(Extend)]
    fn extend<'h>(list: &HeapReadMut<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let iterable = args.get_one_arg("list.extend", vm.heap)?;
        let items: SmallVec<[_; 2]> = collect_owned_iterable(iterable, vm)?;

        list.get_mut(vm.heap).extend_owned(items);

        Ok(Value::None)
    }

    /// Implements Python's `list.index(value[, start[, end]])` method.
    ///
    /// Returns the index of the first occurrence of value.
    /// Raises ValueError if the value is not found.
    #[pymethod(Index)]
    fn index<'h>(list: &HeapRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let pos_args = args.into_pos_only("list.index", vm.heap)?;
        defer_drop!(pos_args, vm);

        // Bounds are coerced before the length is read: the coercion may dispatch a
        // user `__index__` that mutates this list, and CPython normalizes against the
        // length *after* argument parsing. Reading it first would resolve a negative
        // bound against a stale length and search the wrong window.
        let (value, start_arg, end_arg) = match pos_args.as_slice() {
            [] => return Err(ExcType::type_error_at_least("list.index", 1, 0)),
            [value] => (value, None, None),
            [value, start_arg] => (value, Some(value_to_i64_bound(start_arg, vm)?), None),
            [value, start_arg, end_arg] => (
                value,
                Some(value_to_i64_bound(start_arg, vm)?),
                Some(value_to_i64_bound(end_arg, vm)?),
            ),
            other => return Err(ExcType::type_error_at_most("list.index", 3, other.len())),
        };

        let len = list.get(vm.heap).items.len();
        let start = start_arg.map_or(0, |i| normalize_sequence_index(i, len));
        let end = end_arg.map_or(len, |i| normalize_sequence_index(i, len)).max(start);

        // Nested short offset searches may never reach an iterator checkpoint.
        vm.heap.tracker().check_time()?;

        let mut iter = list.iter(vm)?;
        // Excluded prefix entries need neither equality calls nor reference-count traffic.
        iter.index = start;
        defer_drop_mut!(iter, vm);
        while let Some((idx, item)) = iter.next_with_index(vm)? {
            if idx >= end {
                // No further matches possible inside [start, end).
                break;
            }
            if idx >= start && value.py_eq(item, vm)? {
                let i64_idx = i64::try_from(idx).expect("index exceeds i64::MAX");
                return Ok(Value::Int(i64_idx));
            }
        }
        Err(ExcType::value_error_not_in_list())
    }

    /// Implements Python's `list.count(value)` method.
    ///
    /// Returns the number of occurrences of value in the list.
    #[pymethod(Count)]
    fn count<'h>(list: &HeapRead<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("list.count", vm.heap)?;
        defer_drop!(value, vm);

        let mut count: usize = 0;
        let iter = list.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some(item) = iter.next(vm)? {
            if value.py_eq(item, vm)? {
                count += 1;
            }
        }

        let count_i64 = i64::try_from(count).expect("count exceeds i64::MAX");
        Ok(Value::Int(count_i64))
    }

    #[pymethod(Reverse)]
    fn reverse<'h>(list: &HeapReadMut<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("list.reverse", vm.heap)?;
        list.get_mut(vm.heap).items.reverse();
        Ok(Value::None)
    }

    /// Performs an in-place sort on a list with optional key function and reverse flag.
    ///
    /// To safely support user-supplied `key` callbacks (and rich-comparison `__lt__`
    /// methods) that may reentrantly mutate the same list, we follow CPython's
    /// strategy: the list's `items` vector is **detached** for the duration of the
    /// sort so the list looks empty to any reentrant code. All sort work is then
    /// performed on the detached buffer, which is always swapped back into the
    /// list afterwards. If the user mutated the live (empty) list during the
    /// sort, we additionally raise `ValueError: list modified during sort`,
    /// matching CPython exactly.
    #[pymethod(Sort)]
    fn sort<'h>(list: &HeapReadMut<'h, List>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        // Detach the list's items so reentrant access via the list's heap id sees
        // an empty list. The detached buffer is always swapped back into the list
        // when we're done. Done *before* parsing args so the reentrancy guard is
        // in place if parsing somehow allocates or drops user values that run
        // arbitrary code.
        let items = mem::take(&mut list.get_mut(vm.heap).items);
        defer_drop_mut!(items, vm);

        let sort_result = parse_and_sort(items, args, vm);

        // Swap our (sorted) buffer back into the list. Whatever the user placed
        // on the live empty list during the sort ends up in `items`; if
        // it's not empty, the user mutated the list. The `contains_refs` flag
        // survives `mem::take`, so it still describes the buffer being swapped
        // back.
        mem::swap(&mut list.get_mut(vm.heap).items, items);

        // Surface any sort error first; otherwise the modification error (if any).
        sort_result?;
        if items.is_empty() {
            Ok(Value::None)
        } else {
            Err(SimpleException::new_msg(ExcType::ValueError, "list modified during sort").into())
        }
    }
}

#[cfg(test)]
mod tests {
    use monty_types::ResourceTracker;
    use num_bigint::BigInt;

    use super::*;
    use crate::{
        heap::TrackedHeap,
        run::{Program, SessionTables},
        types::LongInt,
    };

    /// Creates a heap with a list and a LongInt index, bypassing into_value() demotion.
    ///
    /// This allows testing the defensive code path where a LongInt contains an i64-fitting value.
    fn create_heap_with_list_and_longint(list_items: Vec<Value>, index_value: BigInt) -> (TrackedHeap, HeapId, HeapId) {
        let heap = TrackedHeap::new(16, ResourceTracker::default());
        let list = List::new(list_items);
        let list_id = heap.allocate(HeapData::List(list));
        let long_int = LongInt::new(index_value);
        let index_id = heap.allocate(HeapData::LongInt(long_int));
        (heap, list_id, index_id)
    }

    /// Tests py_setitem with a LongInt index that fits in i64.
    ///
    /// This is a defensive code path - normally unreachable because LongInt::into_value()
    /// demotes i64-fitting values to Value::Int. However, it could be reached via
    /// deserialization of crafted snapshot data.
    #[test]
    fn py_setitem_longint_fits_in_i64() {
        let (mut heap, list_id, index_id) =
            create_heap_with_list_and_longint(vec![Value::Int(10), Value::Int(20), Value::Int(30)], BigInt::from(1));
        let mut tables = SessionTables::default();
        let program = Program::for_tests();

        let key = Value::Ref(index_id);
        let new_value = Value::Int(99);
        heap.inc_ref(index_id);

        let result = program.with_test_vm(&mut heap, &mut tables, |vm| {
            let HeapReadOutput::List(mut list) = vm.heap.read(list_id) else {
                panic!("expected list");
            };
            list.py_setitem(key, new_value, vm)
        });

        assert!(result.is_ok());

        // Verify the list was updated by checking it matches expected Int value
        let HeapData::List(list) = heap.get(list_id) else {
            panic!("expected list");
        };
        assert!(matches!(list.items[1], Value::Int(99)));

        // Clean up
        Value::Ref(list_id).drop_with(&mut heap);
    }

    /// Tests py_setitem with a negative LongInt index that fits in i64.
    #[test]
    fn py_setitem_longint_negative_fits_in_i64() {
        let (mut heap, list_id, index_id) = create_heap_with_list_and_longint(
            vec![Value::Int(10), Value::Int(20), Value::Int(30)],
            BigInt::from(-1), // Last element
        );
        let mut tables = SessionTables::default();
        let program = Program::for_tests();

        let key = Value::Ref(index_id);
        let new_value = Value::Int(99);
        heap.inc_ref(index_id);

        let result = program.with_test_vm(&mut heap, &mut tables, |vm| {
            let HeapReadOutput::List(mut list) = vm.heap.read(list_id) else {
                panic!("expected list");
            };
            list.py_setitem(key, new_value, vm)
        });

        assert!(result.is_ok());

        // Verify the last element was updated
        let HeapData::List(list) = heap.get(list_id) else {
            panic!("expected list");
        };
        assert!(matches!(list.items[2], Value::Int(99)));

        Value::Ref(list_id).drop_with(&mut heap);
    }

    /// Tests py_setitem with i64::MAX as a LongInt index.
    #[test]
    fn py_setitem_longint_at_i64_max() {
        let (mut heap, list_id, index_id) =
            create_heap_with_list_and_longint(vec![Value::Int(10)], BigInt::from(i64::MAX));
        let mut tables = SessionTables::default();
        let program = Program::for_tests();

        let key = Value::Ref(index_id);
        let new_value = Value::Int(99);
        heap.inc_ref(index_id);

        let result = program.with_test_vm(&mut heap, &mut tables, |vm| {
            let HeapReadOutput::List(mut list) = vm.heap.read(list_id) else {
                panic!("expected list");
            };
            list.py_setitem(key, new_value, vm)
        });

        assert!(result.is_err());

        Value::Ref(list_id).drop_with(&mut heap);
    }
}
