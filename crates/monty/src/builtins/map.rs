//! Argument binding for the lazy map iterator.

use std::mem;

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::DropWithContext,
    types::{PyTrait, map_filter::MapFilter},
    value::Value,
};

/// Binds `map(function, iterable, *iterables, strict=False)` without consuming any source.
pub fn builtin_map(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let keyword_count = match &args {
        ArgValues::Kwargs(kwargs) | ArgValues::ArgsKargs { kwargs, .. } => kwargs.len(),
        _ => 0,
    };
    if keyword_count > 1 {
        args.drop_with(vm);
        return Err(ExcType::type_error_method_at_most("map", 1, keyword_count, true));
    }
    let (strict, mut iterables) = args.bind_mut(vm, |args: &mut MapArgs, vm| {
        // CPython truth-tests strict before its positional arity check.
        let strict = args.strict.py_bool(vm)?;
        if args.args.len() < 2 {
            return Err(ExcType::type_error_map_arity());
        }
        Ok((strict, mem::take(&mut args.args)))
    })?;
    let function = iterables.remove(0);
    MapFilter::new_map(function, iterables, strict, vm)
}

/// Binds keywords before the custom positional-arity check and source acquisition.
#[derive(FromArgs)]
#[from_args(name = "map")]
struct MapArgs {
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(kw_only, default = Value::Bool(false))]
    strict: Value,
}
