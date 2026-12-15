//! Suspendable length and truth testing, with native validation after user calls return.

use num_traits::Signed;

use crate::{
    args::ArgValues,
    builtins::BuiltinsFunctions,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{HeapObjectRead, HeapReadOutput},
    types::{
        PyTrait, Type, descriptor,
        instance::{Instance, class_defines, class_member, validate_int_result},
    },
    value::Value,
};

/// Keeps length coercion and validation live across either user protocol call.
pub(crate) const LEN_SOURCE: &str = r"
def __monty_len(obj, bind, index, validate):
    return validate(index(bind(obj, '__len__')()))
";

pub(crate) const INDEX_SOURCE: &str = r"
def __monty_index(obj, bind, validate):
    return validate(bind(obj, '__index__')(), obj)
";

/// Only lookup failures trigger fallback, not exceptions from the bound hook.
pub(crate) const BOOL_SOURCE: &str = r"
def __monty_bool(obj, bind, invoke, validate_bool, index, validate_length, attribute_error):
    try:
        method = bind(obj, '__bool__')
    except attribute_error:
        pass
    else:
        return validate_bool(invoke(method, obj), obj)
    try:
        length = bind(obj, '__len__')
    except attribute_error:
        return True
    return validate_length(index(length())) != 0
";

pub(crate) const LEN_TRUTH_SOURCE: &str = r"
def __monty_len_truth(obj, len):
    return len(obj) != 0
";

pub(crate) const NOT_SOURCE: &str = r"
def __monty_not(value):
    return not value
";

impl<'h> HeapObjectRead<'h, Instance> {
    /// Calls and validates `__index__` without narrowing its magnitude.
    pub(crate) fn call_index(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        vm.call_frozen_exact(
            FrozenFunction::Index,
            [
                self.clone_value(vm.heap),
                Value::from(FrozenFunctions::BindTruthHook),
                Value::from(FrozenFunctions::ValidateIndex),
            ],
        )
    }

    /// Calls and validates `__len__` using a resumable internal frame.
    pub(crate) fn call_len(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        vm.call_frozen_exact(
            FrozenFunction::Len,
            [
                self.clone_value(vm.heap),
                Value::from(FrozenFunctions::BindTruthHook),
                Value::from(FrozenFunctions::Index),
                Value::from(FrozenFunctions::ValidateLength),
            ],
        )
    }

    /// Uses the boolean slot if present, otherwise the ordinary length slot.
    pub(crate) fn call_bool(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let class = self.get(vm.heap).class();
        if class_defines(class, "__bool__", vm) {
            vm.call_frozen_exact(
                FrozenFunction::Bool,
                [
                    self.clone_value(vm.heap),
                    Value::from(FrozenFunctions::BindTruthHook),
                    Value::from(FrozenFunctions::InvokeBoolHook),
                    Value::from(FrozenFunctions::ValidateBool),
                    Value::from(FrozenFunctions::Index),
                    Value::from(FrozenFunctions::ValidateLength),
                    Value::from(Type::AttributeError),
                ],
            )
        } else if self.get(vm.heap).native_type(vm.heap) == Type::Int {
            // Inherited int.__bool__ takes precedence over a subclass's __len__.
            self.native_view(vm).py_bool(vm)
        } else if class_defines(class, "__len__", vm) {
            vm.call_frozen_exact(
                FrozenFunction::LenTruth,
                [self.clone_value(vm.heap), Value::from(BuiltinsFunctions::Len)],
            )
        } else {
            self.native_view(vm).py_bool(vm)
        }
    }
}

/// Consumes a comparison result and negates its possibly suspendable truth test.
pub(crate) fn call_not(value: Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
    if let Value::Bool(value) = value {
        Ok(CallResult::Value(Value::Bool(!value)))
    } else {
        vm.call_frozen_exact(FrozenFunction::Not, [value])
    }
}

/// Dispatches the private protocol and validation helpers captured by frozen frames.
pub(crate) fn call_helper(function: FrozenFunctions, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    match function {
        FrozenFunctions::BindTruthHook => bind_hook(args, vm),
        FrozenFunctions::InvokeBoolHook => {
            let (method, receiver) = args.get_two_args("invoke __bool__", vm.heap)?;
            defer_drop!(receiver, vm);
            defer_drop!(method, vm);
            if matches!(method, Value::None) {
                Err(ExcType::type_error_not_boolean(&receiver.py_type_name(vm)))
            } else {
                vm.call_function(method, ArgValues::Empty)
            }
        }
        FrozenFunctions::ValidateBool | FrozenFunctions::ValidateIndex => {
            validate_hook_result(function, args, vm).map(CallResult::Value)
        }
        FrozenFunctions::Index | FrozenFunctions::ValidateLength => {
            let value = args.get_one_arg("length conversion", vm.heap)?;
            defer_drop!(value, vm);
            if function == FrozenFunctions::Index {
                value.py_index(vm)
            } else if matches!(value, Value::Int(n) if *n < 0) || value.as_long_int(vm).is_some_and(Signed::is_negative)
            {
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

/// Binds a class-only protocol method without invoking it.
fn bind_hook(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let (receiver, name) = args.get_two_args("bind truth hook", vm.heap)?;
    defer_drop!(receiver, vm);
    defer_drop!(name, vm);
    let Some(HeapReadOutput::Instance(instance)) = receiver.read_heap(vm) else {
        unreachable!("only user instances need protocol wrappers")
    };
    let class = instance.get(vm.heap).class();
    let name = name.as_str(vm).expect("hook names are strings");
    let member =
        class_member(class, name, vm).ok_or_else(|| ExcType::attribute_error(receiver.py_type_name(vm), name))?;
    defer_drop!(member, vm);
    descriptor::get(member, Some(instance.id()), class, vm)
}

/// Checks the completed hook result without re-entering its protocol.
fn validate_hook_result(function: FrozenFunctions, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (result, receiver) = args.get_two_args("truth protocol", vm.heap)?;
    defer_drop!(receiver, vm);
    if function == FrozenFunctions::ValidateIndex {
        let owner = receiver.py_type_name(vm);
        validate_int_result(result, "__index__", &owner, vm)
    } else if matches!(result, Value::Bool(_)) {
        Ok(result)
    } else {
        defer_drop!(result, vm);
        Err(ExcType::type_error_bad_dunder_return(
            receiver.py_type_name(vm),
            "__bool__",
            "a bool",
            result.py_type_name(vm),
        ))
    }
}
