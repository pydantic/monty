//! The builtin `zip(*iterables, strict=False)`.

use serde::{Deserialize, Serialize};

use crate::{
    builtins::BuiltinsFunctions,
    bytecode::{CallResult, VM},
    exception_private::RunResult,
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, HeapId, HeapObjectRead},
    py_value::PyValue,
    types::{List, Tuple, TupleVec, Type, itertools::ItertoolsIter, map_filter::length_error},
    value::Value,
};

/// Yields one tuple per round and stops at the first source that runs out.
///
/// Exhaustion is not latched, as in CPython: a later `next()` draws from the
/// sources again, starting with the first.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Zip {
    /// A private list of resolved source iterators shared with suspended frames.
    sources: Value,
    /// Whether a source running out before or after the others raises `ValueError`.
    strict: bool,
}

impl Zip {
    /// Takes ownership of the resolved source iterators.
    pub(crate) fn allocate(sources: Value, strict: bool, vm: &VM<'_>) -> Value {
        Value::allocate(ItertoolsIter::Zip(Self { sources, strict }), vm.heap)
    }

    pub(crate) fn for_each_child_id(&self, mut visit: impl FnMut(HeapId)) {
        if let Value::Ref(id) = self.sources {
            visit(id);
        }
    }

    pub(crate) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.sources.py_dec_ref_ids(stack);
    }
}

/// Choose the continuation before consuming any source so a pause never replays a partial row.
pub(super) fn next<'h>(iter: &HeapObjectRead<'h, ItertoolsIter>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
    let ItertoolsIter::Zip(zip) = iter.get(vm.heap) else {
        unreachable!()
    };
    let Some(sources) = zip.sources.read_as::<List>(vm.heap) else {
        unreachable!("zip owns a private list of source iterators")
    };
    let len = sources.get(vm.heap).len();
    if len == 0 {
        return Ok(None);
    }
    let strict = zip.strict;
    if sources
        .get(vm.heap)
        .items()
        .map(|source| PyValue::native_iterator(source, vm).is_some())
        .all(|native| native)
    {
        return zip_next_native(&sources, len, strict, vm).map(|item| item.map(CallResult::Value));
    }
    let args = [
        Value::from(FrozenFunctions::PackZip),
        zip.sources.clone_with_heap(vm),
        Value::Bool(strict),
        Value::from(BuiltinsFunctions::Next),
        Value::from(Type::StopIteration),
        Value::from(FrozenFunctions::ZipLengthError),
    ];
    vm.call_frozen_exact(FrozenFunction::ParallelNext, args).map(Some)
}

fn zip_next_native<'h>(
    sources: &HeapObjectRead<'h, List>,
    len: usize,
    strict: bool,
    vm: &mut VM<'h>,
) -> RunResult<Option<Value>> {
    let next = |index, vm: &mut VM<'h>| {
        let mut source = sources
            .get(vm.heap)
            .items()
            .map_item(index, |source| PyValue::native_iterator(source, vm))
            .expect("zip's native path checks every source");
        source.next_sync(vm)
    };
    let mut items = DropGuard::new(TupleVec::with_capacity(len), vm);
    let (row, vm) = items.as_parts_mut();
    for index in 0..len {
        if let Some(value) = next(index, vm)? {
            row.push(value);
        } else {
            if strict {
                if index > 0 {
                    return Err(length_error("zip", index, false));
                }
                for index in 1..len {
                    if let Some(value) = next(index, vm)? {
                        value.drop_with(vm);
                        return Err(length_error("zip", index, true));
                    }
                }
            }
            return Ok(None);
        }
    }
    let (items, vm) = items.into_parts();
    Ok(Some(Tuple::allocate(items, vm.heap)))
}
