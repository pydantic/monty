//! Argument binding for the lazy `zip` iterator.

use std::mem;

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropGuard, DropWithContext},
    types::{
        PyTrait,
        itertools::{ItertoolsIter, Zip},
    },
    value::Value,
};

/// `zip(*iterables, strict=False)`: resolves every argument's iterator without
/// drawing an item, as CPython does.
pub fn builtin_zip(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let keyword_count = match &args {
        ArgValues::Kwargs(kwargs) | ArgValues::ArgsKargs { kwargs, .. } => kwargs.len(),
        _ => 0,
    };
    if keyword_count > 1 {
        args.drop_with(vm);
        return Err(ExcType::type_error_method_at_most("zip", 1, keyword_count, true));
    }
    let ZipArgs { iterables, strict } = ZipArgs::from_args(args, vm)?;
    defer_drop_mut!(iterables, vm);
    // CPython truth-tests `strict` rather than requiring a `bool`.
    defer_drop!(strict, vm);
    let strict = strict.py_bool_sync(vm)?;

    // The `Value::None` swap leaves the arguments not yet reached in the guarded
    // vec, so a non-iterable one releases them too.
    let mut guard = DropGuard::new(Vec::with_capacity(iterables.len()), vm);
    for slot in iterables.iter_mut() {
        let iterable = mem::replace(slot, Value::None);
        let (sources, vm) = guard.as_parts_mut();
        sources.push(iterable.into_py_iter(vm)?.require_synchronous(vm)?);
    }
    let (sources, vm) = guard.into_parts();
    Ok(Value::allocate(ItertoolsIter::Zip(Zip::new(sources, strict)), vm.heap))
}

/// Argument shape for `zip(*iterables, strict=False)`.
///
/// `strict` is held as a `Value` because CPython evaluates it via truthiness
/// (`py_bool_sync`), not strict-type equality, so accepting any value is correct.
#[derive(FromArgs)]
#[from_args(name = "zip")]
struct ZipArgs {
    #[from_args(varargs)]
    iterables: Vec<Value>,
    #[from_args(default = Value::Bool(false))]
    strict: Value,
}
