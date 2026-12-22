//! Argument binding for `reversed()`.

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    exception_private::RunResult,
    types::itertools::reverse,
    value::Value,
};

#[derive(FromArgs)]
#[from_args(name = "reversed", style = unpack)]
struct ReversedArgs {
    #[from_args(pos_only)]
    sequence: Value,
}

pub(crate) fn builtin_reversed(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let ReversedArgs { sequence } = ReversedArgs::from_args(args, vm)?;
    reverse::new(sequence, vm)
}
