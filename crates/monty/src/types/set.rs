use std::{cell::Cell, fmt::Write, mem};

use monty_macros::pyattrs;
use monty_types::{ResourceError, ResourceTracker};

use super::{PyTrait, iter::checked_preallocation_hint};
use crate::{
    args::{ArgPosIter, ArgValues},
    builtins::Builtins,
    bytecode::{CallResult, ContainsVM, RecursionToken, VM},
    comparison::RichCompareOp,
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    frozen::FrozenFunction,
    hash::HashValue,
    heap::{
        BorrowedHeapRead, BorrowedHeapReadMut, ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapItem,
        HeapObjectRead, HeapRead, HeapReadMut, HeapReadOutput, HeapReader, heap_read_ref_as_field,
        heap_read_ref_as_field_mut,
    },
    modules::copy::{Memo, PyDeepCopy, deep_copy},
    py_attrs::PyAttrs,
    py_value::PyValue,
    types::{
        LazyHeapSet, Type, TypeRef,
        hash_table::{CloneTableEntry, Live, PyHashTable, TableCursor, TableEntry, TableProbe, TableSource, TableWalk},
        key_hash::{HashRole, hash_as, set_element_hash},
        repr::repr_items_fmt,
    },
    value::{VALUE_SIZE, Value},
};

/// Entry in the set storage, containing a value and its cached hash.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct SetEntry {
    #[serde(rename = "V")]
    pub(crate) value: Value,
    /// Cached hash for efficient lookup and reinsertion.
    #[serde(rename = "H")]
    pub(crate) hash: u64,
}

impl TableEntry for SetEntry {
    #[inline]
    fn probe_key(&self) -> &Value {
        &self.value
    }

    #[inline]
    fn hash(&self) -> u64 {
        self.hash
    }

    fn tombstone() -> Self {
        Self {
            value: Value::Undefined,
            hash: 0,
        }
    }

    #[inline]
    fn is_live(&self) -> bool {
        !matches!(self.value, Value::Undefined)
    }

    fn changed_size_error() -> RunError {
        ExcType::runtime_error_set_changed_size()
    }
}

impl CloneTableEntry for SetEntry {
    #[inline]
    fn clone_with_heap(&self, heap: &HeapReader<'_>) -> Self {
        Self {
            value: self.value.clone_with_heap(heap),
            hash: self.hash,
        }
    }
}

/// Internal storage shared between Set and FrozenSet.
///
/// A [`PyHashTable`] of elements: the same insertion-ordered table `dict` uses,
/// so the probe that has to survive a user `__eq__` is the one in
/// [`TableSource`] rather than a set-shaped copy of it.
#[derive(Debug, Default)]
pub(crate) struct SetStorage {
    table: PyHashTable<SetEntry>,
}

impl SetStorage {
    /// Creates a new empty set storage.
    fn new() -> Self {
        Self::default()
    }

    /// Creates a new set storage with pre-allocated capacity.
    fn with_capacity(capacity: usize) -> Self {
        Self {
            table: PyHashTable::with_capacity(capacity),
        }
    }

    /// The live entries, in insertion order, tombstones skipped.
    #[inline]
    fn live(&self) -> Live<'_, SetEntry> {
        self.table.live()
    }

    /// XORs the members' stored hashes: a frozenset's hash, which a `set` key also takes for lookups.
    fn members_hash(&self, vm: &VM<'_>) -> RunResult<HashValue> {
        let mut hash = 0;
        // Polls per physical slot, so a set's tombstones cannot delay the execution deadline.
        self.table
            .for_each_copy_entry(vm.heap.tracker(), |entry| hash ^= entry.hash)?;
        Ok(HashValue::new(hash))
    }

    /// Returns the number of elements in the set.
    pub(super) fn len(&self) -> usize {
        self.table.len()
    }

    /// Returns true if the set is empty.
    fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// Adds an element to the set, transferring ownership.
    ///
    /// Returns `Ok(true)` if the element was added (not already present),
    /// `Ok(false)` if the element was already in the set.
    /// Returns `Err` if the element is unhashable.
    ///
    /// The caller transfers ownership of `value`. If the value is already in
    /// the set, it will be dropped.
    fn add(&mut self, value: Value, vm: &mut VM<'_>) -> RunResult<bool> {
        self.add_as(value, HashRole::SetElement, vm)
    }

    /// [`Self::add`], reporting a hashing error as `role` does.
    fn add_as(&mut self, value: Value, role: HashRole, vm: &mut VM<'_>) -> RunResult<bool> {
        let mut value_guard = DropGuard::new(value, vm);
        let (value, vm) = value_guard.as_parts();
        let hash = hash_as(value, role, vm)?;
        let (value, vm) = value_guard.into_parts();
        self.add_with_hash(value, hash, vm)
    }

    /// Adds an element whose hash the caller already knows.
    ///
    /// Set-to-set algebra reuses the source entry's cached hash instead of
    /// re-running `__hash__`, matching CPython's `set_add_entry`. Passing a
    /// hash that does not match the value corrupts the index table, so only
    /// pass one taken from an existing entry for the same value.
    ///
    /// Only for storages guest code cannot reach — a set still being built, or
    /// the fresh result of an algebra op. Those cannot be mutated mid-probe,
    /// so unlike [`TableProbe::find_index`] this needs no revalidation. Use the
    /// `HeapReadMut` twin for a published set.
    fn add_with_hash(&mut self, value: Value, hash: u64, vm: &mut VM<'_>) -> RunResult<bool> {
        let mut value_guard = DropGuard::new(value, vm);
        let (value, vm) = value_guard.as_parts_mut();

        // CPython compares the stored element on the left, which an asymmetric
        // user `__eq__` can tell apart — `TableProbe::find_index` does the same.
        let existing = self
            .table
            .try_find(hash, |entry| entry.value.py_eq(value, vm))?
            .is_some();

        if existing {
            Ok(false)
        } else {
            let (value, vm) = value_guard.into_parts();
            if let Err(err) = self.table.check_growth(vm.heap.tracker()) {
                value.drop_with(vm);
                return Err(err.into());
            }
            self.table.push(SetEntry { value, hash });
            Ok(true)
        }
    }
}

/// Hashes the key of `in`, `set.remove()` or `set.discard()`.
///
/// Like CPython's `set_contains_key` and `set_discard_key`, a `set` key that fails to hash is looked up as the
/// equal `frozenset`, so `{1} in {frozenset({1})}` is `True`. Other set operations hash their items strictly.
fn lookup_hash(value: &Value, vm: &mut VM<'_>) -> RunResult<u64> {
    match set_element_hash(value, vm) {
        Err(RunError::Exc(_))
            if let Value::Ref(id) = value
                && let PyValue::Set(set) = PyValue::from_heap(*id, vm.heap) =>
        {
            // drop-lint: ignore call std::result::Result<hash::HashValue, exception_private::RunError> -- TODO: triage
            set.get(vm.heap).storage().members_hash(vm).map(HashValue::raw)
        }
        result => result,
        // drop-lint: ignore drop std::result::Result<u64, exception_private::RunError> -- TODO: triage
    }
}

impl<'h> HeapReadMut<'h, SetStorage> {
    /// Removes an element from the set.
    ///
    /// Returns `Ok(true)` if the element was removed, `Ok(false)` if not found.
    /// Returns `Err` if the key is unhashable.
    fn remove(&self, value: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        let hash = lookup_hash(value, vm)?;
        self.remove_with_hash(value, hash, vm)
    }

    /// Set-to-set mutation reuses the hash cached by the source entry.
    fn remove_with_hash(&self, value: &Value, hash: u64, vm: &mut VM<'h>) -> RunResult<bool> {
        let Some(slot) = self.find_index(value, hash, vm)? else {
            return Ok(false);
        };

        // Remove via short-lived mutable borrow
        let removed_entry = self.get_mut(vm.heap).table.remove(slot);
        removed_entry.value.drop_with(vm);
        Ok(true)
    }

    /// Removes an element from the set without raising an error if not found.
    ///
    /// Returns `Ok(())` always (unless the key is unhashable).
    fn discard(&self, value: &Value, vm: &mut VM<'h>) -> RunResult<()> {
        self.remove(value, vm)?;
        Ok(())
    }

    /// Removes and returns an arbitrary element from the set.
    ///
    /// Returns `Err(KeyError)` if the set is empty.
    fn pop(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        if self.get(vm.heap).is_empty() {
            return Err(ExcType::key_error_pop_empty_set());
        }

        // Remove the last entry (most efficient)
        let entry = self.get_mut(vm.heap).table.pop_last().expect("checked non-empty");
        Ok(entry.value)
    }

    /// Removes all elements from the set.
    fn clear(&self, vm: &mut VM<'h>) {
        let entries = self.get_mut(vm.heap).table.take_entries();
        entries.drop_with(vm);
    }
}

impl<'h> HeapRead<'h, SetStorage> {
    /// Copies live members with cached hashes, preflighting storage and polling the deadline.
    #[inline]
    fn copy(&self, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        Ok(SetStorage {
            table: self.copy_table(vm)?,
        })
    }

