//! Attribute deletion, including suspendable descriptor deleters.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{HeapData, HeapReadOutput},
    modules::dataclasses,
    types::{
        OwnedTypeRef, descriptor,
        instance::{class_dunder, class_name},
        str::PyStr,
    },
    value::Value,
};

/// Delete instance storage or dispatch its type's data-descriptor hook.
pub(crate) fn builtin_delattr(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let args = args.into_pos_only("delattr", vm.heap)?;
    defer_drop!(args, vm);
    let [object, name] = args.as_slice() else {
        return Err(ExcType::type_error_arg_count("delattr", 2, args.len()));
    };
    let Some(attr) = PyStr::from_value(name, vm).map(|s| s.resolve_interned(vm)) else {
        return Err(ExcType::type_error(format!(
            "attribute name must be string, not '{}'",
            name.py_type_name(vm)
        )));
    };
    if let Some(class) = descriptor::descriptor_class(object, vm)
        && let Some(error) = dataclasses::frozen_deletion_error(class, name, vm)
    {
        return Err(error);
    }
    if let Some(class) = descriptor::descriptor_class(object, vm)
        && let Some(member) = descriptor::data_member(class, attr.as_str(vm), vm)
    {
        defer_drop!(member, vm);
        return descriptor::mutate(member, object, None, vm);
    }
    let key = attr.clone_value(vm.heap);
    defer_drop!(key, vm);
    let removed = match object {
        Value::Ref(id) => match vm.heap.read(*id) {
            HeapReadOutput::Instance(instance) => instance.attrs_mut().pop(key, vm)?.map(|(key, value)| {
                key.drop_with(vm);
                value
            }),
            HeapReadOutput::Exception(exc) => {
                let attr_str = attr.as_str(vm);
                let shadowed = matches!(
                    exc.get(vm.heap).class(),
                    OwnedTypeRef::Class(cid) if class_dunder(cid, attr_str, vm).is_some()
                );
                if !shadowed
                    && matches!(
                        attr_str,
                        "args" | "__cause__" | "__context__" | "__suppress_context__" | "__class__"
                    )
                {
                    let msg = match attr_str {
                        "__suppress_context__" => "can't delete numeric/char attribute".to_owned(),
                        "__class__" => "can't delete __class__ attribute".to_owned(),
                        _ => format!("{attr_str} may not be deleted"),
                    };
                    return Err(deletion_error(ExcType::type_error(msg)));
                }
                exc.pop_attr(key, vm)?
            }
            HeapReadOutput::Class(class) => class.pop_attr(key, vm)?,
            _ => None,
        },
        _ => None,
    };
    if let Some(value) = removed {
        value.drop_with(vm);
        Ok(CallResult::Value(Value::None))
    } else if let Value::Ref(id) = object
        && matches!(vm.heap.get(*id), HeapData::Class(_))
    {
        Err(deletion_error(ExcType::attribute_error_type(
            &class_name(*id, vm.heap, vm.interns),
            attr.as_str(vm),
        )))
    } else {
        Err(deletion_error(ExcType::attribute_error(
            object.py_type_name(vm),
            attr.as_str(vm),
        )))
    }
}

/// Attribute deletion displays carets, unlike attribute reads with the same message.
fn deletion_error(mut error: RunError) -> RunError {
    if let RunError::Exc(raised) = &mut error {
        raised.hide_caret = false;
    }
    error
}
