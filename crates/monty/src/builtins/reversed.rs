//! Implementation of the reversed() builtin function.

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::HeapData,
    types::{List, Range, RangeIterator, iter::collect_owned_iterable},
    value::Value,
};

/// Argument shape for `reversed(sequence, /)` — positional-only, so
/// `style = unpack` gives CPython's exact-arity wording
/// (`reversed expected 1 argument, got 2`) and the blanket
/// `reversed() takes no keyword arguments` rejection.
#[derive(FromArgs)]
#[from_args(name = "reversed", style = unpack)]
struct ReversedArgs {
    #[from_args(pos_only)]
    sequence: Value,
}

/// Implementation of the reversed() builtin function.
///
/// Returns a lazy `range_iterator` for `range` objects (matching CPython and avoiding
/// eager materialization of large ranges) and a reversed list for other sequences.
pub fn builtin_reversed(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReversedArgs { sequence } = ReversedArgs::from_args(args, vm)?;

    let reversed_range = sequence
        .read_as::<Range>(vm.heap)
        .map(|range| RangeIterator::allocate_reversed(range.get(vm.heap), vm));
    if let Some(result) = reversed_range {
        sequence.drop_with(vm);
        return result;
    }

    // Being iterable is not enough: CPython needs `__reversed__`, or
    // `__len__` + `__getitem__`. Check before iterating so unordered and
    // one-shot iterables are rejected rather than silently reversed.
    if !is_reversible(&sequence, vm) {
        let err = ExcType::type_error_not_reversible(&sequence.py_type_name(vm));
        sequence.drop_with(vm);
        return Err(err);
    }

    // Collect all items
    let mut items: Vec<_> = collect_owned_iterable(sequence, vm)?;

    // Reverse in place
    items.reverse();

    Ok(List::allocate(items, vm.heap))
}

/// Whether `reversed()` accepts this value, mirroring CPython's requirement of
/// `__reversed__` or `__len__` + `__getitem__`.
///
/// Deliberately a positive allowlist: a newly iterable type must opt in here
/// rather than becoming reversible by accident. Sets and iterators are excluded
/// (no ordering / one-shot), as are user instances — `__reversed__` is not
/// dispatched, see `limitations/classes.md`.
fn is_reversible(value: &Value, vm: &VM<'_>) -> bool {
    match value {
        Value::InternString(_) | Value::InlineString(_) | Value::InternBytes(_) => true,
        Value::Ref(id) => matches!(
            vm.heap.get(*id),
            HeapData::List(_)
                | HeapData::Tuple(_)
                | HeapData::NamedTuple(_)
                | HeapData::Deque(_)
                | HeapData::Str(_)
                | HeapData::Bytes(_)
                | HeapData::ByteArray(_)
                | HeapData::Range(_)
                | HeapData::Dict(_)
                | HeapData::DictKeysView(_)
                | HeapData::DictItemsView(_)
                | HeapData::DictValuesView(_)
        ),
        _ => false,
    }
}
