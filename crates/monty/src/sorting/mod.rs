//! Shared sorting utilities for `sorted()`, `list.sort()` and other sorts over Python values.
//!
//! Sorts use [`timsort`], a port of CPython's algorithm. Most are index-based: they build a vector of indices
//! `[0, 1, 2, ...]`, sort the indices by comparing the corresponding items (or key values), then rearrange the items
//! according to the sorted indices. Short lists without a key are sorted in place.
//!
//! Lists of plain numbers or of short strings skip the port: their `<` is a total order, so any stable sort leaves them
//! in CPython's order, and Rust's is faster.
//!
//! This module provides [`sort_indices`] and [`sort_indices_by`] for the comparison step and
//! [`apply_permutation`] for the in-place rearrangement step.

mod timsort;

use std::cmp::Ordering;

use smallvec::SmallVec;
use timsort::{SortAborted, SortContext, sort_short, timsort};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::DropWithContext,
    types::{PyTrait, long_int::i64_cmp_f64},
    value::Value,
};

/// Argument shape for `list.sort(*, key=None, reverse=False)` and, by
/// extension, the kwargs accepted by the `sorted()` builtin. Both fields
/// are keyword-only (CPython rejects positional `key`/`reverse`). `key` is
/// read before evaluating the truth of `reverse`.
#[derive(FromArgs)]
#[from_args(name = "sort")]
struct ListSortArgs {
    #[from_args(kw_only, default = Value::None)]
    key: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    reverse: Value,
}

/// Parses `key`/`reverse` kwargs and sorts `items` in place. The single
/// entry point for sorting used by both `list.sort` and the `sorted()`
/// builtin — sharing here is what makes unknown-kwarg errors uniformly
/// read `sort() got an unexpected keyword argument 'X'` (matching
/// CPython, whose `sorted` delegates to `list.sort` internally).
pub fn parse_and_sort(items: &mut [Value], args: ArgValues, vm: &mut VM<'_>) -> RunResult<()> {
    let (key, reverse) = parse_args(args, vm)?;
    defer_drop!(key, vm);
    defer_drop!(reverse, vm);
    let key = (!matches!(key, Value::None)).then_some(key);
    sort_values(items, key, reverse.py_bool_sync(vm)?, vm)
}

pub(crate) fn parse_args(args: ArgValues, vm: &mut VM<'_>) -> RunResult<(Value, Value)> {
    let ListSortArgs { key, reverse } = ListSortArgs::from_args(args, vm)?;
    Ok((key, reverse))
}

/// Sorts `values` in place, ordering by `key_fn(value)` when given, else by the values themselves.
///
/// On a failed comparison the values are left partly sorted, as CPython leaves them.
pub fn sort_values(values: &mut [Value], key_fn: Option<&Value>, reverse: bool, vm: &mut VM<'_>) -> RunResult<()> {
    if let Some(f) = key_fn {
        let keys: Vec<Value> = Vec::with_capacity(values.len());
        defer_drop_mut!(keys, vm);

        // Native key functions need not dispatch any bytecode.
        for (i, item) in values.iter().enumerate() {
            vm.heap.tracker().check_time_every(i)?;
            let item = item.clone_with_heap(vm);
            keys.push(vm.evaluate_function(f, ArgValues::One(item))?);
        }
        sort_precomputed(values, keys, reverse, vm)
    } else if let Some(order) = TotalOrder::of(values, vm) {
        let vm: &VM<'_> = vm;
        with_reversal(values, reverse, |values| {
            values.sort_by(|a, b| order.cmp(a, b, vm));
            Ok(())
        })
    } else if values.len() < SHORT_SORT_LEN {
        // Short lists need no merge, so the values are sorted where they are.
        with_reversal(values, reverse, |values| {
            let mut cmp = Comparer::new(vm);
            let sorted = sort_short(values, |a, b| cmp.lt(|vm| py_lt(a, b, vm)));
            cmp.finish(sorted)
        })
    } else {
        let mut indices = identity_permutation(values.len(), vm)?;
        let result = sort_indices(&mut indices, values, reverse, vm);
        apply_permutation(values, &mut indices);
        result
    }
}

