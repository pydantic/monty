//! Attribute deletion, including suspendable descriptor deleters.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{HeapData, HeapReadOutput},
    modules::dataclasses,
    types::{builtin_descriptor::BuiltinDescriptor, csv::CsvObject, descriptor, instance::class_name, str::PyStr},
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
        Err(deletion_error(missing_delattr_error(object, attr.as_str(vm), vm)))
    }
}

/// Builds the AttributeError for a failed deletion.
///
/// Objects CPython treats as having a `__dict__` keep the short missing-attribute
/// wording. Everything else uses the setattr form that names the missing `__dict__`.
fn missing_delattr_error(object: &Value, attr: &str, vm: &VM<'_>) -> RunError {
    if missing_delattr_has_dict(object, vm) {
        ExcType::attribute_error(object.py_type_name(vm), attr)
    } else {
        ExcType::attribute_error_no_setattr(&object.py_type_name(vm), attr)
    }
}

/// Whether a failed `delattr` should use the short missing-attribute message.
///
/// Matches CPython objects that have a `__dict__`, plus a few Monty stand-ins
/// whose current wording already matches or is a separate type-name divergence.
fn missing_delattr_has_dict(object: &Value, vm: &VM<'_>) -> bool {
    match object {
        Value::DefFunction(_) => true,
        Value::Ref(id) => heap_delattr_has_dict(vm.heap.get(*id)),
        _ => false,
    }
}

/// Heap types whose failed `delattr` keeps the short missing-attribute message.
fn heap_delattr_has_dict(data: &HeapData) -> bool {
    match data {
        HeapData::Exception(_)
        | HeapData::HostClass(_)
        | HeapData::HostClassType(_)
        | HeapData::Class(_)
        | HeapData::Instance(_)
        | HeapData::Module(_)
        | HeapData::Closure(_)
        | HeapData::FunctionDefaults(_)
        | HeapData::ExtFunction(_)
        | HeapData::Partial(_)
        | HeapData::LruCache(_)
        | HeapData::StringIo(_)
        | HeapData::BytesIo(_)
        | HeapData::Random(_)
        | HeapData::NamedTupleClass(_)
        | HeapData::Cell(_)
        | HeapData::OpenFile(_)
        | HeapData::Coroutine(_)
        | HeapData::GatherFuture(_)
        | HeapData::ExternalFuture(_)
        | HeapData::Task(_)
        | HeapData::WaitFuture(_)
        | HeapData::DataclassField(_)
        | HeapData::DataclassMethod(_)
        | HeapData::DataclassParams(_)
        | HeapData::DecimalContext(_)
        | HeapData::DecimalSignalDict(_)
        | HeapData::DecimalContextManager(_)
        | HeapData::DirScan(_)
        | HeapData::ForwardRef(_)
        | HeapData::TypeAdapter(_)
        | HeapData::Itertools(_) => true,
        HeapData::BuiltinDescriptor(desc) => matches!(
            &**desc,
            BuiltinDescriptor::ClassMethod(_) | BuiltinDescriptor::StaticMethod(_) | BuiltinDescriptor::Accessor { .. }
        ),
        HeapData::Csv(csv) => matches!(
            &**csv,
            CsvObject::DictReader(_) | CsvObject::DictWriter(_) | CsvObject::Dialect(_)
        ),
        HeapData::Str(_)
        | HeapData::Bytes(_)
        | HeapData::ByteArray(_)
        | HeapData::List(_)
        | HeapData::Deque(_)
        | HeapData::Tuple(_)
        | HeapData::NamedTuple(_)
        | HeapData::Dict(_)
        | HeapData::DictKeysView(_)
        | HeapData::DictItemsView(_)
        | HeapData::DictValuesView(_)
        | HeapData::Set(_)
        | HeapData::FrozenSet(_)
        | HeapData::Range(_)
        | HeapData::Slice(_)
        | HeapData::Object(_)
        | HeapData::BoundMethod(_)
        | HeapData::Generator(_)
        | HeapData::ListIterator(_)
        | HeapData::DequeIterator(_)
        | HeapData::TupleIterator(_)
        | HeapData::StringIterator(_)
        | HeapData::BytesIterator(_)
        | HeapData::RangeIterator(_)
        | HeapData::DictKeyIterator(_)
        | HeapData::DictItemIterator(_)
        | HeapData::DictValueIterator(_)
        | HeapData::SetIterator(_)
        | HeapData::SequenceIterator(_)
        | HeapData::CallableIterator(_)
        | HeapData::MapFilter(_)
        | HeapData::LongInt(_)
        | HeapData::Complex(_)
        | HeapData::Path(_)
        | HeapData::RePattern(_)
        | HeapData::ReMatch(_)
        | HeapData::Date(_)
        | HeapData::DateTime(_)
        | HeapData::TimeDelta(_)
        | HeapData::TimeZone(_)
        | HeapData::Time(_)
        | HeapData::GenericAlias(_)
        | HeapData::Union(_)
        | HeapData::HashObject(_)
        | HeapData::Decimal(_)
        | HeapData::Super(_) => false,
    }
}

/// Attribute deletion displays carets, unlike attribute reads with the same message.
fn deletion_error(mut error: RunError) -> RunError {
    if let RunError::Exc(raised) = &mut error {
        raised.hide_caret = false;
    }
    error
}
