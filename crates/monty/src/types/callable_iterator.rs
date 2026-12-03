//! The `callable_iterator` produced by the two-argument `iter(callable, sentinel)`.

use std::mem;

use serde::{Deserialize, Serialize};

use crate::{
    args::{ArgValues, FromArgs},
    builtins::Builtins,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, DropWithContext, HeapId, HeapItem, HeapObjectRead},
    modules::ModuleFunctions,
    types::{PyTrait, Type, TypeRef},
    value::Value,
};

/// Calls `callable()` for each item until `sentinel == result`.
///
/// `callable` and `sentinel` are OWNED refs held directly here — not in a
/// referenced container — so `py_dec_ref_ids` and `for_each_child_id` must both
/// enumerate them or the GC will under-trace and free a live object.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CallableIterator {
    /// Invoked with no arguments to produce each item.
    callable: Value,
    /// The left operand of the equality check that ends iteration.
    sentinel: Value,
    /// Latches on exhaustion so a spent iterator never calls `callable` again.
    done: bool,
}

impl CallableIterator {
    /// Takes ownership of `callable` and `sentinel` from the caller.
    pub(crate) fn new(callable: Value, sentinel: Value) -> Self {
        Self {
            callable,
            sentinel,
            done: false,
        }
    }

    /// Invokes `on_child` for each heap id this iterator owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        if let Value::Ref(id) = &self.callable {
            on_child(*id);
        }
        if let Value::Ref(id) = &self.sentinel {
            on_child(*id);
        }
    }
}

impl HeapItem for CallableIterator {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.callable.py_dec_ref_ids(stack);
        self.sentinel.py_dec_ref_ids(stack);
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, CallableIterator> {
    fn py_is_iterator(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::CallableIterator.into()
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let this = self.get(vm.heap);
        if this.done {
            return Ok(None);
        }
        let callable = this.callable.clone_with_heap(vm);
        let sentinel = this.sentinel.clone_with_heap(vm);
        if vm.interns.legacy_iterator_mode.is_some() {
            let item = legacy_next(callable, sentinel, vm)?;
            if item.is_none() {
                self.close(vm);
            }
            return Ok(item.map(CallResult::Value));
        }
        let args = [
            self.clone_value(vm.heap),
            callable,
            sentinel,
            Value::Builtin(Builtins::Type(Type::StopIteration)),
            Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::CallableIterFinish)),
            Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::CallableIterCheck)),
        ];
        vm.call_frozen_exact(FrozenFunction::CallableIterNext, args).map(Some)
    }
}

impl<'h> HeapObjectRead<'h, CallableIterator> {
    fn close(&self, vm: &mut VM<'h>) {
        let this = self.get_mut(vm.heap);
        this.done = true;
        let refs = (
            mem::replace(&mut this.callable, Value::None),
            mem::replace(&mut this.sentinel, Value::None),
        );
        refs.drop_with(vm);
    }
}

fn legacy_next(callable: Value, sentinel: Value, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    defer_drop!(callable, vm);
    defer_drop!(sentinel, vm);
    let result = match vm.evaluate_function(callable, ArgValues::Empty) {
        Ok(result) => result,
        // CPython's `calliter_iternext` swallows `StopIteration` from the
        // callable and reports exhaustion, exactly as for a `__next__`.
        Err(e) if e.is_stop_iteration() => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut result = DropGuard::new(result, vm);
    let (result_ref, vm) = result.as_parts_mut();
    // CPython compares the sentinel on the left, observable with asymmetric equality.
    if sentinel.py_eq(result_ref, vm)? {
        // Iterator exhausted; `result` is dropped by the guard.
        Ok(None)
    } else {
        Ok(Some(result.into_inner()))
    }
}

pub(crate) const CALLABLE_ITER_NEXT_SOURCE: &str = r"
def __monty_callable_iter_next(iterator, callable_, sentinel, stop_iteration, finish, check):
    try:
        result = callable_()
    except stop_iteration:
        finish(iterator)
    else:
        return check(iterator, sentinel, result)
    raise stop_iteration
";

pub(crate) fn finish(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let iterator = args.get_one_arg("callable_iter_finish", vm.heap)?;
    defer_drop!(iterator, vm);
    close(iterator, vm);
    Ok(Value::None)
}

fn close(iterator: &Value, vm: &mut VM<'_>) {
    let iterator = iterator
        .read_as::<CallableIterator>(vm.heap)
        .expect("frame retains its callable iterator");
    iterator.close(vm);
}

#[derive(FromArgs)]
#[from_args(name = "callable_iter_check", style = unpack)]
struct CheckArgs {
    #[from_args(pos_only)]
    iterator: Value,
    #[from_args(pos_only)]
    sentinel: Value,
    #[from_args(pos_only)]
    result: Value,
}

pub(crate) fn check(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let CheckArgs {
        iterator,
        sentinel,
        result,
    } = CheckArgs::from_args(args, vm)?;
    defer_drop!(iterator, vm);
    defer_drop!(sentinel, vm);
    let mut result = DropGuard::new(result, vm);
    let (value, vm) = result.as_parts_mut();
    // The sentinel is the left operand, observable with asymmetric equality.
    if sentinel.py_eq(value, vm)? {
        close(iterator, vm);
        Err(ExcType::stop_iteration())
    } else {
        Ok(result.into_inner())
    }
}