pub(crate) fn sort_precomputed(values: &mut [Value], keys: &[Value], reverse: bool, vm: &mut VM<'_>) -> RunResult<()> {
    let mut indices = identity_permutation(values.len(), vm)?;
    let result = sort_indices(&mut indices, keys, reverse, vm);
    apply_permutation(values, &mut indices);
    result
}

/// Stably sorts `indices` so that `values[indices[0]], values[indices[1]], ...` ascend under Python's `<`.
///
/// This is CPython's `list.sort`: the same algorithm making the same `<` calls, so input that is not totally
/// ordered (`NaN`, sets, comparisons that raise) ends in the same order and raises the same error.
/// `values` is typically the items themselves or their precomputed keys.
pub fn sort_indices(indices: &mut [usize], values: &[Value], reverse: bool, vm: &mut VM<'_>) -> Result<(), RunError> {
    if let Some(order) = TotalOrder::of(values, vm) {
        let vm: &VM<'_> = vm;
        with_reversal(indices, reverse, |indices| {
            indices.sort_by(|&a, &b| order.cmp(&values[a], &values[b], vm));
            Ok(())
        })
    } else {
        sort_indices_by(indices, reverse, vm, |a, b, vm| py_lt(&values[a], &values[b], vm))
    }
}

/// Stably sorts `indices` as CPython's `list.sort` would, with `lt(a, b)` standing in for `<` between the elements
/// that ids `a` and `b` name; for elements that are not plain values, such as CPython's `(key, order)` tuples.
pub fn sort_indices_by<'h>(
    indices: &mut [usize],
    reverse: bool,
    vm: &mut VM<'h>,
    lt: impl FnMut(usize, usize, &mut VM<'h>) -> RunResult<bool>,
) -> RunResult<()> {
    with_reversal(indices, reverse, |indices| {
        // drop-lint: ignore transfer sorting::Comparer<'_, '_> -- `finish` consumes the comparer after `timsort`
        let mut context = IndexSort {
            cmp: Comparer::new(vm),
            lt,
        };
        let sorted = timsort(indices, &mut context);
        context.cmp.finish(sorted)
    })
}

/// Lists shorter than this are sorted by [`sort_short`], without an index buffer.
const SHORT_SORT_LEN: usize = 64;

/// The ids `0..len` in order, the starting point of an index sort; inline for the short lists most sorts see.
fn identity_permutation(len: usize, vm: &VM<'_>) -> RunResult<SmallVec<[usize; 32]>> {
    if len > 32 {
        vm.heap
            .tracker()
            .check_allocation(len.saturating_mul(size_of::<usize>()))?;
    }
    let mut indices = SmallVec::with_capacity(len);
    indices.extend(0..len);
    Ok(indices)
}

/// Runs `sort` with `items` reversed before and after when `reverse` is set, which is how CPython sorts in reverse
/// while keeping equal elements in their original order. The second reversal happens even when the sort fails.
fn with_reversal<T>(items: &mut [T], reverse: bool, sort: impl FnOnce(&mut [T]) -> RunResult<()>) -> RunResult<()> {
    if reverse {
        items.reverse();
    }
    let result = sort(items);
    if reverse {
        items.reverse();
    }
    result
}

/// Element kinds whose `<` is a total order that runs no user code and cannot raise.
///
/// A stable sort under such an order has only one possible result, CPython's, and how many comparisons it made
/// cannot be observed, so these sorts may use Rust's faster `sort_by`.
#[derive(Clone, Copy)]
enum TotalOrder {
    /// Every element is a [`Number`] other than `NaN`.
    Numbers,
    /// Every element is a `str` of at most [`MAX_FAST_STR_LEN`] bytes.
    Strs,
}

