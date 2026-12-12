//! Implementation of the sorted() builtin function.

use crate::{
    args::{ArgValues, KwargsValues},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{DropGuard, DropWithContext, HeapData, HeapReadOutput, HeapReader},
    intern::StaticStrings,
    resource_checks::check_estimated_size,
    sorting::parse_and_sort,
    types::{
        Dict, List,
        iter::{CollectionResult, collect_then},
        sequence::SequenceItems,
    },
    value::{VALUE_SIZE, Value},
};

fn clone_items_with_checks(
    items: SequenceItems<'_>,
    heap: &HeapReader<'_>,
) -> Result<Vec<Value>, Box<(Vec<Value>, RunError)>> {
    let len = items.len();
    if let Err(e) = check_estimated_size(len.saturating_mul(VALUE_SIZE), heap.tracker()) {
        return Err(Box::new((Vec::new(), e.into())));
    }
    let mut cloned = Vec::with_capacity(len);
    if let Err(err) = items.extend_cloned(&mut cloned, heap) {
        return Err(Box::new((cloned, err)));
    }
    Ok(cloned)
}

/// Implementation of the sorted() builtin function.
///
/// Returns a new sorted list from the items in an iterable. CPython's
/// `sorted(iterable, /, *, key=None, reverse=False)` is implemented by
/// converting the iterable to a list and delegating to `list.sort`, so
/// the kwargs and any kwarg-related errors are owned by `sort`. We mirror
/// that by extracting the iterable positionally and handing the rest off
/// to [`parse_and_sort`] — the same entry point `list.sort` uses — so
/// unknown-kwarg errors uniformly read `sort() got an unexpected keyword
/// argument 'X'` without any wording overrides.
pub fn builtin_sorted(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let (mut pos_iter, kwargs) = args.into_parts();
    let pos_count = pos_iter.len();
    if pos_count != 1 {
        pos_iter.drop_with(vm);
        kwargs.drop_with(vm);
        return Err(ExcType::type_error_expected_exact("sorted", 1, pos_count));
    }
    let iterable = pos_iter.next().expect("checked pos_count == 1");

    let items = if let Some(items) = SequenceItems::from_value(&iterable, vm.heap) {
        let res = clone_items_with_checks(items, vm.heap);
        iterable.drop_with(vm);
        match res {
            Ok(items) => items,
            Err(boxed) => {
                let (partial, err) = *boxed;
                partial.drop_with(vm);
                kwargs.drop_with(vm);
                return Err(err);
            }
        }
    } else {
        // Iteration can suspend. Keep the keyword arguments in the continuation.
        defer_drop!(iterable, vm);
        let kwargs = Dict::from_pairs(kwargs.into_iter().collect(), vm)?;
        let context = Value::Ref(vm.heap.allocate(HeapData::Dict(kwargs)));
        return collect_then(
            iterable.clone_with_heap(vm),
            CollectionResult::Sorted,
            context,
            None,
            vm,
        );
    };
    let mut items_guard = DropGuard::new(items, vm);
    let (items, vm) = items_guard.as_parts_mut();

    let sort_args = if kwargs.is_empty() {
        ArgValues::Empty
    } else {
        ArgValues::Kwargs(kwargs)
    };
    parse_and_sort(items, sort_args, vm)?;

    let (items, vm) = items_guard.into_parts();
    let heap_id = vm.heap.allocate(HeapData::List(List::new(items)));
    Ok(CallResult::Value(Value::Ref(heap_id)))
}

/// Sorts the newly collected list in place; no second collection is needed.
pub(crate) fn finish_sorted(items: Value, kwargs: Value, vm: &mut VM<'_>) -> RunResult<Value> {
    defer_drop!(items, vm);
    defer_drop!(kwargs, vm);
    let Some(HeapReadOutput::Dict(dict)) = kwargs.read_heap(vm) else {
        unreachable!("sorted context is a keyword dictionary")
    };
    let pairs = dict.clone_all_pairs(vm)?;
    let args = ArgValues::Kwargs(KwargsValues::Pairs(pairs));
    vm.call_attr(
        items.clone_with_heap(vm.heap),
        vm.interns.intern_static(StaticStrings::Sort),
        args,
    )?
    .require_synchronous(vm)?
    .drop_with(vm);
    Ok(items.clone_with_heap(vm))
}
