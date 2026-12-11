//! The `_operator` module, reduced to `_compare_digest`, which the vendored `hmac` re-exports as
//! `compare_digest`, and the `__doc__` the vendored `operator` imports. CPython's other `_operator`
//! functions are absent, so `operator` keeps its Python definitions (see `limitations/modules.md`).

use monty_types::ResourceTracker;
use subtle::{Choice, ConstantTimeEq};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    intern::StaticStrings,
    modules::ModuleFunctions,
    resource_checks::check_ascii,
    types::Module,
    value::Value,
};

/// The module's functions.
#[monty_macros::explicit_discriminants(checksum = 0x510b_8e76_c1f0_dea2)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
pub(crate) enum OperatorFunctions {
    #[strum(serialize = "_compare_digest")]
    CompareDigest = 0,
}

/// Creates the `_operator` module.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::UnderOperator, vm.interns);
    // `operator` imports this as its own docstring.
    module.set_attr(
        StaticStrings::DunderDoc,
        Value::InternString(vm.interns.intern_static(StaticStrings::UnderOperatorDoc)),
        vm,
    );
    module.set_attr(
        StaticStrings::UnderCompareDigest,
        Value::ModuleFunction(ModuleFunctions::Operator(OperatorFunctions::CompareDigest)),
        vm,
    );
    module
}

/// Dispatches a call to one of the module's functions.
pub(super) fn call(vm: &mut VM<'_>, function: OperatorFunctions, args: ArgValues) -> RunResult<Value> {
    match function {
        OperatorFunctions::CompareDigest => compare_digest(vm, args),
    }
}

/// `_compare_digest(a, b, /)`.
#[derive(FromArgs)]
#[from_args(name = "_compare_digest", style = unpack, kwarg_error_name = "_operator._compare_digest")]
struct CompareDigestArgs {
    #[from_args(pos_only)]
    a: Value,
    #[from_args(pos_only)]
    b: Value,
}

/// `_operator._compare_digest(a, b)`: compares two ASCII strings or two bytes objects in time that
/// depends on the length of `b` but not on where the contents differ, raising CPython's errors.
fn compare_digest(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let CompareDigestArgs { a, b } = CompareDigestArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    let equal = if let (Some(a), Some(b)) = (a.as_str(vm), b.as_str(vm)) {
        let tracker = vm.heap.tracker();
        let is_ascii = |text: &str| check_ascii(text.as_bytes(), || tracker.check_time());
        if is_ascii(a)? && is_ascii(b)? {
            timing_safe_eq(a.as_bytes(), b.as_bytes(), vm.heap.tracker())
        } else {
            Err(ExcType::type_error(
                "comparing strings with non-ASCII characters is not supported",
            ))
        }
    } else if a.as_bytes(vm).is_none() && b.as_bytes(vm).is_none() {
        // CPython's typo "types(s)" is part of the message.
        Err(ExcType::type_error(format!(
            "unsupported operand types(s) or combination of types: '{}' and '{}'",
            a.py_type_name(vm),
            b.py_type_name(vm)
        )))
    } else {
        timing_safe_eq(a.try_as_bytes(vm)?, b.try_as_bytes(vm)?, vm.heap.tracker())
    };
    equal.map(Value::Bool)
}

/// Bytes compared between `check_time()` polls.
const POLL_CHUNK: usize = 64 * 1024;

/// CPython's `_tscmp`: when the lengths differ, compares `b` with itself so the work still follows
/// `b`'s length, and the result is false.
///
/// Each chunk uses `subtle`'s constant-time comparison, and the results combine without
/// short-circuiting. Polls the time limit every [`POLL_CHUNK`] bytes, which depends only on `b`'s length.
fn timing_safe_eq(a: &[u8], b: &[u8], tracker: &ResourceTracker) -> RunResult<bool> {
    let left = if a.len() == b.len() { a } else { b };
    let mut equal = Choice::from(u8::from(a.len() == b.len()));
    for (i, (left, right)) in left.chunks(POLL_CHUNK).zip(b.chunks(POLL_CHUNK)).enumerate() {
        if i > 0 {
            tracker.check_time()?;
        }
        equal &= left.ct_eq(right);
    }
    Ok(bool::from(equal))
}
