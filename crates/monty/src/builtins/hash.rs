//! Implementation of the hash() builtin function.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    types::{
        instance::{ClassHash, class_hash, instance_hash, plain_function_dunder, value_instance_class},
        key_hash::plain_hash,
    },
    value::Value,
};

/// Implementation of the hash() builtin function.
///
/// Returns the hash value of an object (if it has one).
/// Raises TypeError for unhashable types like lists and dicts.
/// A class `__hash__` runs in a frame so it can suspend; every other value hashes natively.
pub fn builtin_hash(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let value = args.get_one_arg("hash", vm.heap)?;
    let kind = value_instance_class(&value, vm).map(|class_id| class_hash(class_id, vm));
    if matches!(kind, Some(ClassHash::Member)) {
        let hash_method =
            plain_function_dunder(&value, "__hash__", vm).unwrap_or_else(|| Value::from(FrozenFunctions::CallHash));
        vm.call_frozen_exact(
            FrozenFunction::Hash,
            [value, hash_method, Value::from(FrozenFunctions::HashResult)],
        )
    } else {
        defer_drop!(value, vm);
        let hash = match (value, kind) {
            (Value::Ref(id), Some(kind)) => {
                instance_hash(*id, kind, vm)?.ok_or_else(|| ExcType::type_error_unhashable(&value.py_type_name(vm)))?
            }
            _ => plain_hash(value, vm)?,
        };
        // Python's hash() returns a signed integer; reinterpret bits for large values
        Ok(CallResult::Value(Value::Int(hash.raw().cast_signed())))
    }
}
