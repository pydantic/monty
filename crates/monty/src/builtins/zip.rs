//! Suspendable construction of the lazy `zip` iterator.

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, DropWithContext},
    types::{Instance, List, PyTrait, Type, map_filter::MapFilter},
    value::Value,
};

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

pub(crate) fn builtin_zip(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let keyword_count = match &args {
        ArgValues::Kwargs(kwargs) | ArgValues::ArgsKargs { kwargs, .. } => kwargs.len(),
        _ => 0,
    };
    if keyword_count > 1 {
        args.drop_with(vm);
        return Err(ExcType::type_error_method_at_most("zip", 1, keyword_count, true));
    }
    let ZipArgs { iterables, strict } = ZipArgs::from_args(args, vm)?;
    if strict.get_as::<Instance>(vm.heap).is_some() {
        // Truth-testing strict precedes the first source's __iter__ call.
        let sources = List::allocate(iterables, vm.heap);
        return vm.call_frozen_exact(
            FrozenFunction::ZipInit,
            [
                sources,
                strict,
                Value::from(Type::Bool),
                Value::from(Type::Iterator),
                Value::from(FrozenFunctions::BuildZip),
            ],
        );
    }
    let mut iterables = DropGuard::new(iterables, vm);
    let strict = {
        let vm = iterables.ctx();
        defer_drop!(strict, vm);
        strict.py_bool_sync(vm)?
    };
    let (iterables, vm) = iterables.into_parts();
    MapFilter::new_zip(iterables, strict, vm)
}

pub(crate) const ZIP_INIT_SOURCE: &str = r"
def __monty_zip_init(sources, strict, truth, iter_, build):
    strict = truth(strict)
    return build(None, [iter_(source) for source in sources], strict)
";