    /// Applies algebra to prepared storage; result wrapping belongs to set/frozenset callers.
    fn algebra(&self, other: &Self, op: SetAlgebra, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        match op {
            SetAlgebra::Union => self.union(other, vm),
            SetAlgebra::Intersection => self.intersection(other, vm),
            SetAlgebra::Difference => self.difference(other, vm),
            SetAlgebra::SymmetricDifference => self.symmetric_difference(other, vm),
        }
    }

    /// Applies set algebra or returns `None` to let the other operand handle it.
    fn algebra_from_operand(&self, other: &Value, op: SetAlgebra, vm: &mut VM<'h>) -> RunResult<Option<SetStorage>> {
        let other_storage = if matches!(op, SetAlgebra::Intersection) {
            // Dict views' reflected `&` probes live membership and always returns a plain set.
            copy_storage_from_set(other, vm)?
        } else {
            get_storage_from_set_operand(other, vm)?
        };
        let Some(other_storage) = other_storage else {
            return Ok(None);
        };
        defer_drop!(other_storage, vm);
        let other_storage = vm.heap.protect(other_storage);
        self.algebra(&other_storage, op, vm).map(Some)
    }

    /// Method forms accept any iterable, whose owned snapshot must survive comparison callbacks.
    fn algebra_from_value(&self, other: Value, op: SetAlgebra, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        // A non-set intersection can finish without materializing the whole operand.
        if matches!(op, SetAlgebra::Intersection) && borrow_set_storage(&other, vm.heap).is_none() {
            return self.intersection_iterable(other, vm);
        }
        let Set(other_storage) = Set::from_iterable_as(other, op.hash_role(), vm)?;
        defer_drop!(other_storage, vm);
        let other_storage = vm.heap.protect(other_storage);
        self.algebra(&other_storage, op, vm)
    }

    /// Applies method-form algebra over `*others` left to right; with none, CPython returns a copy.
    ///
    /// As in CPython, union and difference then update the first result in place
    /// rather than copying it for each later argument, so `set().union(*many)` stays linear.
    fn algebra_from_values(&self, others: ArgPosIter, op: SetAlgebra, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        defer_drop_mut!(others, vm);
        let first = match others.next() {
            Some(first) => self.algebra_from_value(first, op, vm)?,
            None => self.copy(vm)?,
        };
        let mut result_guard = DropGuard::new(first, vm);
        for other in others.by_ref() {
            let (result, vm) = result_guard.as_parts_mut();
            if matches!(op, SetAlgebra::Union | SetAlgebra::Difference) {
                let Set(other_storage) = Set::from_iterable_as(other, op.hash_role(), vm)?;
                defer_drop!(other_storage, vm);
                let other_storage = vm.heap.protect(other_storage);
                let iter = other_storage.iter(vm)?;
                defer_drop_mut!(iter, vm);
                while let Some((value, hash)) = iter.next_entry(vm)? {
                    if matches!(op, SetAlgebra::Union) {
                        result.add_with_hash(value.clone_with_heap(vm.heap), hash, vm)?;
                    } else {
                        vm.heap.protect_mut(&mut *result).remove_with_hash(value, hash, vm)?;
                    }
                }
            } else {
                let next = vm.heap.protect(&*result).algebra_from_value(other, op, vm)?;
                mem::replace(result, next).drop_with(vm);
            }
        }
        Ok(result_guard.into_inner())
    }

    /// Compares owned snapshots so equality callbacks cannot invalidate either operand's storage.
    fn comparison_op(&self, other: &Value, op: SetComparison, vm: &mut VM<'h>) -> RunResult<bool> {
        let other_storage = if let Some(storage) = copy_storage_from_set(other, vm)? {
            storage
        } else {
            Set::from_iterable_as(other.clone_with_heap(vm), op.hash_role(), vm)?.0
        };
        defer_drop!(other_storage, vm);

        let self_storage = self.copy(vm)?;
        defer_drop!(self_storage, vm);
        let self_read = vm.heap.protect(self_storage);
        let other_read = vm.heap.protect(other_storage);

        match op {
            SetComparison::Subset => self_read.is_subset(&other_read, vm),
            SetComparison::Superset => other_read.is_subset(&self_read, vm),
            SetComparison::Disjoint => self_storage.is_disjoint(other_storage, vm),
        }
    }

    /// Checks if the set contains a value.
    pub fn contains(&self, value: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        let hash = lookup_hash(value, vm)?;
        self.contains_with_hash(value, hash, vm)
    }

    /// Checks membership using a hash the caller already knows.
    ///
    /// CPython's `set_contains_entry` takes the stored hash, so set-to-set
    /// operations never re-run `__hash__` on an element that is already a set
    /// member. Monty does the same: besides matching CPython's call counts, it
    /// keeps user code out of the loops that walk a live set.
    pub fn contains_with_hash(&self, value: &Value, hash: u64, vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(self.find_index(value, hash, vm)?.is_some())
    }
}

/// Probing and walking a live set goes through the shared table machinery, so
/// the mutation-safety reasoning lives in one place rather than in a set-shaped
/// copy of the dict probe.
impl<'h> TableSource<'h> for HeapRead<'h, SetStorage> {
    type Entry = SetEntry;

    fn table<'r>(&'r self, vm: &'r VM<'h>) -> &'r PyHashTable<SetEntry> {
        &self.get(vm.heap).table
    }
}

impl SetStorage {
    /// Appends a clone of every member to `members`, polling the clock as it goes.
    ///
    /// `copy.deepcopy` snapshots a set this way before copying any member, as
    /// CPython's reduction through `list(x)` does, so a hook that mutates the
    /// source cannot disturb the walk. `members` is the caller's to release.
    pub(crate) fn clone_members_into(&self, members: &mut Vec<Value>, heap: &HeapReader<'_>) -> RunResult<()> {
        for (index, value) in self.iter().enumerate() {
            heap.tracker().check_time_every(index)?;
            members.push(value.clone_with_heap(heap));
        }
        Ok(())
    }

    /// Returns an iterator over the values in the set.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Value> {
        self.live().map(|e| &e.value)
    }

    /// Collects heap IDs for reference counting cleanup.
    ///
    /// Only called on a set being freed, so its entries can be taken.
    fn collect_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        for entry in &mut self.table.take_entries() {
            if let Value::Ref(id) = &entry.value {
                stack.push(*id);
                #[cfg(feature = "memory-model-checks")]
                entry.value.dec_ref_forget();
            }
            // drop-lint: ignore drop std::vec::Vec<types::set::SetEntry> — Each entry hands off and marks its ref before the buffer drops.
        }
    }
}

