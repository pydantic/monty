//! Implementation of the pow() builtin function.

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::RunResult,
    value::Value,
};

/// Implementation of the pow() builtin function.
///
/// Dispatches `__pow__` / `__rpow__`, passing an optional modulus unchanged.
/// Builtin numeric types accept a modulus only for integer operands.
pub fn builtin_pow(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let PowArgs {
        base,
        exp,
        r#mod: modulus,
    } = PowArgs::from_args(args, vm)?;
    defer_drop!(base, vm);
    defer_drop!(exp, vm);
    defer_drop!(modulus, vm);
    base.py_pow(exp, Some(modulus), vm)
}

/// `pow(base, exp, mod=None)`, each positional or by keyword.
#[derive(FromArgs)]
#[from_args(name = "pow", style = c_named, at_most_total)]
struct PowArgs {
    base: Value,
    exp: Value,
    #[from_args(default = Value::None)]
    r#mod: Value,
}
