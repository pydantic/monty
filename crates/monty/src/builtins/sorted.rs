//! Implementation of the sorted() builtin function.

use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    builtins::Builtins,
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, DropWithContext, HeapReader},
    modules::ModuleFunctions,
    resource_checks::check_estimated_size,
    sorting::{parse_and_sort, parse_args, sort_precomputed, sort_values},
    types::{List, PyTrait, Tuple, TupleVec, Type, iter::collect_owned_iterable, sequence::SequenceItems},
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
    // A boolean reverse flag needs no Python truth hook. Leave keyword validation
    // to the normal sort binder, after the iterable has been collected.
    if iterable.py_type(vm).is_sync_iterable()
        && (kwargs.is_empty()
            || kwargs.len() == 1 && matches!(kwargs.get("reverse", vm.heap, vm.interns), Some(Value::Bool(_))))
    {
        return sorted_sync(iterable, kwargs, vm).map(CallResult::Value);
    }
    let mut fields = TupleVec::with_capacity(kwargs.len() * 2);
    for (name, value) in kwargs {
        fields.push(name);
        fields.push(value);
    }
    let keywords = Tuple::allocate(fields, vm.heap);
    vm.call_frozen_exact(
        FrozenFunction::Sorted,
        [
            iterable,
            keywords,
            Value::Builtin(Builtins::Type(Type::List)),
            Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::SortedPrepare)),
        ],
    )
}

fn sorted_sync(iterable: Value, kwargs: KwargsValues, vm: &mut VM<'_>) -> RunResult<Value> {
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
        match collect_owned_iterable(iterable, vm) {
            Ok(items) => items,
            Err(err) => {
                kwargs.drop_with(vm);
                return Err(err);
            }
        }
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
    Ok(List::allocate(items, vm.heap))
}

pub(crate) const SOURCE: &str = r"
def __monty_sorted(iterable, keywords, list_, prepare):
    return prepare(list_(iterable), keywords)
";

pub(crate) const KEYS_SOURCE: &str = r"
def __monty_sorted_keys(items, key, reverse, truth, finish):
    reverse = truth(reverse)
    keys = None if key is None else [key(item) for item in items]
    return finish(items, keys, reverse)
";

pub(crate) fn prepare(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let (items, keywords) = args.get_two_args("sorted_prepare", vm.heap)?;
    let mut items = DropGuard::new(items, vm);
    let parsed = {
        let vm = items.ctx();
        defer_drop!(keywords, vm);
        let fields = keywords
            .get_as::<Tuple>(vm.heap)
            .expect("sorted retains keyword pairs")
            .as_slice();
        let pairs = fields
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[name, value]| (name.clone_with_heap(vm), value.clone_with_heap(vm)))
            .collect();
        parse_args(ArgValues::Kwargs(KwargsValues::Pairs(pairs)), vm)?
    };
    let (key, reverse) = parsed;
    let (items, vm) = items.into_parts();
    vm.call_frozen_exact(
        FrozenFunction::SortedKeys,
        [
            items,
            key,
            reverse,
            Value::from(Type::Bool),
            Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::SortedFinish)),
        ],
    )
}

#[derive(FromArgs)]
#[from_args(name = "sorted_finish")]
struct FinishArgs {
    #[from_args(pos_only)]
    items: Value,
    #[from_args(pos_only)]
    keys: Value,
    #[from_args(pos_only)]
    reverse: bool,
}

pub(crate) fn finish(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let FinishArgs { items, keys, reverse } = FinishArgs::from_args(args, vm)?;
    let mut result = DropGuard::new(items, vm);
    {
        let (items, vm) = result.as_parts();
        defer_drop!(keys, vm);
        let items = items.read_as::<List>(vm.heap).expect("sorted retains a private list");
        let values = items.get_mut(vm.heap).take_items();
        defer_drop_mut!(values, vm);
        if let Some(keys) = keys.read_as::<List>(vm.heap) {
            let keys = keys.get_mut(vm.heap).take_items();
            defer_drop!(keys, vm);
            sort_precomputed(values, keys, reverse, vm)?;
        } else {
            sort_values(values, None, reverse, vm)?;
        }
        items.get_mut(vm.heap).restore_sorted_items(values);
    }
    Ok(result.into_inner())
}
