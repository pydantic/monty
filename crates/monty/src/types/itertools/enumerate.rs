//! The builtin `enumerate(iterable, start=0)`.

use std::mem;

use serde::{Deserialize, Serialize};

use crate::{
    bytecode::VM,
    exception_private::RunResult,
    heap::{DropGuard, HeapId, HeapReadMut},
    types::{
        Tuple,
        itertools::{ItertoolsIter, step::next_item},
    },
    value::Value,
};

/// Yields `(index, item)` pairs, counting up from `start`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Enumerate {
    /// The source iterator, already resolved by `py_iter`.
    source: Value,
    /// The index the next pair carries: an `Int`, or an owned `LongInt` ref
    /// once the count passes `i64::MAX`.
    index: Value,
}

impl Enumerate {
    /// Takes ownership of the source iterator and of `index`, which the caller
    /// has checked is an integer.
    pub(crate) fn new(source: Value, index: Value) -> Self {
        Self { source, index }
    }

    /// The source iterator and the next index, for native code that advances both itself.
    #[cfg(feature = "jit")]
    pub(crate) fn native_state(&self) -> (&Value, &Value) {
        (&self.source, &self.index)
    }

    /// Stores the index native code advanced the count to.
    #[cfg(feature = "jit")]
    pub(crate) fn set_native_index(&mut self, index: i64) {
        self.index = Value::Int(index);
    }

    /// Invokes `on_child` for each heap id this iterator owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        for value in [&self.source, &self.index] {
            if let Value::Ref(id) = value {
                on_child(*id);
            }
        }
    }

    /// Releases the refs this iterator owns (mirrors `for_each_child_id`).
    pub(crate) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.source.py_dec_ref_ids(stack);
        self.index.py_dec_ref_ids(stack);
    }
}

/// Draws one item and pairs it with the index, which advances only on success.
pub(super) fn next<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
    let ItertoolsIter::Enumerate(enumerate) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::Enumerate")
    };
    let source = enumerate.source.clone_with_heap(vm.heap);
    let Some(item) = next_item(source, vm)? else {
        return Ok(None);
    };
    let mut item_guard = DropGuard::new(item, vm);
    let vm = item_guard.ctx();
    let ItertoolsIter::Enumerate(enumerate) = iter.get_mut(vm.heap) else {
        unreachable!("dispatched on Kind::Enumerate")
    };
    let index = if let Value::Int(index) = enumerate.index
        && index < i64::MAX
    {
        enumerate.index = Value::Int(index + 1);
        Value::Int(index)
    } else {
        // Past `i64::MAX` the addition allocates a `LongInt`.
        let ItertoolsIter::Enumerate(enumerate) = iter.get(vm.heap) else {
            unreachable!("dispatched on Kind::Enumerate")
        };
        let index = enumerate.index.clone_with_heap(vm.heap);
        let mut index_guard = DropGuard::new(index, vm);
        let (index, vm) = index_guard.as_parts_mut();
        let next = index.py_add(&Value::Int(1), vm)?;
        let ItertoolsIter::Enumerate(enumerate) = iter.get_mut(vm.heap) else {
            unreachable!("dispatched on Kind::Enumerate")
        };
        mem::replace(&mut enumerate.index, next).drop_with(vm);
        index_guard.into_inner()
    };
    let (item, vm) = item_guard.into_parts();
    Ok(Some(Tuple::two([index, item], vm.heap)))
}
