//! Truth tests for continuations that can call user special methods.

use num_bigint::Sign;

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    modules::ModuleFunctions,
    types::{Instance, PyTrait, instance::class_defines},
    value::Value,
};

pub(crate) const SOURCE: &str = r"
def __monty_truth(value, via_len, call, validate):
    return validate(call(value, via_len), via_len)
";

pub(crate) fn test(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let value = args.get_one_arg("truth_test", vm.heap)?;
    if let Some(instance) = value.get_as::<Instance>(vm.heap) {
        let class = instance.class();
        let via_len = if class_defines(class, "__bool__", vm) {
            Some(false)
        } else if class_defines(class, "__len__", vm) {
            Some(true)
        } else {
            None
        };
        if let Some(via_len) = via_len {
            return vm.call_frozen_exact(
                FrozenFunction::TruthTest,
                [
                    value,
                    Value::Bool(via_len),
                    Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::TruthCall)),
                    Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::TruthValidate)),
                ],
            );
        }
    }
    defer_drop!(value, vm);
    value.py_bool(vm).map(|test| CallResult::Value(Value::Bool(test)))
}

pub(crate) fn call(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let (value, via_len) = args.get_two_args("truth_call", vm.heap)?;
    defer_drop!(value, vm);
    let name = if matches!(via_len, Value::Bool(true)) {
        "__len__"
    } else {
        "__bool__"
    };
    value
        .read_as::<Instance>(vm.heap)
        .expect("truth test has an instance")
        .call_truth_slot(name, vm)
}

pub(crate) fn validate(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (value, via_len) = args.get_two_args("truth_validate", vm.heap)?;
    defer_drop!(value, vm);
    if matches!(via_len, Value::Bool(true)) {
        let index = value
            .py_index_impl(vm)?
            .ok_or_else(|| ExcType::type_error_not_integer(&value.py_type_name(vm)))?;
        defer_drop!(index, vm);
        if matches!(index, Value::Int(len) if *len < 0)
            || index.as_long_int(vm).is_some_and(|len| len.sign() == Sign::Minus)
        {
            return Err(ExcType::value_error("__len__() should return >= 0"));
        }
        let len = index.as_int_with_overflow(vm, || ExcType::overflow_index_sized_int().into())?;
        isize::try_from(len).map_err(|_| ExcType::overflow_index_sized_int())?;
        Ok(Value::Bool(len != 0))
    } else if let Value::Bool(result) = value {
        Ok(Value::Bool(*result))
    } else {
        Err(ExcType::type_error(format!(
            "__bool__ should return bool, returned {}",
            value.py_type_name(vm)
        )))
    }
}