impl<'h> HeapRead<'h, SetStorage> {
    /// Compares two sets for equality.
    fn eq(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<bool> {
        if self.get(vm.heap).len() != other.get(vm.heap).len() {
            return Ok(false);
        }
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((elem, hash)) = iter.next_entry(vm)? {
            if !other.contains_with_hash(elem, hash, vm)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Set ordering tests containment; overlapping sets can satisfy neither <= nor >=.
    fn compare_storage(&self, other: &Self, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let lhs_len = self.get(vm.heap).len();
        let rhs_len = other.get(vm.heap).len();

        // Strict containment requires different lengths; non-strict containment includes equality.
        let (smaller, larger) = match op {
            RichCompareOp::Lt if lhs_len < rhs_len => (self, other),
            RichCompareOp::Le if lhs_len <= rhs_len => (self, other),
            RichCompareOp::Gt if lhs_len > rhs_len => (other, self),
            RichCompareOp::Ge if lhs_len >= rhs_len => (other, self),
            RichCompareOp::Lt | RichCompareOp::Le | RichCompareOp::Gt | RichCompareOp::Ge => return Ok(Some(false)),
            _ => return Ok(None),
        };

        Ok(Some(smaller.is_subset(larger, vm)?))
    }

    /// Tests containment using cached hashes, without cloning either set's storage.
    fn is_subset(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<bool> {
        let iter = self.iter(vm)?;
        defer_drop_mut!(iter, vm);
        while let Some((elem, hash)) = iter.next_entry(vm)? {
            if !other.contains_with_hash(elem, hash, vm)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Ordering accepts set, frozenset, dict_keys and dict_items, in either operand position.
    /// Other iterables (including dict_values) are accepted by issubset/issuperset, but not by these operators.
    fn compare_operand(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        match other.read_heap(vm) {
            Some(view @ (HeapReadOutput::DictKeysView(_) | HeapReadOutput::DictItemsView(_))) => {
                let view = PyValue::from(view);
                let lhs_len = self.get(vm.heap).len();
                let rhs_len = usize::try_from(view.py_len_impl_sync(vm)?.expect("dict views have a length"))
                    .expect("dict view length fits usize");
                let possible = match op {
                    RichCompareOp::Lt => lhs_len < rhs_len,
                    RichCompareOp::Le => lhs_len <= rhs_len,
                    RichCompareOp::Gt => lhs_len > rhs_len,
                    RichCompareOp::Ge => lhs_len >= rhs_len,
                    _ => return Ok(None),
                };
                if !possible {
                    return Ok(Some(false));
                }

                // Probe the view directly: an items view may contain unhashable values
                // without preventing a set from being its subset.
                if matches!(op, RichCompareOp::Lt | RichCompareOp::Le) {
                    let iter = self.iter(vm)?;
                    defer_drop_mut!(iter, vm);
                    while let Some(elem) = iter.next(vm)? {
                        if view.py_contains_impl(elem, vm)? != Some(true) {
                            return Ok(Some(false));
                        }
                    }
                    return Ok(Some(true));
                }

                let Some(storage) = get_storage_from_set_operand(other, vm)? else {
                    return Ok(None);
                };
                defer_drop!(storage, vm);
                self.compare_storage(&vm.heap.protect(storage), op, vm)
            }
            // drop-lint: allow Option::map_or std::result::Result<std::option::Option<bool>, exception_private::RunError> --
            // TODO: triage
            Some(other) => other
                .set_storage()
                .map_or(Ok(None), |storage| self.compare_storage(&storage, op, vm)),
            None => Ok(None),
        }
    }

    /// Returns a stack-borrowed lending iterator over the set's elements in
    /// insertion order, holding a recursion-depth token for its lifetime.
    ///
    /// Named `iter` despite returning a non-stdlib lending iterator (see
    /// [`SetIter`]) because that's the obvious entry point for "iterate
    /// this container".
    #[expect(clippy::iter_not_returning_iterator)]
    pub(crate) fn iter(&self, vm: &mut VM<'h>) -> RunResult<SetIter<'_, 'h>> {
        SetIter::new(self, vm)
    }
}

/// Stack-borrowed lending iterator over a heap-allocated set's elements in
/// insertion order.
///
/// Borrows a [`HeapRead`] for its lifetime, retaining its object guard or
/// protected source for the duration of iteration.
///
/// **Lending shape.** [`next`](Self::next) returns `Option<&Value>`. The
/// iterator itself owns the most-recently-yielded element (using
/// [`Value::Undefined`] as the empty sentinel) and drops the previous
/// element at the start of each `next` call, so call sites do **not** need
/// a per-item `defer_drop!`.
///
/// **Recursion guard.** Acquires a [`RecursionToken`] at construction and
/// releases it via [`DropWithContext`]. The iterator MUST be wrapped in
/// [`defer_drop_mut!`] so the token (and any in-flight element) is released
/// on every exit path — set iteration usually feeds into `py_eq` /
/// `py_hash` / membership checks which recurse on cyclic structures (e.g.
/// frozensets of frozensets).
///
/// **Mutation policy.** The initial length is captured at construction. If
/// the set's size changes between [`next`](Self::next) calls, the next step
/// returns `RuntimeError: Set changed size during iteration` (matching
/// CPython and Monty's set-iterator behavior).
pub(crate) struct SetIter<'a, 'h> {
    walk: TableWalk<'a, 'h, HeapRead<'h, SetStorage>>,
    token: RecursionToken,
    /// Most-recently-yielded element. `Value::Undefined` when nothing is
    /// held — drops on that variant are no-ops, so `next` can
    /// unconditionally release the previous slot before fetching the next.
    current: Value,
}

impl<'a, 'h> SetIter<'a, 'h> {
    fn new(storage: &'a HeapRead<'h, SetStorage>, vm: &mut VM<'h>) -> RunResult<Self> {
        let token = vm.recursion_token()?;
        Ok(Self {
            walk: TableWalk::new(storage, vm),
            token,
            current: Value::Undefined,
        })
    }

    /// Advances the iterator and returns a borrow of the next element, or
    /// `Ok(None)` on exhaustion. The returned reference is valid until the
    /// next call to `next` (or until the iterator is dropped).
    ///
    /// Returns `Err(RuntimeError)` if the set's size has changed since
    /// construction.
    pub(crate) fn next<'i>(&'i mut self, vm: &mut VM<'h>) -> RunResult<Option<&'i Value>> {
        Ok(self.next_entry(vm)?.map(|(value, _)| value))
    }

    /// [`next`](Self::next), but also yielding the element's cached hash.
    ///
    /// Set algebra passes that hash straight to the membership test and to the
    /// result set, so no element that is already a set member gets hashed
    /// again — see [`HeapRead::contains_with_hash`].
    pub(crate) fn next_entry<'i>(&'i mut self, vm: &mut VM<'h>) -> RunResult<Option<(&'i Value, u64)>> {
        // Drop the previously-yielded element (no-op when `current` is `Undefined`).
        mem::replace(&mut self.current, Value::Undefined).drop_with(vm.heap);
        let Some(entry) = self.walk.next(vm)? else {
            return Ok(None);
        };
        let hash = entry.hash;
        self.current = entry.value.clone_with_heap(vm.heap);
        Ok(Some((&self.current, hash)))
    }
}

impl<'h, C: ContainsVM<'h>> DropWithContext<C> for SetIter<'_, 'h> {
    fn drop_with(self, container: &mut C) {
        self.current.drop_with(container);
        self.token.drop_with(container);
    }
}

impl SetStorage {
    /// Returns true if this set has no elements in common with other.
    fn is_disjoint(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        // Iterate over the smaller set for efficiency
        let (smaller, larger) = if self.len() <= other.len() {
            (self, other)
        } else {
            (other, self)
        };

        for entry in smaller.live() {
            if vm
                .heap
                .protect(larger)
                .contains_with_hash(&entry.value, entry.hash, vm)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl<'h> HeapRead<'h, SetStorage> {
    /// Returns a new set containing elements in either set (union).
    fn union(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        let mut result_guard = DropGuard::new(self.copy(vm)?, vm);
        {
            let (result, vm) = result_guard.as_parts_mut();
            let iter = other.iter(vm)?;
            defer_drop_mut!(iter, vm);
            while let Some((value, hash)) = iter.next_entry(vm)? {
                let value = value.clone_with_heap(vm.heap);
                result.add_with_hash(value, hash, vm)?;
            }
        }
        Ok(result_guard.into_inner())
    }

    /// Intersects with a non-set iterable, keeping the objects yielded by that iterable.
    fn intersection_iterable(&self, other: Value, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        let iter = other.into_py_iter(vm)?.require_synchronous(vm)?;
        defer_drop!(iter, vm);
        let mut iter = iter.read(vm);
        let mut result_guard = DropGuard::new(SetStorage::new(), vm);
        let (result, vm) = result_guard.as_parts_mut();
        while let Some(item) = iter.py_next(vm)? {
            let mut item_guard = DropGuard::new(item, vm);
            let (item, vm) = item_guard.as_parts();
            let hash = hash_as(item, HashRole::Plain, vm)?;
            if self.contains_with_hash(item, hash, vm)? {
                let (item, vm) = item_guard.into_parts();
                result.add_with_hash(item, hash, vm)?;
                // CPython only checks after a match, so an empty receiver still consumes the iterator.
                if result.len() >= self.get(vm.heap).len() {
                    break;
                }
            }
        }
        Ok(result_guard.into_inner())
    }

    /// Returns a new set containing elements in both sets (intersection).
    fn intersection(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        let mut result_guard = DropGuard::new(SetStorage::new(), vm);
        {
            let (result, vm) = result_guard.as_parts_mut();
            // Iterate over the smaller set for efficiency. CPython swaps only when
            // `other` is strictly larger, so on a tie it walks `other` and tests
            // membership in `self` — observable through an asymmetric `__eq__`.
            let (smaller, larger) = if self.get(vm.heap).len() < other.get(vm.heap).len() {
                (self, other)
            } else {
                (other, self)
            };

            let iter = smaller.iter(vm)?;
            defer_drop_mut!(iter, vm);
            while let Some((value, hash)) = iter.next_entry(vm)? {
                if larger.contains_with_hash(value, hash, vm)? {
                    let value = value.clone_with_heap(vm.heap);
                    result.add_with_hash(value, hash, vm)?;
                }
            }
        }
        Ok(result_guard.into_inner())
    }

    /// Returns a new set containing elements in self but not in other (difference).
    fn difference(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        let mut result_guard = DropGuard::new(SetStorage::new(), vm);
        {
            let (result, vm) = result_guard.as_parts_mut();
            let iter = self.iter(vm)?;
            defer_drop_mut!(iter, vm);
            while let Some((value, hash)) = iter.next_entry(vm)? {
                if !other.contains_with_hash(value, hash, vm)? {
                    let value = value.clone_with_heap(vm.heap);
                    result.add_with_hash(value, hash, vm)?;
                }
            }
        }
        Ok(result_guard.into_inner())
    }

    /// Returns a new set containing elements in either set but not both (symmetric difference).
    fn symmetric_difference(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<SetStorage> {
        let mut result_guard = DropGuard::new(SetStorage::new(), vm);
        {
            let (result, vm) = result_guard.as_parts_mut();

            // Add elements in self but not in other
            let iter = self.iter(vm)?;
            defer_drop_mut!(iter, vm);
            while let Some((value, hash)) = iter.next_entry(vm)? {
                if !other.contains_with_hash(value, hash, vm)? {
                    let value = value.clone_with_heap(vm.heap);
                    result.add_with_hash(value, hash, vm)?;
                }
            }
        }
        {
            let (result, vm) = result_guard.as_parts_mut();

            // Add elements in other but not in self
            let iter = other.iter(vm)?;
            defer_drop_mut!(iter, vm);
            while let Some((value, hash)) = iter.next_entry(vm)? {
                if !self.contains_with_hash(value, hash, vm)? {
                    let value = value.clone_with_heap(vm.heap);
                    result.add_with_hash(value, hash, vm)?;
                }
            }
        }
        Ok(result_guard.into_inner())
    }
}

impl<'h> HeapRead<'h, SetStorage> {
    /// Writes the repr format to a formatter.
    fn repr_fmt(
        &self,
        f: &mut impl Write,
        vm: &mut VM<'h>,
        heap_ids: &mut LazyHeapSet,
        type_name: &str,
    ) -> RunResult<()> {
        let len = self.get(vm.heap).len();
        if len == 0 {
            return Ok(write!(f, "{type_name}()")?);
        }

        // Check depth limit before recursing
        let Ok(mut guard) = vm.recursion_guard() else {
            return Ok(f.write_str("{...}")?);
        };
        let vm = &mut *guard;

        // frozenset needs type prefix: frozenset({...}), but set doesn't: {...}
        let needs_prefix = type_name != "set";
        if needs_prefix {
            write!(f, "{type_name}(")?;
        }

        // Format a refcount-bumped snapshot of the elements: CPython's set repr
        // copies to a list first, so a user `__repr__` mutating the set
        // mid-format changes nothing (and can't invalidate indices here).
        vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
        let items = Vec::with_capacity(len);
        defer_drop_mut!(items, vm);
        // One borrow for the whole snapshot, so no user code can run under it.
        for (i, value) in self.get(vm.heap).iter().enumerate() {
            // The whole snapshot runs before `repr_items_fmt` reaches its first
            // checkpoint, so it polls the deadline itself — otherwise a big set
            // overshoots the time limit by the entire copy.
            vm.heap.tracker().check_time_every(i)?;
            items.push(value.clone_with_heap(vm.heap));
        }

        f.write_char('{')?;
        repr_items_fmt(items, f, vm, heap_ids)?;
        f.write_char('}')?;

        if needs_prefix {
            f.write_char(')')?;
        }

        Ok(())
    }
}

/// Python set type - mutable, unordered collection of unique hashable elements.
///
/// Sets support standard operations like add, remove, discard, pop, clear, as well
/// as set algebra operations like union, intersection, difference, and symmetric
/// difference.
///
/// # Reference Counting
/// When values are added, their reference counts are NOT incremented by the set -
/// the caller transfers ownership. When values are removed or the set is cleared,
/// their reference counts are decremented.
#[derive(Debug, Default)]
pub(crate) struct Set(SetStorage);

impl Set {
    /// Creates a new empty set.
    #[must_use]
    pub fn new() -> Self {
        Self(SetStorage::new())
    }

    /// Creates a set with pre-allocated capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(SetStorage::with_capacity(capacity))
    }

    /// Validates and clamps a capacity before native set preallocation.
    pub(crate) fn preallocation_capacity(requested: usize, tracker: &ResourceTracker) -> Result<usize, ResourceError> {
        checked_preallocation_hint(requested, mem::size_of::<SetEntry>(), tracker)
    }

    /// Returns the number of elements in the set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Adds an element to the set, transferring ownership.
    ///
    /// Returns `Ok(true)` if added, `Ok(false)` if already present.
    pub fn add(&mut self, value: Value, vm: &mut VM<'_>) -> RunResult<bool> {
        self.0.add(value, vm)
    }
}

impl<'h> HeapReadMut<'h, Set> {
    /// Removes an element from the set.
    ///
    /// Returns `Err(KeyError)` if the element is not present.
    pub fn remove(&self, value: &Value, vm: &mut VM<'h>) -> RunResult<()> {
        if self.storage_mut().remove(value, vm)? {
            Ok(())
        } else {
            Err(ExcType::key_error(value, vm))
        }
    }

    /// Removes an element from the set if present.
    ///
    /// Does not raise an error if the element is not found.
    pub fn discard(&self, value: &Value, vm: &mut VM<'h>) -> RunResult<()> {
        self.storage_mut().discard(value, vm)
    }

    /// Removes and returns an arbitrary element from the set.
    ///
    /// Returns `Err(KeyError)` if the set is empty.
    pub fn pop(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        self.storage_mut().pop(vm)
    }

    /// Removes all elements from the set.
    pub fn clear(&self, vm: &mut VM<'h>) {
        self.storage_mut().clear(vm);
    }

    /// Borrows the inline storage for reader-gated mutation.
    fn storage_mut(&self) -> BorrowedHeapReadMut<'_, 'h, SetStorage> {
        heap_read_ref_as_field_mut!(self, Set, 0)
    }
}

impl<'h> HeapRead<'h, Set> {
    /// Returns a shallow copy of the set.
    #[inline]
    pub fn copy(&self, vm: &mut VM<'h>) -> RunResult<Set> {
        self.storage().copy(vm).map(Set)
    }

    /// Borrows the inline storage for mutation-safe lookups and iteration.
    fn storage(&self) -> BorrowedHeapRead<'_, 'h, SetStorage> {
        heap_read_ref_as_field!(self, Set, 0)
    }
}

/// Inserts each item before advancing the source again.
pub(crate) const SET_SOURCE: &str = r"
def __monty_set(object):
    return {item for item in object}
";

impl Set {
    /// Returns the internal storage (for set operations between Set and FrozenSet).
    pub(crate) fn storage(&self) -> &SetStorage {
        &self.0
    }

    /// Returns an iterator over the set's elements in insertion order.
    ///
    /// This is primarily used by other runtime helpers that need to implement
    /// set-like protocols while still preserving Monty's single canonical set
    /// storage implementation.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Value> {
        self.0.iter()
    }

    /// Creates a set from the `set()` constructor call.
    ///
    /// - `set()` with no args returns an empty set
    /// - `set(iterable)` creates a set from any iterable (list, tuple, set, dict, range, str, bytes)
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
        // Just set()
        let Some(source) = args.get_zero_one_arg("set", vm.heap)? else {
            return Ok(CallResult::Value(Value::allocate(Self::new(), vm.heap)));
        };

        let mut input = DropGuard::new(source, vm);
        let (source, vm) = input.as_parts_mut();

        // Synchronous path
        if let Some(value) = Self::try_init_sync(vm, source)? {
            return Ok(CallResult::Value(value));
        }

        // Suspendable path
        // Hash each item before advancing the iterator again.
        let (source, vm) = input.into_parts();
        vm.call_frozen_exact(FrozenFunction::Set, [source])
    }

    /// Runs synchronously when iteration needs no Python execution or suspension.
    /// `Ok(None)` leaves the source for the fallback.
    fn try_init_sync(vm: &mut VM<'_>, source: &mut Value) -> RunResult<Option<Value>> {
        if source.py_type(vm).is_sync_iterable() {
            let source = mem::replace(source, Value::Undefined);
            let set = Self::from_iterable(source, vm)?;
            return Ok(Some(Value::allocate(set, vm.heap)));
        }
        Ok(None)
    }

    /// Creates a set from an iterable value, adding and hashing items incrementally.
    ///
    /// A set or frozenset source is copied wholesale instead, carrying its
    /// cached hashes over so `set(s)` runs no user `__hash__` — CPython's
    /// `set_update_internal` shortcut. That copy runs whole between two
    /// checkpoints, so it is preflighted: otherwise only the allocator's hard
    /// ceiling would stop `set(huge)`, killing the worker.
    fn from_iterable(iterable: Value, vm: &mut VM<'_>) -> RunResult<Self> {
        Self::from_iterable_as(iterable, HashRole::SetElement, vm)
    }

    /// [`Self::from_iterable`], reporting a hashing error as `role` does.
    fn from_iterable_as(iterable: Value, role: HashRole, vm: &mut VM<'_>) -> RunResult<Self> {
        // The preflight can refuse the copy, so the argument rides in a guard;
        // only the iterator path below takes it back.
        let mut guard = DropGuard::new(iterable, vm);
        let (iterable, vm) = guard.as_parts();
        let storage = copy_storage_from_set(iterable, vm)?;
        if let Some(storage) = storage {
            return Ok(Self(storage));
        }

        let (iterable, vm) = guard.into_parts();
        let iterator = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
        defer_drop!(iterator, vm);
        let mut iterator = iterator.read(vm);
        let hint = iterator.iter_size_hint(vm);
        let capacity = checked_preallocation_hint(hint, mem::size_of::<SetEntry>(), vm.heap.tracker())?;
        // Both the item being hashed and the items already inserted have to
        // survive an insertion that raises — an unhashable item, or a
        // colliding `__eq__` that raises — so the half-built set rides in a
        // guard until it is handed back whole.
        let mut set_guard = DropGuard::new(Self::with_capacity(capacity), vm);
        loop {
            let (set, vm) = set_guard.as_parts_mut();
            let Some(item) = iterator.py_next(vm)? else {
                break;
            };
            set.0.add_as(item, role, vm)?;
        }
        Ok(set_guard.into_inner())
    }
}

impl<'h> HeapReadOutput<'h> {
    pub(super) fn set_storage(&self) -> Option<BorrowedHeapRead<'_, 'h, SetStorage>> {
        match self {
            Self::Set(set) => Some(set.storage()),
            Self::FrozenSet(set) => Some(set.storage()),
            _ => None,
        }
    }
}

/// Borrows set/frozenset storage without reader handles; the heap borrow excludes mutation.
fn borrow_set_storage<'a>(value: &Value, heap: &'a impl ContainsHeap) -> Option<&'a SetStorage> {
    let Value::Ref(id) = value else {
        return None;
    };
    match heap.heap().get(*id) {
        HeapData::Set(set) => Some(&set.0),
        HeapData::FrozenSet(set) => Some(&set.storage),
        _ => None,
    }
}

/// Copies set/frozenset storage without iterating or calling member hash/equality methods.
#[inline]
fn copy_storage_from_set(value: &Value, vm: &mut VM<'_>) -> RunResult<Option<SetStorage>> {
    let Some(storage) = borrow_set_storage(value, vm.heap) else {
        return Ok(None);
    };
    // An empty copy retains nothing, so it needs no typed reader handles.
    if storage.is_empty() {
        return Ok(Some(SetStorage::new()));
    }

    value
        .read_heap(vm)
        .as_ref()
        .and_then(HeapReadOutput::set_storage)
        .map(|storage| storage.copy(vm))
        .transpose()
}

impl<'h> HeapObjectRead<'h, Set> {
    /// Applies algebra against prepared storage while preserving this set's identity.
    fn inplace_algebra_storage(
        &self,
        storage: &HeapRead<'h, SetStorage>,
        op: SetAlgebra,
        vm: &mut VM<'h>,
    ) -> RunResult<()> {
        if matches!(op, SetAlgebra::Intersection) {
            // Intersection builds a separate table; swap storage so aliases keep the receiver.
            let result = self.storage().intersection(storage, vm)?;
            let old = mem::replace(&mut self.get_mut(vm.heap).0, result);
            old.drop_with(vm);
        } else {
            // These operators mutate incrementally, retaining earlier updates if a comparison raises.
            let iter = storage.iter(vm)?;
            defer_drop_mut!(iter, vm);
            while let Some((value, hash)) = iter.next_entry(vm)? {
                let removed =
                    !matches!(op, SetAlgebra::Union) && self.storage_mut().remove_with_hash(value, hash, vm)?;
                if matches!(op, SetAlgebra::Union) || matches!(op, SetAlgebra::SymmetricDifference) && !removed {
                    self.add_with_hash(value.clone_with_heap(vm.heap), hash, vm)?;
                }
            }
        }
        Ok(())
    }

    /// Mutates for sets/frozensets; operators use binary/reflected fallback for other operands,
    /// while `*_update` methods fall back to iterating them.
    /// Snapshots distinct right operands and reuses cached hashes during mutation.
    fn inplace_algebra(&self, other: &Value, op: SetAlgebra, vm: &mut VM<'h>) -> RunResult<bool> {
        let Some(id) = other.ref_id() else {
            return Ok(false);
        };

        // CPython's self-operations bypass element equality; probing a copy could invoke it.
        if id == self.id() {
            if matches!(op, SetAlgebra::Difference | SetAlgebra::SymmetricDifference) {
                self.clear(vm);
            }
            return Ok(true);
        }

        let Some(storage) = copy_storage_from_set(other, vm)? else {
            return Ok(false);
        };
        defer_drop!(storage, vm);
        // Equality callbacks may clear the source and collect cycles; keep snapshot members rooted.
        let storage = vm.heap.protect(storage);
        self.inplace_algebra_storage(&storage, op, vm)?;
        Ok(true)
    }

    /// Removes every member yielded by one argument, retaining earlier removals on error.
    fn difference_update_one(&self, other: Value, vm: &mut VM<'h>) -> RunResult<()> {
        let mut guard = DropGuard::new(other, vm);
        let (other, vm) = guard.as_parts_mut();
        if self.inplace_algebra(other, SetAlgebra::Difference, vm)? {
            return Ok(());
        }

        let (other, vm) = guard.into_parts();
        let iter = other.into_py_iter(vm)?.require_synchronous(vm)?;
        defer_drop!(iter, vm);
        let mut iter = iter.read(vm);
        while let Some(item) = iter.py_next(vm)? {
            defer_drop!(item, vm);
            // Unlike `discard`, CPython's difference does not look up a `set` item as a `frozenset`.
            let hash = set_element_hash(item, vm)?;
            self.storage_mut().remove_with_hash(item, hash, vm)?;
        }
        Ok(())
    }

    /// Toggles the members of one iterable after deduplicating it into temporary storage.
    fn symmetric_difference_update_one(&self, other: Value, vm: &mut VM<'h>) -> RunResult<()> {
        let mut guard = DropGuard::new(other, vm);
        let (other, vm) = guard.as_parts_mut();
        if self.inplace_algebra(other, SetAlgebra::SymmetricDifference, vm)? {
            return Ok(());
        }

        let (other, vm) = guard.into_parts();
        let Set(storage) = Set::from_iterable(other, vm)?;
        defer_drop!(storage, vm);
        let storage = vm.heap.protect(storage);
        self.inplace_algebra_storage(&storage, SetAlgebra::SymmetricDifference, vm)
    }
}

impl<'h> HeapReadMut<'h, Set> {
    /// Adds an element to the set, transferring ownership.
    ///
    /// Returns `Ok(true)` if the element was added (not already present),
    /// `Ok(false)` if the element was already in the set (and the value is dropped).
    /// Returns `Err` if the element is unhashable (and the value is dropped).
    ///
    /// Uses the mutation-safe storage lookup ([`TableProbe::find_index`]) to
    /// detect duplicates, so a user `__eq__` mutating the set mid-add cannot
    /// leave the probe holding stale indices.
    pub fn add(&self, value: Value, vm: &mut VM<'h>) -> RunResult<bool> {
        let mut value_guard = DropGuard::new(value, vm);
        let (value, vm) = value_guard.as_parts();
        let hash = set_element_hash(value, vm)?;
        let (value, vm) = value_guard.into_parts();
        self.add_with_hash(value, hash, vm)
    }

    /// Adds an element whose hash the caller already knows.
    ///
    /// The `HeapReadMut` twin of [`SetStorage::add_with_hash`], carrying the same
    /// obligation: the hash must be the one stored for this value.
    pub(crate) fn add_with_hash(&self, value: Value, hash: u64, vm: &mut VM<'h>) -> RunResult<bool> {
        let mut value_guard = DropGuard::new(value, vm);
        let (value, vm) = value_guard.as_parts();

        if self.storage().find_index(value, hash, vm)?.is_some() {
            return Ok(false);
        }

        // Add new entry
        let (value, vm) = value_guard.into_parts();
        if let Err(err) = self.get(vm.heap).0.table.check_growth(vm.heap.tracker()) {
            value.drop_with(vm);
            return Err(err.into());
        }
        self.get_mut(vm.heap).0.table.push(SetEntry { value, hash });
        Ok(true)
    }

    /// Updates from a snapshotted set or an arbitrary iterable.
    fn hr_update(&self, other: Value, vm: &mut VM<'h>) -> RunResult<()> {
        // Empty set updates retain nothing and run no callbacks.
        if borrow_set_storage(&other, vm.heap).is_some_and(SetStorage::is_empty) {
            other.drop_with(vm);
            return Ok(());
        }
        let mut guard = DropGuard::new(other, vm);
        let (other, vm) = guard.as_parts();
        let entries = other
            .read_heap(vm)
            .as_ref()
            .and_then(HeapReadOutput::set_storage)
            .map(|storage| storage.snapshot_entries(vm, CloneTableEntry::clone_with_heap))
            .transpose()?;
        let (other, vm) = guard.into_parts();
        if let Some(entries) = entries {
            other.drop_with(vm);
            return self.extend_from_entries(entries, vm);
        }

        // Arbitrary iterables must finish collecting before the destination is mutated.
        let mut temp_set = Set::from_iterable(other, vm)?;
        self.extend_from_entries(temp_set.0.table.take_entries(), vm)
    }

    /// Inserts owned entries in order, releasing any that are left if one fails.
    ///
    /// Each insertion can run user `__eq__` and so raise, which would leave the
    /// rest of the entries holding references nobody drops — a plain `for` loop
    /// over the `Vec` would leak them. The guard on the source iterator settles
    /// whatever the loop did not reach.
    fn extend_from_entries(&self, entries: Vec<SetEntry>, vm: &mut VM<'h>) -> RunResult<()> {
        let entries = entries.into_iter();
        defer_drop_mut!(entries, vm);
        loop {
            let Some(entry) = entries.next() else {
                return Ok(());
            };
            self.add_with_hash(entry.value, entry.hash, vm)?;
        }
    }
}

impl<'h> HeapRead<'h, Set> {
    /// Checks membership through the live storage's guarded probe.
    pub(crate) fn contains(&self, value: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.storage().contains(value, vm)
    }

    /// `self.intersection(other)` for an owned iterable `other`, hashing its
    /// items bare as CPython's `set.intersection` does. Used by dict views.
    pub(crate) fn intersection_with(&self, other: Value, vm: &mut VM<'h>) -> RunResult<Value> {
        self.set_algebra(ArgPosIter::One(other), SetAlgebra::Intersection, vm)
    }

    /// Wraps shared storage algebra as a mutable set; method forms accept any iterable.
    // Keep result allocation out of native method dispatch's stack frame.
    #[inline(never)]
    fn set_algebra(&self, others: ArgPosIter, op: SetAlgebra, vm: &mut VM<'h>) -> RunResult<Value> {
        let result = self.storage().algebra_from_values(others, op, vm)?;
        Ok(Value::allocate(Set(result), vm.heap))
    }
}

/// Which set algebra operation to perform.
#[derive(Debug, Clone, Copy)]
enum SetAlgebra {
    Union,
    Intersection,
    Difference,
    SymmetricDifference,
}

/// Which set comparison operation to perform.
#[derive(Debug, Clone, Copy)]
enum SetComparison {
    Subset,
    Superset,
    Disjoint,
}

impl SetAlgebra {
    /// CPython's `set.intersection` hashes a non-set argument's items with a bare
    /// `PyObject_Hash`, so its errors are not wrapped as a set element's.
    fn hash_role(self) -> HashRole {
        match self {
            Self::Intersection => HashRole::Plain,
            Self::Union | Self::Difference | Self::SymmetricDifference => HashRole::SetElement,
        }
    }
}

impl SetComparison {
    /// CPython's `issubset` runs `set.intersection` on a non-set argument; see [`SetAlgebra::hash_role`].
    fn hash_role(self) -> HashRole {
        match self {
            Self::Subset => HashRole::Plain,
            Self::Superset | Self::Disjoint => HashRole::SetElement,
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for Set {
    fn drop_with(self, heap: &mut C) {
        self.0.drop_with(heap);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for SetStorage {
    fn drop_with(self, heap: &mut C) {
        self.table.drop_with(heap);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for FrozenSet {
    fn drop_with(self, heap: &mut C) {
        self.storage.drop_with(heap);
    }
}

impl<'h> HeapRead<'h, FrozenSet> {
    /// Checks if the frozenset contains a value, using the candidate collection pattern
    /// to avoid holding a borrow on the storage during `py_eq` calls.
    pub(crate) fn contains(&self, value: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.storage().contains(value, vm)
    }

    /// Wraps shared set subtraction as a frozenset.
    fn sub_value(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<FrozenSet>> {
        self.storage()
            .algebra_from_operand(other, SetAlgebra::Difference, vm)
            .map(|storage| storage.map(FrozenSet::wrap))
    }

    /// Applies set and when the other value is a set operand.
    fn and_value(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<FrozenSet>> {
        self.storage()
            .algebra_from_operand(other, SetAlgebra::Intersection, vm)
            .map(|storage| storage.map(FrozenSet::wrap))
    }

    /// Applies set or when the other value is a set operand.
    fn or_value(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<FrozenSet>> {
        self.storage()
            .algebra_from_operand(other, SetAlgebra::Union, vm)
            .map(|storage| storage.map(FrozenSet::wrap))
    }

    /// Applies set xor when the other value is a set operand.
    fn xor_value(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<FrozenSet>> {
        self.storage()
            .algebra_from_operand(other, SetAlgebra::SymmetricDifference, vm)
            .map(|storage| storage.map(FrozenSet::wrap))
    }

    /// Set algebra operations for frozenset via HeapRead.
    // Keep result allocation out of native method dispatch's stack frame.
    #[inline(never)]
    fn set_algebra(&self, others: ArgPosIter, op: SetAlgebra, vm: &mut VM<'h>) -> RunResult<Value> {
        let result = self.storage().algebra_from_values(others, op, vm)?;
        Ok(Value::allocate(FrozenSet::wrap(result), vm.heap))
    }
    fn storage(&self) -> BorrowedHeapRead<'_, 'h, SetStorage> {
        heap_read_ref_as_field!(self, FrozenSet, storage)
    }
}

impl<C: ContainsHeap> DropWithContext<C> for SetEntry {
    fn drop_with(self, heap: &mut C) {
        self.value.drop_with(heap);
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Set> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.contains(item, vm).map(Some)
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Set.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(SetIterator::from_set(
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

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        if op.is_equality() {
            Ok(op.equality_result(self.py_eq_impl(other, vm)?))
        } else {
            Ok(self
                .storage()
                .compare_operand(other, op, vm)?
                .map_or(Value::NotImplemented, Value::Bool))
        }
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        // `set` and `frozenset` compare equal by their members, regardless of
        // mutability. `set == dict_keys`/`dict_items` is handled by the reflected
        // pass via the dict-view impls.
        other
            .read_heap(vm)
            .as_ref()
            .and_then(HeapReadOutput::set_storage)
            .map(|other| self.storage().eq(&other, vm))
            .transpose()
    }

    fn py_sub_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(result) = self.sub_value(other, vm)? else {
            return Ok(None);
        };
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_and_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(result) = self.and_value(other, vm)? else {
            return Ok(None);
        };
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_or_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(result) = self.or_value(other, vm)? else {
            return Ok(None);
        };
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_xor_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(result) = self.xor_value(other, vm)? else {
            return Ok(None);
        };
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_isub_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.inplace_algebra(other, SetAlgebra::Difference, vm)
    }

    fn py_iand_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.inplace_algebra(other, SetAlgebra::Intersection, vm)
    }

    fn py_ior_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.inplace_algebra(other, SetAlgebra::Union, vm)
    }

    fn py_ixor_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        self.inplace_algebra(other, SetAlgebra::SymmetricDifference, vm)
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        self.storage().repr_fmt(f, vm, heap_ids, "set")
    }
}

/// Helper methods for set operations with arbitrary iterables.
impl<'h> HeapRead<'h, Set> {
    /// Wraps shared set subtraction as a mutable set.
    fn sub_value(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Set>> {
        self.storage()
            .algebra_from_operand(other, SetAlgebra::Difference, vm)
            .map(|storage| storage.map(Set))
    }

    /// Applies set and when the other value is a set operand.
    fn and_value(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Set>> {
        self.storage()
            .algebra_from_operand(other, SetAlgebra::Intersection, vm)
            .map(|storage| storage.map(Set))
    }

    /// Applies set or when the other value is a set operand.
    fn or_value(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Set>> {
        self.storage()
            .algebra_from_operand(other, SetAlgebra::Union, vm)
            .map(|storage| storage.map(Set))
    }

    /// Applies set xor when the other value is a set operand.
    fn xor_value(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Set>> {
        self.storage()
            .algebra_from_operand(other, SetAlgebra::SymmetricDifference, vm)
            .map(|storage| storage.map(Set))
    }
}

impl HeapItem for Set {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.0.collect_dec_ref_ids(stack);
    }
}

/// Python frozenset type - immutable, unordered collection of unique hashable elements.
///
/// FrozenSets support the same set algebra operations as sets (union, intersection,
/// difference, symmetric difference) but are immutable and therefore hashable.
///
/// # Hashability
/// Unlike mutable sets, frozensets can be used as dict keys or set elements because
/// they are immutable. The hash is computed as the XOR of element hashes (order-independent).
#[derive(Debug, Default)]
pub(crate) struct FrozenSet {
    storage: SetStorage,
    /// Lazily-computed Python hash.
    cached_hash: Cell<Option<HashValue>>,
}

impl FrozenSet {
    /// Wraps an existing `SetStorage` as a frozenset.
    ///
    /// The freshly-wrapped frozenset starts with an empty hash cache; the
    /// hash is computed lazily on first `py_hash` call. Inherited cache
    /// state is *not* propagated from a source frozenset — each instance
    /// manages its own cache.
    #[must_use]
    pub fn wrap(storage: SetStorage) -> Self {
        Self {
            storage,
            cached_hash: Cell::new(None),
        }
    }

    /// Creates a new empty frozenset.
    #[must_use]
    pub fn new() -> Self {
        Self::wrap(SetStorage::new())
    }

    /// Returns the number of elements in the frozenset.
    #[must_use]
    pub fn len(&self) -> usize {
        self.storage.len()
    }

    /// Returns the internal storage.
    pub(crate) fn storage(&self) -> &SetStorage {
        &self.storage
    }
}

/// Builds immutable storage after inserting all items.
pub(crate) const FROZENSET_SOURCE: &str = r"
def __monty_frozenset(object, frozen_type):
    return frozen_type({item for item in object})
";

impl FrozenSet {
    /// Creates a frozenset from a Set, consuming the Set's storage.
    ///
    /// This is used when we need to convert a mutable set to an immutable frozenset
    /// without cloning.
    pub fn from_set(set: Set) -> Self {
        Self::wrap(set.0)
    }

    /// Creates a frozenset from the `frozenset()` constructor call.
    ///
    /// - `frozenset()` with no args returns an empty frozenset
    /// - `frozenset(iterable)` creates a frozenset from any iterable (list, tuple, set, dict, range, str, bytes)
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
        // Just frozenset()
        let Some(source) = args.get_zero_one_arg("frozenset", vm.heap)? else {
            return Ok(CallResult::Value(Value::allocate(Self::new(), vm.heap)));
        };

        let mut input = DropGuard::new(source, vm);
        let (source, vm) = input.as_parts_mut();

        // Synchronous path
        if let Some(value) = Self::try_init_sync(vm, source)? {
            return Ok(CallResult::Value(value));
        }

        // Suspendable path
        // Build a temporary set before converting it to a frozenset.
        let (source, vm) = input.into_parts();
        vm.call_frozen_exact(
            FrozenFunction::FrozenSet,
            [source, Value::Builtin(Builtins::Type(Type::FrozenSet))],
        )
    }

    /// Runs synchronously in these cases. `Ok(None)` leaves the source for the fallback.
    ///
    /// - A frozenset, returned as-is.
    /// - An iterable that needs no Python execution or suspension.
    fn try_init_sync(vm: &mut VM<'_>, source: &mut Value) -> RunResult<Option<Value>> {
        if source.get_as::<Self>(vm.heap).is_some() {
            return Ok(Some(mem::replace(source, Value::Undefined)));
        }
        if source.py_type(vm).is_sync_iterable() {
            let source = mem::replace(source, Value::Undefined);
            let set = Set::from_iterable(source, vm)?;
            return Ok(Some(Value::allocate(Self::from_set(set), vm.heap)));
        }
        Ok(None)
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, FrozenSet> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.contains(item, vm).map(Some)
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::FrozenSet.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(SetIterator::from_frozen_set(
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

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        if op.is_equality() {
            Ok(op.equality_result(self.py_eq_impl(other, vm)?))
        } else {
            Ok(self
                .storage()
                .compare_operand(other, op, vm)?
                .map_or(Value::NotImplemented, Value::Bool))
        }
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        // `frozenset` and `set` compare equal by their members, regardless of
        // mutability. `frozenset == dict_keys`/`dict_items` is handled by the
        // reflected pass via the dict-view impls.
        other
            .read_heap(vm)
            .as_ref()
            .and_then(HeapReadOutput::set_storage)
            .map(|other| self.storage().eq(&other, vm))
            .transpose()
    }

    /// Hashes the frozenset by XORing the element hashes stored with its entries.
    ///
    /// XOR is commutative, so the hash is independent of insertion order — two
    /// frozensets with the same members hash equally regardless of how they were built.
    /// Like CPython, it never re-hashes a member, so no user `__hash__` runs and none can fail.
    /// Caches the computed hash on first call (frozensets are immutable).
    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let frozenset = self.get(vm.heap);
        if let Some(cached) = frozenset.cached_hash.get() {
            return Ok(Some(cached));
        }
        let hash = frozenset.storage.members_hash(vm)?;
        frozenset.cached_hash.set(Some(hash));
        Ok(Some(hash))
    }

    fn py_sub_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(result) = self.sub_value(other, vm)? else {
            return Ok(None);
        };
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_and_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(result) = self.and_value(other, vm)? else {
            return Ok(None);
        };
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_or_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(result) = self.or_value(other, vm)? else {
            return Ok(None);
        };
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_xor_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(result) = self.xor_value(other, vm)? else {
            return Ok(None);
        };
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        self.storage().repr_fmt(f, vm, heap_ids, "frozenset")
    }
}

impl HeapItem for FrozenSet {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.storage.collect_dec_ref_ids(stack);
    }
}

/// Returns temporary set storage only for operator-valid set operands.
///
/// This is stricter than `Set::from_iterable(...)`: operator forms
/// only accept CPython's set-like operands (`set`, `frozenset`, `dict_keys`,
/// and `dict_items`), while method forms accept any iterable.
fn get_storage_from_set_operand(value: &Value, vm: &mut VM<'_>) -> RunResult<Option<SetStorage>> {
    match value.read_heap(vm) {
        Some(HeapReadOutput::DictKeysView(view)) => view.to_set(vm).map(|set| Some(set.0)),
        Some(HeapReadOutput::DictItemsView(view)) => view.to_set(vm).map(|set| Some(set.0)),
        Some(other) => other.set_storage().map(|storage| storage.copy(vm)).transpose(),
        None => Ok(None),
    }
}

// Custom serde implementations for SetStorage, Set, and FrozenSet.
// Only serialize entries; rebuild the indices hash table on deserialize.

impl serde::Serialize for SetStorage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.table.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for SetStorage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            table: PyHashTable::deserialize(deserializer)?,
        })
    }
}

impl serde::Serialize for Set {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Set {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(SetStorage::deserialize(deserializer)?))
    }
}

impl serde::Serialize for FrozenSet {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Skip `cached_hash` — it's recomputable from the entries and we
        // don't want to lock the snapshot format to the current hash function.
        self.storage.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for FrozenSet {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::wrap(SetStorage::deserialize(deserializer)?))
    }
}

/// Set-like source retained by a set iterator.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum SetIteratorSource {
    Set(HeapId),
    FrozenSet(HeapId),
}

/// Iterator over set or frozen-set storage.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct SetIterator {
    source: SetIteratorSource,
    /// Position and the size guard.
    ///
    /// `setiterobject` has no `di->len` counterpart, so
    /// [`TableSource::changed_keys_error`] is `None` for a set and a
    /// renumbering mid-walk ends the walk instead of raising.
    #[serde(flatten)]
    cursor: TableCursor,
}

impl SetIterator {
    /// Allocates an iterator retaining a mutable set.
    fn from_set(id: HeapId, expected_len: usize, vm: &mut VM<'_>) -> Value {
        Self::allocate(SetIteratorSource::Set(id), expected_len, vm)
    }

    /// Allocates an iterator retaining a frozen set.
    fn from_frozen_set(id: HeapId, expected_len: usize, vm: &mut VM<'_>) -> Value {
        Self::allocate(SetIteratorSource::FrozenSet(id), expected_len, vm)
    }

    /// Returns the retained set-like source id for GC tracing.
    pub(crate) fn source_id(&self) -> HeapId {
        match self.source {
            SetIteratorSource::Set(id) | SetIteratorSource::FrozenSet(id) => id,
        }
    }

    /// Returns the captured number of values not yet yielded.
    pub(crate) fn size_hint(&self) -> usize {
        self.cursor.size_hint()
    }

    /// Allocates an iterator and retains its source.
    fn allocate(source: SetIteratorSource, expected_len: usize, vm: &mut VM<'_>) -> Value {
        let source_id = match source {
            SetIteratorSource::Set(id) | SetIteratorSource::FrozenSet(id) => id,
        };
        let iterator = Value::allocate(
            Self {
                source,
                cursor: TableCursor::new(expected_len),
            },
            vm.heap,
        );
        vm.heap.inc_ref(source_id);
        iterator
    }
}

impl HeapItem for SetIterator {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        stack.push(self.source_id());
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, SetIterator> {
    fn py_length_hint(&self, vm: &VM<'h>) -> usize {
        self.get(vm.heap).size_hint()
    }

    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::SetIterator.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        // The cursor lives in this heap entry and the table in another, so a
        // copy is stepped under the storage borrow and stored back after. A
        // frozen set cannot change size, so its length check is a no-op
        // rather than a special case.
        let (cursor, value) = {
            let storage = match vm.heap.get(self.get(vm.heap).source_id()) {
                HeapData::Set(set) => set.storage(),
                HeapData::FrozenSet(set) => set.storage(),
                _ => unreachable!("set iterator must retain set-like storage"),
            };
            let mut cursor = self.get(vm.heap).cursor.clone();
            let entry = storage.table.step(&mut cursor);
            (
                cursor,
                entry.map(|entry| entry.map(|entry| entry.value.clone_with_heap(vm.heap))),
            )
        };
        // Stored back on an error too: the error is sticky, as in CPython.
        self.get_mut(vm.heap).cursor = cursor;
        value.map(|item| item.map(CallResult::Value))
    }
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, Set> {
    /// Copies a set, re-inserting each copied item so it hashes into its own slot.
    #[inline(never)]
    fn py_deep_copy(&self, source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let copy_id = vm.heap.allocate(HeapData::Set(Set::new()));
        let mut guard = DropGuard::new(Value::Ref(copy_id), vm);
        let (copy, vm) = guard.as_parts_mut();
        memo.insert(source, copy, vm)?;
        // CPython reduces a set through `list(x)`, snapshotting its members before
        // any of them is copied, so a hook that mutates the source mid-walk cannot
        // disturb the copy. Taking the same snapshot keeps that behaviour — and
        // keeps the walk off an index into a container Python can resize.
        let len = self.get(vm.heap).len();
        // `clone_items` preflights the snapshot; the destination set holds the
        // same number of slots again, and the walk works off the snapshot so
        // that width is fixed here. Checked at 2× for the pair, as `py_iadd`
        // checks a clone plus the growth it feeds.
        vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
        let mut members = DropGuard::new(Vec::with_capacity(len), vm);
        let (snapshot, vm) = members.as_parts_mut();
        self.get(vm.heap).storage().clone_members_into(snapshot, vm.heap)?;
        for index in 0..len {
            let (members, vm) = members.as_parts_mut();
            vm.heap.tracker().check_time_every(index)?;
            let copied = deep_copy(&members[index], memo, vm)?;
            let HeapReadOutput::Set(dest) = vm.heap.read(copy_id) else {
                unreachable!("copy was allocated as a set")
            };
            dest.add(copied, vm)?;
        }
        let (members, vm) = members.into_parts();
        members.drop_with(vm);
        let (copy, _) = guard.into_parts();
        Ok(copy)
    }
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, FrozenSet> {
    /// Copies a frozenset, building its members before the copy exists.
    ///
    /// A hashable member can point back at the frozenset, so a cycle is
    /// possible, but CPython reduces one through `_reconstruct`, which copies
    /// the members before it memoises and so rebuilds a second frozenset for
    /// the back-reference. Memoising an empty shell here would diverge.
    #[inline(never)]
    fn py_deep_copy(&self, _source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let len = self.get(vm.heap).len();
        vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
        let members = Vec::with_capacity(len);
        defer_drop_mut!(members, vm);
        self.get(vm.heap).storage().clone_members_into(members, vm.heap)?;
        let mut guard = DropGuard::new(Set::new(), vm);
        for (index, member) in members.iter().enumerate() {
            let (built, vm) = guard.as_parts_mut();
            vm.heap.tracker().check_time_every(index)?;
            let copied = deep_copy(member, memo, vm)?;
            built.add(copied, vm)?;
        }
        let (built, vm) = guard.into_parts();
        Ok(Value::allocate(FrozenSet::from_set(built), vm.heap))
    }
}

pub(crate) struct PyFrozenSetImpl;

#[pyattrs(pytrait_adapters(__iter__))]
impl<'heap> PyAttrs<'heap> for PyFrozenSetImpl {
    type Receiver = HeapObjectRead<'heap, FrozenSet>;

    #[pymethod(DunderContains)]
    fn __contains__<'h>(
        this: &mut HeapObjectRead<'h, FrozenSet>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let value = args.get_one_arg("frozenset.__contains__", vm.heap)?;
        defer_drop!(value, vm);
        Ok(Value::Bool(this.contains(value, vm)?))
    }

    #[pymethod(Copy)]
    fn copy<'h>(this: &mut HeapObjectRead<'h, FrozenSet>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("frozenset.copy", vm.heap)?;
        Ok(this.clone_value(vm.heap))
    }

    #[pymethod(Union)]
    fn union<'h>(this: &mut HeapObjectRead<'h, FrozenSet>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let others = args.into_pos_only("frozenset.union", vm.heap)?;
        this.set_algebra(others, SetAlgebra::Union, vm)
    }

    #[pymethod(Intersection)]
    fn intersection<'h>(
        this: &mut HeapObjectRead<'h, FrozenSet>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let others = args.into_pos_only("frozenset.intersection", vm.heap)?;
        this.set_algebra(others, SetAlgebra::Intersection, vm)
    }

    #[pymethod(Difference)]
    fn difference<'h>(this: &mut HeapObjectRead<'h, FrozenSet>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let others = args.into_pos_only("frozenset.difference", vm.heap)?;
        this.set_algebra(others, SetAlgebra::Difference, vm)
    }

    #[pymethod(SymmetricDifference)]
    fn symmetric_difference<'h>(
        this: &mut HeapObjectRead<'h, FrozenSet>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let other = args.get_one_arg("frozenset.symmetric_difference", vm.heap)?;
        this.set_algebra(ArgPosIter::One(other), SetAlgebra::SymmetricDifference, vm)
    }

    #[pymethod(Issubset)]
    fn issubset<'h>(this: &mut HeapObjectRead<'h, FrozenSet>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("frozenset.issubset", vm.heap)?;
        defer_drop!(other, vm);
        Ok(Value::Bool(this.storage().comparison_op(
            other,
            SetComparison::Subset,
            vm,
        )?))
    }

    #[pymethod(Issuperset)]
    fn issuperset<'h>(this: &mut HeapObjectRead<'h, FrozenSet>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("frozenset.issuperset", vm.heap)?;
        defer_drop!(other, vm);
        Ok(Value::Bool(this.storage().comparison_op(
            other,
            SetComparison::Superset,
            vm,
        )?))
    }

