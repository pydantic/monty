//! Implementation of `object.__setattr__`, the hook-bypassing attribute write.

use monty_types::ExcType;

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcTypeExt, RunResult, SimpleException},
    heap::DropWithContext,
    py_value::PyValue,
    types::{PyTrait, descriptor, str::PyStr},
    value::Value,
};

/// `object.__setattr__(obj, name, value)` — writes an instance attribute
/// while honoring data descriptors and bypassing frozen-assignment checks.
///
/// The escape hatch a class that hooks attribute writes needs: its own
/// `__setattr__` has to store the value somehow, and going through `obj.x = v`
/// would call itself. Only instances of user-defined classes are accepted, as
/// CPython rejects anything whose `__setattr__` is not `object`'s.
///
/// ```python
/// object.__setattr__(point, 'x', 1)
/// ```
pub(super) fn setattr<'h>(object: &PyValue<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
    let pair = args
        .reject_kwargs("wrapper __setattr__", vm.heap)?
        .get_two_args("__setattr__", vm.heap)?;
    defer_drop!(pair, vm);
    let (name, value) = pair;
    let Some(name) = PyStr::from_value(name, vm) else {
        return Err(SimpleException::new_msg(
            ExcType::TypeError,
            format!("attribute name must be string, not '{}'", name.py_type_name(vm)),
        )
        .into());
    };

    // Only an instance has a `__dict__` to write into. Everything else gets the
    // error CPython's own `object.__setattr__` produces for a type whose
    // instances have no attribute storage.
    let PyValue::Instance(instance) = object else {
        return Err(ExcType::attribute_error_no_setattr(
            &object.py_type_name(vm),
            name.as_str(vm),
        ));
    };

    if let Some(member) = descriptor::data_member(instance.get(vm.heap).class(), name.as_str(vm), vm) {
        defer_drop!(member, vm);
        let receiver = instance.clone_value(vm.heap);
        defer_drop!(receiver, vm);
        return descriptor::mutate(member, receiver, Some(value.clone_with_heap(vm.heap)), vm);
    }

    let name = name.clone_value(vm.heap);
    // The write path itself, bypassing whatever the class would have done.
    let replaced = instance.set_attr_unchecked(name, value.clone_with_heap(vm), vm)?;
    replaced.drop_with(vm);
    Ok(CallResult::Value(Value::None))
}