/// Longer strings sort through [`timsort`], whose comparisons poll the clock: `sort_by` cannot stop early, and
/// comparing many references to one long string would otherwise run unbounded work past the time limit.
const MAX_FAST_STR_LEN: usize = 256;

impl TotalOrder {
    /// The total order `values` share, if any: one pass over them before a sort.
    fn of(values: &[Value], vm: &VM<'_>) -> Option<Self> {
        let first = values.first()?;
        if Number::of(first).is_some() {
            let is_ordered = |v: &Value| Number::of(v).is_some_and(|n| !n.is_nan());
            values.iter().all(is_ordered).then_some(Self::Numbers)
        } else {
            let is_short = |v: &Value| v.as_str(vm).is_some_and(|s| s.len() <= MAX_FAST_STR_LEN);
            values.iter().all(is_short).then_some(Self::Strs)
        }
    }

    /// Compares two elements of a list that [`TotalOrder::of`] accepted.
    #[expect(
        clippy::inline_always,
        reason = "runs once per comparison; inlining it measurably speeds up sorts"
    )]
    #[inline(always)]
    fn cmp(self, a: &Value, b: &Value, vm: &VM<'_>) -> Ordering {
        // The `None`s cannot happen: `of` checked every element.
        let ordering = match self {
            Self::Numbers => Number::of(a).zip(Number::of(b)).and_then(|(a, b)| a.partial_cmp(b)),
            Self::Strs => a.as_str(vm).zip(b.as_str(vm)).map(|(a, b)| a.cmp(b)),
        };
        ordering.unwrap_or(Ordering::Equal)
    }
}

/// The VM state shared by index comparisons and merge scratch growth.
struct IndexSort<'v, 'h, F> {
    cmp: Comparer<'v, 'h>,
    lt: F,
}

impl<'h, F: FnMut(usize, usize, &mut VM<'h>) -> RunResult<bool>> SortContext for IndexSort<'_, 'h, F> {
    fn lt(&mut self, a: usize, b: usize) -> Result<bool, SortAborted> {
        self.cmp.lt(|vm| (self.lt)(a, b, vm))
    }

    fn grow_scratch(&mut self, scratch: &mut Vec<usize>, len: usize) -> Result<(), SortAborted> {
        let cap = scratch.capacity();
        let target = len.max(cap.saturating_mul(2));
        let bytes = (target - cap).saturating_mul(size_of::<usize>());
        let result = self
            .cmp
            .vm
            .heap
            .tracker()
            .check_allocation(bytes)
            .map_err(Into::into)
            .and_then(|()| {
                scratch
                    .try_reserve_exact(target - scratch.len())
                    .map_err(|_| ExcType::allocation_too_large())
            });
        result.map_err(|error| self.cmp.record(error))
    }
}

/// The comparison a sort makes, Python's `<`, with the sort's time checks.
///
/// A failed comparison is kept here and the sort told only to stop, which keeps each comparison's result small.
struct Comparer<'v, 'h> {
    vm: &'v mut VM<'h>,
    /// Comparisons made so far, spacing the time checks.
    count: usize,
    error: Option<RunError>,
}

impl<'v, 'h> Comparer<'v, 'h> {
    fn new(vm: &'v mut VM<'h>) -> Self {
        Self {
            vm,
            count: 0,
            error: None,
        }
    }

