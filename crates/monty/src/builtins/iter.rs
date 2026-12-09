//! Argument handling for `iter(object[, sentinel])`.

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    exception_private::{ExcType, ExcTypeExt, RunResult},
    types::callable_iterator::CallableIterator,
    value::Value,
};

/// Acquires an iterator or creates a callable iterator which stops at its sentinel.
pub(crate) fn builtin_iter(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    args.bind_mut(vm, |args: &mut IterArgs, vm| {
        if let Some(sentinel) = &mut args.sentinel {
            if !args.object.is_callable(vm) {
                return Err(ExcType::type_error("iter(v, w): v must be callable"));
            }
            let iter = CallableIterator::new(args.object.take(), sentinel.take());
            Ok(CallResult::Value(Value::allocate(iter, vm.heap)))
        } else {
            args.object.take().into_py_iter(vm)
        }
    })
}

/// Argument shape for `iter(object, /)` and `iter(object, sentinel, /)`.
#[derive(FromArgs)]
#[from_args(name = "iter", style = unpack)]
struct IterArgs {
    #[from_args(pos_only)]
    object: Value,
    #[from_args(pos_only, default)]
    sentinel: Option<Value>,
}
