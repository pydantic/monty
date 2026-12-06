//! Suspendable length and truth testing, with native validation after user calls return.

use num_traits::Signed;

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{HeapObjectRead, HeapReadOutput},
    modules::ModuleFunctions,
    types::{
        PyTrait,
        instance::{Instance, class_defines, class_dunder, validate_int_result},
    },
    value::Value,
};

/// Keeps length coercion and validation live across either user protocol call.
pub(crate) const LEN_SOURCE: &str = r"
def __monty_len(obj, get_len, index, validate):
    return validate(index(get_len(obj)))
";

/// Applies a second protocol step after the first one returns, possibly after suspension.
pub(crate) const CALL_AND_VALIDATE_SOURCE: &str = r"
def __monty_call_and_validate(obj, get_value, validate):
    return validate(get_value(obj))
";

/// Supplies the owner of a protocol method when validating its result.
pub(crate) const CALL_AND_VALIDATE_WITH_RECEIVER_SOURCE: &str = r"
def __monty_call_and_validate_with_receiver(obj, get_value, validate):
    return validate(get_value(obj), obj)
";

/// Negates an arbitrary comparison result only after its truth test completes.
pub(crate) const NOT_SOURCE: &str = r"
def __monty_not(value, truth):
    return not truth(value)
";

impl<'h> HeapObjectRead<'h, Instance> {
    /// Calls and validates `__index__` without narrowing its magnitude.
    pub(crate) fn call_index(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        self.call_and_validate(FrozenFunctions::GetIndex, FrozenFunctions::ValidateIndex, vm)
    }

    /// Calls and validates `__len__` using a resumable internal frame.
    pub(crate) fn call_len(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        vm.call_frozen_exact(
            FrozenFunction::Len,
            [
                self.clone_value(vm.heap),
                helper(FrozenFunctions::GetLen),
                helper(FrozenFunctions::Index),
                helper(FrozenFunctions::ValidateLength),
            ],
        )
    }

    /// Selects `__bool__`, then `__len__`, then default truth without testing a hook twice.
    pub(crate) fn call_bool(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let class = self.get(vm.heap).class();
        let hooks = if class_defines(class, "__bool__", vm) {
            Some((FrozenFunctions::GetBool, FrozenFunctions::ValidateBool))
        } else if class_defines(class, "__len__", vm) {
            Some((FrozenFunctions::Len, FrozenFunctions::Bool))
        } else {
            None
        };
        if let Some((get, validate)) = hooks {
            self.call_and_validate(get, validate, vm)
        } else {
            Ok(CallResult::Value(Value::Bool(true)))
        }
    }

    /// Keeps the validation step live across suspension in the getter.
    fn call_and_validate(
        &self,
        get: FrozenFunctions,
        validate: FrozenFunctions,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        let function = if validate == FrozenFunctions::Bool {
            FrozenFunction::CallAndValidate
        } else {
            FrozenFunction::CallAndValidateWithReceiver
        };
        vm.call_frozen_exact(function, [self.clone_value(vm.heap), helper(get), helper(validate)])
    }
}

/// Consumes a comparison result and negates its possibly suspendable truth test.
pub(crate) fn call_not(value: Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
    if let Value::Bool(value) = value {
        Ok(CallResult::Value(Value::Bool(!value)))
    } else {
        vm.call_frozen_exact(FrozenFunction::Not, [value, helper(FrozenFunctions::Bool)])
    }
}

/// Dispatches the private protocol and validation helpers captured by frozen frames.
pub(crate) fn call_helper(function: FrozenFunctions, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    if matches!(function, FrozenFunctions::ValidateBool | FrozenFunctions::ValidateIndex) {
        return validate_hook_result(function, args, vm).map(CallResult::Value);
    }
    let value = args.get_one_arg("truth protocol", vm.heap)?;
    defer_drop!(value, vm);
    match function {
        FrozenFunctions::Bool => value.py_bool(vm),
        FrozenFunctions::Len => value.py_len(vm),
        FrozenFunctions::Index => value.py_index(vm),
        FrozenFunctions::GetBool | FrozenFunctions::GetLen | FrozenFunctions::GetIndex => {
            let Some(HeapReadOutput::Instance(instance)) = value.read_heap(vm) else {
                unreachable!("only user instances need protocol wrappers")
            };
            let dunder = match function {
                FrozenFunctions::GetBool => {
                    if matches!(
                        class_dunder(instance.get(vm.heap).class(), "__bool__", vm),
                        Some(Value::None)
                    ) {
                        return Err(ExcType::type_error_not_boolean(&value.py_type_name(vm)));
                    }
                    "__bool__"
                }
                FrozenFunctions::GetLen => "__len__",
                _ => "__index__",
            };
            instance.call_dunder(dunder, vm)?.ok_or_else(|| {
                if function == FrozenFunctions::GetLen {
                    ExcType::type_error_no_len(&value.py_type_name(vm))
                } else {
                    ExcType::type_error_not_integer(&value.py_type_name(vm))
                }
            })
        }
        FrozenFunctions::ValidateLength => {
            // Negative lengths raise ValueError even when their magnitude exceeds i64.
            if matches!(value, Value::Int(n) if *n < 0) || value.as_long_int(vm).is_some_and(Signed::is_negative) {
                Err(ExcType::value_error_negative_len())
            } else {
                value
                    .as_int_with_overflow(vm, || ExcType::overflow_index_sized_int().into())
                    .map(|n| CallResult::Value(Value::Int(n)))
            }
        }
        _ => unreachable!("not a truth protocol helper"),
    }
}

/// Validates a hook result. Older captured frames did not pass the receiver.
fn validate_hook_result(function: FrozenFunctions, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (result, receiver) = args.get_one_two_args("truth protocol", vm.heap)?;
    defer_drop!(receiver, vm);
    let owner = receiver.as_ref().map(|receiver| receiver.py_type_name(vm));
    if function == FrozenFunctions::ValidateIndex {
        validate_int_result(result, "__index__", owner.as_deref(), vm)
    } else if matches!(result, Value::Bool(_)) {
        Ok(result)
    } else {
        defer_drop!(result, vm);
        let got = result.py_type_name(vm);
        Err(if let Some(owner) = owner {
            ExcType::type_error_bad_dunder_return(owner, "__bool__", "a bool", got)
        } else {
            ExcType::type_error_non_bool_return(&got)
        })
    }
}

/// Private helpers are passed as values so user globals cannot replace them.
fn helper(function: FrozenFunctions) -> Value {
    Value::ModuleFunction(ModuleFunctions::Frozen(function))
}