    /// Answers `a < b` by running `lt`, or stops the sort with the error stashed.
    #[expect(
        clippy::inline_always,
        reason = "runs once per comparison; inlining it measurably speeds up sorts"
    )]
    #[inline(always)]
    fn lt(&mut self, lt: impl FnOnce(&mut VM<'h>) -> RunResult<bool>) -> Result<bool, SortAborted> {
        self.count += 1;
        let lt = match self.vm.heap.tracker().check_time_every(self.count) {
            Ok(()) => lt(self.vm),
            Err(e) => Err(e.into()),
        };
        lt.map_err(|error| self.record(error))
    }

    /// Saves the VM error without passing it through the sort's hot path.
    fn record(&mut self, error: RunError) -> SortAborted {
        self.error.replace(error).drop_with(self.vm);
        SortAborted
    }

    /// Turns the sort's outcome back into the error that stopped it, if any.
    fn finish(self, sorted: Result<(), SortAborted>) -> RunResult<()> {
        let Self { error, vm, .. } = self;
        match sorted {
            Ok(()) => {
                error.drop_with(vm);
                Ok(())
            }
            Err(SortAborted) => Err(error.expect("a sort abort stashes its error first")),
        }
    }
}

/// Python's `a < b`, the only comparison the sort makes.
///
/// Common scalar pairs are answered inline; other operands use reflected rich comparison.
#[expect(
    clippy::inline_always,
    reason = "runs once per comparison; inlining it measurably speeds up sorts"
)]
#[inline(always)]
pub(crate) fn py_lt(a: &Value, b: &Value, vm: &mut VM<'_>) -> RunResult<bool> {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => Ok(a < b),
        (Value::Float(a), Value::Float(b)) => Ok(a < b),
        // A `NaN` operand is unordered, so `<` is `False`.
        _ if let (Some(a), Some(b)) = (Number::of(a), Number::of(b)) => Ok(a.partial_cmp(b) == Some(Ordering::Less)),
        _ if let (Some(a), Some(b)) = (a.as_str(vm), b.as_str(vm)) => Ok(a < b),
        _ => a.py_lt_operator(b, vm),
    }
}

/// Equality as CPython's tuple comparison asks it of an element pair, identity first.
///
/// Immediate floats retain Monty's [value-derived identity](Value::is), including NaNs.
pub(crate) fn py_eq_item(a: &Value, b: &Value, vm: &mut VM<'_>) -> RunResult<bool> {
    a.py_eq(b, vm)
}

/// A number whose order needs no VM: an `int` that fits in `i64`, a `bool`, or a `float`.
#[derive(Clone, Copy)]
enum Number {
    Int(i64),
    Float(f64),
}

impl Number {
    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Int(i) => Some(Self::Int(*i)),
            Value::Bool(b) => Some(Self::Int(i64::from(*b))),
            Value::Float(f) => Some(Self::Float(*f)),
            _ => None,
        }
    }

    fn is_nan(self) -> bool {
        matches!(self, Self::Float(f) if f.is_nan())
    }

    /// Python's exact numeric order; `None` when either side is `NaN`.
    fn partial_cmp(self, other: Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Some(a.cmp(&b)),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(&b),
            (Self::Int(a), Self::Float(b)) => i64_cmp_f64(a, b),
            (Self::Float(a), Self::Int(b)) => i64_cmp_f64(b, a).map(Ordering::reverse),
        }
    }
}

/// Rearranges `items` in-place according to a permutation of indices.
///
/// After calling this, `items[i]` will hold the element that was originally at
/// `items[indices[i]]`. The algorithm chases permutation cycles and swaps
/// elements into their final positions, using O(1) extra memory beyond the
/// `indices` slice (which is mutated to track visited positions).
///
/// The helper is generic so callers can avoid allocating a second buffer when
/// reordering either raw `Value`s or compound structures that already own their
/// contents. Each element is moved at most twice (one swap = two moves), so
/// the total work is O(n) moves while preserving the target permutation.
pub fn apply_permutation<T>(items: &mut [T], indices: &mut [usize]) {
    for i in 0..items.len() {
        if indices[i] == i {
            continue;
        }
        let mut current = i;
        loop {
            let target = indices[current];
            indices[current] = current;
            if target == i {
                break;
            }
            items.swap(current, target);
            current = target;
        }
    }
}