    #[pymethod(Isdisjoint)]
    fn isdisjoint<'h>(this: &mut HeapObjectRead<'h, FrozenSet>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("frozenset.isdisjoint", vm.heap)?;
        defer_drop!(other, vm);
        Ok(Value::Bool(this.storage().comparison_op(
            other,
            SetComparison::Disjoint,
            vm,
        )?))
    }
}

pub(crate) struct PySetImpl;

#[pyattrs(pytrait_adapters(__iter__))]
impl<'heap> PyAttrs<'heap> for PySetImpl {
    type Receiver = HeapObjectRead<'heap, Set>;

    #[pymethod(DunderContains)]
    fn __contains__<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("set.__contains__", vm.heap)?;
        defer_drop!(value, vm);
        Ok(Value::Bool(this.contains(value, vm)?))
    }

    #[pymethod(Add)]
    fn add<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("set.add", vm.heap)?;
        this.add(value, vm)?;
        Ok(Value::None)
    }

    #[pymethod(Remove)]
    fn remove<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("set.remove", vm.heap)?;
        defer_drop!(value, vm);
        this.remove(value, vm)?;
        Ok(Value::None)
    }

    #[pymethod(Discard)]
    fn discard<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("set.discard", vm.heap)?;
        defer_drop!(value, vm);
        this.discard(value, vm)?;
        Ok(Value::None)
    }

    #[pymethod(Pop)]
    fn pop<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("set.pop", vm.heap)?;
        this.pop(vm)
    }

    #[pymethod(Clear)]
    fn clear<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("set.clear", vm.heap)?;
        this.clear(vm);
        Ok(Value::None)
    }

    #[pymethod(Copy)]
    fn copy<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("set.copy", vm.heap)?;
        let copy = this.copy(vm)?;
        let heap_id = vm.heap.allocate(HeapData::Set(copy));
        Ok(Value::Ref(heap_id))
    }

    #[pymethod(Update)]
    fn update<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let others = args.into_pos_only("set.update", vm.heap)?;
        defer_drop_mut!(others, vm);
        for other in others.by_ref() {
            this.hr_update(other, vm)?;
        }
        Ok(Value::None)
    }

    #[pymethod(Union)]
    fn union<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let others = args.into_pos_only("set.union", vm.heap)?;
        this.set_algebra(others, SetAlgebra::Union, vm)
    }

    #[pymethod(Intersection)]
    fn intersection<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let others = args.into_pos_only("set.intersection", vm.heap)?;
        this.set_algebra(others, SetAlgebra::Intersection, vm)
    }

    #[pymethod(Difference)]
    fn difference<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let others = args.into_pos_only("set.difference", vm.heap)?;
        this.set_algebra(others, SetAlgebra::Difference, vm)
    }

    #[pymethod(SymmetricDifference)]
    fn symmetric_difference<'h>(
        this: &mut HeapObjectRead<'h, Set>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let other = args.get_one_arg("set.symmetric_difference", vm.heap)?;
        this.set_algebra(ArgPosIter::One(other), SetAlgebra::SymmetricDifference, vm)
    }

    #[pymethod(Issubset)]
    fn issubset<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("set.issubset", vm.heap)?;
        defer_drop!(other, vm);
        Ok(Value::Bool(this.storage().comparison_op(
            other,
            SetComparison::Subset,
            vm,
        )?))
    }

    #[pymethod(Issuperset)]
    fn issuperset<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("set.issuperset", vm.heap)?;
        defer_drop!(other, vm);
        Ok(Value::Bool(this.storage().comparison_op(
            other,
            SetComparison::Superset,
            vm,
        )?))
    }

    #[pymethod(Isdisjoint)]
    fn isdisjoint<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("set.isdisjoint", vm.heap)?;
        defer_drop!(other, vm);
        Ok(Value::Bool(this.storage().comparison_op(
            other,
            SetComparison::Disjoint,
            vm,
        )?))
    }

    /// Removes all elements found in each positional iterable.
    #[pymethod(DifferenceUpdate)]
    fn difference_update<'h>(this: &mut HeapObjectRead<'h, Set>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let others = args.into_pos_only("set.difference_update", vm.heap)?;
        defer_drop_mut!(others, vm);
        for other in others {
            this.difference_update_one(other, vm)?;
        }
        Ok(Value::None)
    }

    /// Keeps only elements found in every positional iterable.
    #[pymethod(IntersectionUpdate)]
    fn intersection_update<'h>(
        this: &mut HeapObjectRead<'h, Set>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let others = args.into_pos_only("set.intersection_update", vm.heap)?;
        defer_drop_mut!(others, vm);
        // With no operands there is nothing to intersect, so skip copying the receiver.
        if others.len() == 0 {
            return Ok(Value::None);
        }
        let result = this.storage().copy(vm)?;
        let mut result_guard = DropGuard::new(result, vm);
        for (index, other) in others.enumerate() {
            // A later occurrence of the receiver can supply an equal but distinct object.
            if index == 0 && other.ref_id() == Some(this.id()) {
                other.drop_with(result_guard.ctx());
                continue;
            }
            let result = {
                let (running, vm) = result_guard.as_parts();
                vm.heap
                    .protect(running)
                    .algebra_from_value(other, SetAlgebra::Intersection, vm)?
            };
            let (running, vm) = result_guard.as_parts_mut();
            let old = mem::replace(running, result);
            old.drop_with(vm);
        }
        let (result, vm) = result_guard.into_parts();
        let old = mem::replace(&mut this.get_mut(vm.heap).0, result);
        old.drop_with(vm);
        Ok(Value::None)
    }

    /// Toggles elements found in the positional iterable.
    #[pymethod(SymmetricDifferenceUpdate)]
    fn symmetric_difference_update<'h>(
        this: &mut HeapObjectRead<'h, Set>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let other = args
            .reject_kwargs("set.symmetric_difference_update", vm.heap)?
            .get_one_arg("set.symmetric_difference_update", vm.heap)?;
        this.symmetric_difference_update_one(other, vm)?;
        Ok(Value::None)
    }
}
