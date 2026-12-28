//! Descriptor lookup and suspendable continuations for sandbox classes.
//!
//! Reads prefer data descriptors with getters, then instance storage, then other class members.
//! Hooks belong to the descriptor's type, so changing that type can alter precedence without
//! writing to the owning class. Class hints must therefore account for possible future hooks.

use super::{
    Dict, TupleVec, Type, bind_method,
    builtin_descriptor::{self, BuiltinDescriptor, DescriptorMethod},
    instance::{class_defines, class_dunder, class_member, implicit_receiver, is_method_value},
    str::PyStr,
};
use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    builtins::{BuiltinsFunctions, type_::run_init_subclass},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, DropWithContext, Heap, HeapData, HeapId},
    intern::StaticStrings,
    modules::{ModuleFunctions, dataclasses},
    py_attrs::{Accessor, AttrDef, NativeMethod},
    py_value::PyValue,
    types::{OwnedTypeRef, PyTrait, Tuple, TypeRef},
    value::Value,
};

/// Resolve an attribute and call it after any getter suspension.
pub(crate) const CALL_SOURCE: &str = r"
def _call(get, obj, name, args, kwargs):
    return get(obj, name)(*args, **kwargs)
";

/// Bind a selected member once, then call the getter's result without rebinding it.
pub(crate) const BIND_CALL_SOURCE: &str = r"
def _bind_call(bind, member, instance, owner, args, kwargs):
    return bind(member, instance, owner)(*args, **kwargs)
";

/// Ignore a hook's result while allowing it to suspend.
pub(crate) const DISCARD_SOURCE: &str = r"
def _discard(function, args):
    function(*args)
    return None
";

/// Notify descriptors in namespace order, looking up each hook when it runs.
pub(crate) const NAMES_SOURCE: &str = r"
def _names(cls, members, lookup, finish, kwargs):
    missing = []
    for descriptor, name in members:
        function = lookup(descriptor, missing)
        if function is not missing:
            function(cls, name)
    finish(cls, **kwargs)
    return cls
";

/// Bind a mutation hook and discard its result after completion.
pub(crate) const MUTATION_SOURCE: &str = r"
def _mutate(bind, function, descriptor, owner, obj, value, setting):
    bound = bind(function, descriptor, owner)
    if setting:
        bound(obj, value)
    else:
        bound(obj)
    return None
";

/// Apply getattr's default to AttributeError raised inside a suspended getter.
pub(crate) const GETATTR_SOURCE: &str = r"
def _getattr(get, obj, name, default, attribute_error):
    try:
        return get(obj, name)
    except attribute_error:
        return default
";

/// Return the value and match flag consumed by the MatchAttr continuation.
pub(crate) const MATCH_SOURCE: &str = r"
def _match(get, obj, name, attribute_error):
    try:
        return (get(obj, name), True)
    except attribute_error:
        return (None, False)
";

/// Read descriptor-backed pattern metadata before validating positional names.
pub(crate) const MATCH_CLASS_SOURCE: &str = r"
def _match_class(get, finish, cls, keywords, nargs, attribute_error):
    try:
        names = get(cls, '__match_args__')
    except attribute_error:
        names = ()
    return (finish(cls, keywords, nargs, names), True)
";

/// Catch AttributeError across a getter suspension for hasattr.
pub(crate) const HASATTR_SOURCE: &str = r"
def _hasattr(get, obj, name, attribute_error):
    try:
        get(obj, name)
        return True
    except attribute_error:
        return False
";

/// Private callable passed explicitly to frozen attribute continuations.
pub(crate) fn attribute_helper() -> Value {
    Value::from(FrozenFunctions::GetAttribute)
}

/// Instances remain candidates even before their class defines descriptor hooks.
pub(crate) fn may_be_descriptor(value: &Value, heap: &Heap) -> bool {
    matches!(value, Value::NativeMethod(method) if method.is_descriptor())
        || matches!(
            value,
            Value::Ref(id) if matches!(
                heap.get(*id),
                HeapData::Instance(_) | HeapData::Exception(_) | HeapData::BuiltinDescriptor(_)
            )
        )
}

/// User-defined members may gain setter/deleter hooks through mutations of their type.
/// Builtin staticmethod/classmethod objects cannot gain those hooks; property is always data.
pub(crate) fn may_be_data_descriptor(value: &Value, heap: &Heap) -> bool {
    matches!(value, Value::Ref(id) if match heap.get(*id) {
        HeapData::Instance(_) | HeapData::Exception(_) => true,
        HeapData::BuiltinDescriptor(d) => d.is_data(),
        _ => false,
    })
}

/// Whether namespace values can be read without checking descriptor hooks.
pub(crate) fn class_descriptor_free(class: HeapId, vm: &VM<'_>) -> bool {
    matches!(vm.heap.get(class), HeapData::Class(class) if class.descriptor_free())
}

/// Selection without executing Python; the owning object keeps borrowed members alive.
pub(crate) enum AttributeResolution<'a> {
    /// Instance storage or a class value that needs no binding.
    Value(&'a Value),
    /// A native function that binds the instance when read or called.
    Method(&'a Value, HeapId),
    /// A value already constructed or bound for the caller.
    // drop-lint: ignore 2 transfer value::Value -- caller consumes via into_value().
    Resolved(Value),
    /// A descriptor whose getter may suspend.
    Getter(&'a Value),
    /// A native accessor whose getter reads the instance's native backing.
    NativeAccessor(Accessor),
    /// Neither storage nor the class provides this name.
    Missing,
}

impl AttributeResolution<'_> {
    /// Complete a selection that needs no Python execution, binding methods only on reads.
    pub(crate) fn into_value(self, vm: &VM<'_>) -> Option<Value> {
        match self {
            Self::Value(value) => Some(value.clone_with_heap(vm.heap)),
            Self::Method(value, receiver) => Some(bind_method(value, receiver, vm)),
            Self::Resolved(value) => Some(value),
            Self::Getter(_) | Self::NativeAccessor(_) | Self::Missing => None,
        }
    }
}

/// Apply read precedence once: data getter, instance storage, then the class member.
pub(crate) fn resolve_instance<'a>(id: HeapId, name: &str, vm: &'a VM<'_>) -> AttributeResolution<'a> {
    let (class_id, native_base, stored) = match vm.heap.get(id) {
        HeapData::Instance(instance) => (
            instance.class(),
            instance.native_type(vm.heap),
            instance.attrs().get_by_str(name, vm.heap, vm.interns),
        ),
        HeapData::Exception(exc) => {
            let OwnedTypeRef::Class(class_id) = exc.class() else {
                unreachable!("instance resolver requires a class-backed exception")
            };
            (
                class_id,
                TypeRef::Class(class_id).native_base(vm.heap).into(),
                exc.attrs
                    .as_ref()
                    .and_then(|attrs| attrs.get_by_str(name, vm.heap, vm.interns)),
            )
        }
        _ => unreachable!("instance resolver requires an instance"),
    };
    let HeapData::Class(class) = vm.heap.get(class_id) else {
        unreachable!("instance owns its class")
    };
    if (class.descriptor_free() || class.data_descriptor_free())
        && native_base == Type::Object
        && let Some(value) = stored
    {
        return AttributeResolution::Value(value);
    }
    let member = match name {
        // `__qualname__` belongs to the type object, never inherited by instances.
        "__qualname__" => None,
        // Each class defines its own `__module__`; older dumps without one fall back below.
        "__module__" => class.namespace().get_by_str(name, vm.heap, vm.interns),
        _ => class_dunder(class_id, name, vm),
    };
    let getter = !class.descriptor_free() && member.is_some_and(|member| has_get(member, vm));
    // A setter alone never overrides a read; only a data descriptor with a getter does.
    if getter
        && let Some(member) = member
        && is_data(member, vm)
    {
        return AttributeResolution::Getter(member);
    }
    if native_base != Type::Object
        && member.is_none()
        && let Some(accessor) = native_accessor(native_base, name)
    {
        return AttributeResolution::NativeAccessor(accessor);
    }
    if let Some(value) = stored {
        AttributeResolution::Value(value)
    } else {
        match member {
            Some(member) if getter => AttributeResolution::Getter(member),
            Some(member) if is_method_value(member, vm) => match implicit_receiver(name, id, class_id) {
                Some(receiver) => AttributeResolution::Method(member, receiver),
                None => AttributeResolution::Value(member),
            },
            Some(member) => AttributeResolution::Value(member),
            None if name == "__class__" => {
                vm.heap.inc_ref(class_id);
                // drop-lint: ignore transfer value::Value -- caller consumes via into_value().
                AttributeResolution::Resolved(Value::Ref(class_id))
            }
            None if name == "__module__" => {
                AttributeResolution::Resolved(Value::InternString(vm.interns.intern_static(StaticStrings::DunderMain)))
            }
            None => inherited_member(native_base, id, class_id, name, vm),
        }
    }
}

fn native_accessor(native_base: TypeRef, name: &str) -> Option<Accessor> {
    let native = native_base.native()?;
    let key = name.parse::<StaticStrings>().ok()?;
    match native.lookup_static_attr(key) {
        Some((_, AttrDef::Accessor(accessor))) if accessor.descriptor.is_some() => Some(accessor),
        _ => None,
    }
}

fn builtin_method(owner: Type, key: StaticStrings) -> Option<BuiltinsFunctions> {
    Some(match (owner, key) {
        (Type::Object, StaticStrings::DunderSetattr) => BuiltinsFunctions::ObjectSetattr,
        (Type::Object, StaticStrings::DunderInit) => BuiltinsFunctions::ObjectInit,
        (Type::Object, StaticStrings::DunderInitSubclass) => BuiltinsFunctions::ObjectInitSubclass,
        (Type::BaseException, StaticStrings::DunderInit) => BuiltinsFunctions::BaseExceptionInit,
        _ => return None,
    })
}

fn inherited_member<'a>(
    native_base: TypeRef,
    id: HeapId,
    class_id: HeapId,
    name: &str,
    vm: &'a VM<'_>,
) -> AttributeResolution<'a> {
    let Some(native) = native_base.native() else {
        return AttributeResolution::Missing;
    };
    let Ok(key) = name.parse::<StaticStrings>() else {
        return AttributeResolution::Missing;
    };
    let Some((owner, definition)) = native.lookup_static_attr(key) else {
        return AttributeResolution::Missing;
    };
    match definition {
        // drop-lint: ignore transfer value::Value -- caller consumes via into_value().
        AttrDef::StaticMethod(_) => AttributeResolution::Resolved(NativeMethod::static_method(owner, key, vm)),
        AttrDef::Method(_) => {
            vm.heap.inc_ref(id);
            // drop-lint: ignore transfer value::Value -- caller consumes via into_value().
            AttributeResolution::Resolved(NativeMethod::descriptor(owner, key, Some(Value::Ref(id)), vm))
        }
        AttrDef::ClassMethod(_) => {
            vm.heap.inc_ref(class_id);
            // drop-lint: ignore transfer value::Value -- caller consumes via into_value().
            AttributeResolution::Resolved(NativeMethod::descriptor(owner, key, Some(Value::Ref(class_id)), vm))
        }
        AttrDef::Value(_) => {
            let Some(f) = builtin_method(owner, key) else {
                return AttributeResolution::Missing;
            };
            let method = Value::from(f);
            let value = match implicit_receiver(name, id, class_id) {
                Some(receiver) => bind_method(&method, receiver, vm),
                None => method,
            };
            // drop-lint: ignore transfer value::Value -- caller consumes via into_value().
            AttributeResolution::Resolved(value)
            // drop-lint: ignore drop value::Value -- method is a builtin function, even when bound to a receiver.
        }
        AttrDef::Accessor(accessor) => AttributeResolution::NativeAccessor(accessor),
    }
}

/// Select a mutation descriptor for every write entry point, without executing its hook.
pub(crate) fn data_member(class: HeapId, name: &str, vm: &VM<'_>) -> Option<Value> {
    if class_descriptor_free(class, vm) {
        None
    } else {
        class_dunder(class, name, vm)
            .filter(|member| is_data(member, vm))
            .map(|member| member.clone_with_heap(vm.heap))
    }
}

/// The sandbox class whose namespace supplies an instance's descriptor hooks.
pub(crate) fn descriptor_class(value: &Value, vm: &VM<'_>) -> Option<HeapId> {
    match value {
        Value::Ref(id) => match vm.heap.get(*id) {
            HeapData::Instance(instance) => Some(instance.class()),
            HeapData::Exception(exc) => match exc.class() {
                OwnedTypeRef::Class(class_id) => Some(class_id),
                OwnedTypeRef::Native(_) => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// The setter/deleter is looked up on the descriptor's type, never its instance.
pub(crate) fn is_data(value: &Value, vm: &VM<'_>) -> bool {
    if let Value::Ref(id) = value
        && let HeapData::BuiltinDescriptor(d) = vm.heap.get(*id)
    {
        d.is_data()
    } else {
        // Presence, not callability, determines precedence: a broken setter is still a data descriptor.
        descriptor_class(value, vm)
            .is_some_and(|class| class_defines(class, "__set__", vm) || class_defines(class, "__delete__", vm))
    }
}

/// Builtin wrappers always have a getter; user hooks are looked up on their type.
pub(crate) fn has_get(value: &Value, vm: &VM<'_>) -> bool {
    matches!(value, Value::NativeMethod(method) if method.is_descriptor())
        || matches!(value, Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::BuiltinDescriptor(_)))
        || descriptor_class(value, vm).is_some_and(|class| class_defines(class, "__get__", vm))
}

/// A plain function binds an instance; arbitrary descriptors may install a Python frame.
pub(crate) fn get(value: &Value, instance: Option<HeapId>, owner: HeapId, vm: &mut VM<'_>) -> RunResult<CallResult> {
    // For a class attribute such as `member = list.append`, a class read keeps the
    // descriptor unbound. An instance read validates the receiver before binding.
    // `member = str.maketrans` stores a builtin function with no `__get__`.
    if let Value::NativeMethod(method) = value
        && method.is_descriptor()
    {
        let Some(id) = instance else {
            return Ok(CallResult::Value(Value::NativeMethod(*method)));
        };
        vm.heap.inc_ref(id);
        let receiver = Value::Ref(id);
        defer_drop!(receiver, vm);
        return method.bind(receiver, vm).map(CallResult::Value);
    }
    if let Value::Ref(id) = value
        && matches!(vm.heap.get(*id), HeapData::BuiltinDescriptor(_))
    {
        builtin_descriptor::get(*id, instance, owner, vm)
    } else if let Some(class) = descriptor_class(value, vm)
        && let Some(getter) = class_member(class, "__get__", vm)
    {
        defer_drop!(getter, vm);
        let receiver = instance.map_or(Value::None, |id| {
            vm.heap.inc_ref(id);
            Value::Ref(id)
        });
        vm.heap.inc_ref(owner);
        let args = ArgValues::ArgsKargs {
            args: vec![value.clone_with_heap(vm.heap), receiver, Value::Ref(owner)],
            kwargs: KwargsValues::Empty,
        };
        vm.call_function(getter, args)
    } else {
        Ok(CallResult::Value(match instance {
            Some(instance) if is_method_value(value, vm) => bind_method(value, instance, vm),
            _ => value.clone_with_heap(vm.heap),
        }))
    }
}

/// Arguments passed by frozen attribute wrappers; validate them like any callable boundary.
#[derive(FromArgs)]
#[from_args(name = "attribute lookup", style = unpack)]
struct LookupArgs {
    #[from_args(pos_only)]
    object: Value,
    #[from_args(pos_only)]
    name: Value,
}

/// Resolve an attribute for a frozen continuation, rejecting malformed helper arguments.
pub(crate) fn get_attribute(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let LookupArgs { object, name } = LookupArgs::from_args(args, vm)?;
    defer_drop!(object, vm);
    defer_drop!(name, vm);
    let Some(name) = PyStr::from_value(name, vm) else {
        return Err(ExcType::type_error("attribute name must be a string"));
    };
    let name = name.resolve_interned(vm);
    object.py_getattr(&name, vm)
}

/// Preserve arguments while a getter runs, including across host calls and snapshots.
pub(crate) fn call_attr<'h>(
    object: Value,
    attr: &PyStr<'h>,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    let mut guard = DropGuard::new((object, args), vm);
    let (_, vm) = guard.as_parts_mut();
    let name = attr.clone_value(vm.heap);
    let ((object, args), vm) = guard.into_parts();
    let mut guard = DropGuard::new([object, name], vm);
    let (_, vm) = guard.as_parts_mut();
    let (pos, kwargs) = pack_args(args, vm)?;
    let ([object, name], vm) = guard.into_parts();
    vm.call_frozen_exact(
        FrozenFunction::DescriptorCall,
        [attribute_helper(), object, name, pos, kwargs],
    )
}

/// Keep call arguments alive in Python containers while a getter suspends.
pub(crate) fn pack_args(args: ArgValues, vm: &mut VM<'_>) -> RunResult<(Value, Value)> {
    let (pos, kwargs) = args.into_parts();
    let pos = Tuple::allocate(pos.collect(), vm.heap);
    defer_drop!(pos, vm);
    let kwargs = pack_kwargs(kwargs, vm)?;
    Ok((pos.clone_with_heap(vm.heap), kwargs))
}

fn pack_kwargs(kwargs: KwargsValues, vm: &mut VM<'_>) -> RunResult<Value> {
    Dict::allocate_from_pairs(kwargs.into_iter().collect(), vm)
}

/// Bind the member selected by a frozen continuation after checking its receiver and owner.
pub(crate) fn bind_descriptor(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let BindingArgs {
        member,
        instance,
        owner,
    } = BindingArgs::from_args(args, vm)?;
    defer_drop!(member, vm);
    defer_drop!(instance, vm);
    defer_drop!(owner, vm);
    let instance = match instance {
        Value::None => None,
        Value::Ref(id)
            if matches!(
                vm.heap.get(*id),
                HeapData::Instance(_) | HeapData::Class(_) | HeapData::Exception(_)
            ) =>
        {
            Some(*id)
        }
        _ => return Err(ExcType::type_error("descriptor binding requires an instance or None")),
    };
    if let Value::Ref(owner) = owner
        && matches!(vm.heap.get(*owner), HeapData::Class(_))
    {
        get(member, instance, *owner, vm)
    } else {
        Err(ExcType::type_error("descriptor binding requires a class"))
    }
}

/// Explicit frozen-helper arguments, with no references supplied through user globals.
#[derive(FromArgs)]
#[from_args(name = "descriptor binding", style = unpack)]
struct BindingArgs {
    #[from_args(pos_only)]
    member: Value,
    #[from_args(pos_only)]
    instance: Value,
    #[from_args(pos_only)]
    owner: Value,
}

/// Call a class-only special method, binding native functions directly and suspending getters.
pub(crate) fn call_member(member: &Value, instance: HeapId, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    if has_get(member, vm) {
        let TypeRef::Class(owner) = PyValue::from_heap(instance, vm.heap).py_type(vm) else {
            unreachable!("special method receiver has a Python class")
        };
        bind_and_call(member, Some(instance), owner, args, vm)
    } else if is_method_value(member, vm) {
        vm.heap.inc_ref(instance);
        vm.call_function(member, args.prepend(Value::Ref(instance)))
    } else {
        vm.call_function(member, args)
    }
}

/// Bind a descriptor before calling its result, preserving arguments across suspension.
pub(crate) fn bind_and_call(
    member: &Value,
    instance: Option<HeapId>,
    owner: HeapId,
    args: ArgValues,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    let (args, kwargs) = pack_args(args, vm)?;
    let instance = instance.map_or(Value::None, |id| {
        vm.heap.inc_ref(id);
        Value::Ref(id)
    });
    vm.heap.inc_ref(owner);
    vm.call_frozen_exact(
        FrozenFunction::DescriptorBindCall,
        [
            Value::from(FrozenFunctions::BindDescriptor),
            member.clone_with_heap(vm.heap),
            instance,
            Value::Ref(owner),
            args,
            kwargs,
        ],
    )
}

/// Execute a mutation hook as an ordinary frame and ignore its result.
pub(crate) fn discard_call(function: Value, args: TupleVec, vm: &mut VM<'_>) -> RunResult<CallResult> {
    vm.call_frozen_exact(
        FrozenFunction::DescriptorDiscard,
        [function, Tuple::allocate(args, vm.heap)],
    )
}

/// Descriptor writes use a continuation because Python ignores a setter's return value.
///
/// `in_statement` is true for `obj.name = value`, whose `StoreAttr` drops the setter's result
/// itself, so a plain function setter can be called directly (see [`call_setter_direct`]).
pub(crate) fn set_attr<'h>(
    object: &Value,
    name: &PyStr<'h>,
    value: Value,
    in_statement: bool,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    defer_drop!(value, vm);
    if let Some(class) = descriptor_class(object, vm) {
        let key = name.clone_value(vm.heap);
        defer_drop!(key, vm);
        if let Some(error) = dataclasses::frozen_assignment_error(class, key, vm) {
            return Err(error);
        }
    }
    if let Some(class) = descriptor_class(object, vm)
        && let Some(member) = data_member(class, name.as_str(vm), vm)
    {
        defer_drop!(member, vm);
        let value = value.clone_with_heap(vm.heap);
        return if in_statement {
            call_setter_direct(member, object, value, vm)
        } else {
            mutate(member, object, Some(value), vm)
        };
    }
    object.py_set_attr(name, value.clone_with_heap(vm.heap), vm)?;
    Ok(CallResult::Value(Value::None))
}

/// [`mutate`] for a statement assignment, whose `StoreAttr` drops the setter's result.
///
/// A plain function setter (a property's `fset`, or a user descriptor's `__set__` called with the
/// descriptor) runs directly instead of through the frozen helpers, which exist only to discard the
/// result where an expression needs `None`. Any other setter, such as a class or a host function,
/// whose call can produce a result `StoreAttr` cannot handle, keeps the helpers.
fn call_setter_direct(descriptor: &Value, object: &Value, value: Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
    match direct_setter(descriptor, vm) {
        Some((setter, receiver)) => {
            defer_drop!(setter, vm);
            let object = object.clone_with_heap(vm.heap);
            let args = match receiver {
                Some(receiver) => ArgValues::ArgsKargs {
                    args: vec![receiver, object, value],
                    kwargs: KwargsValues::Empty,
                },
                None => ArgValues::Two(object, value),
            };
            vm.call_function(setter, args)
        }
        None => mutate(descriptor, object, Some(value), vm),
    }
}

/// The setter [`call_setter_direct`] can call directly, and the descriptor a user `__set__` binds.
fn direct_setter(descriptor: &Value, vm: &VM<'_>) -> Option<(Value, Option<Value>)> {
    let Value::Ref(id) = descriptor else {
        return None;
    };
    let (setter, receiver) = match vm.heap.get(*id) {
        HeapData::BuiltinDescriptor(d) => match &**d {
            BuiltinDescriptor::Property { fset, .. } if is_unbound_function(fset, vm) => {
                (fset.clone_with_heap(vm.heap), None)
            }
            _ => return None,
        },
        HeapData::Instance(instance) => {
            let setter = class_dunder(instance.class(), "__set__", vm).filter(|f| is_unbound_function(f, vm))?;
            (
                setter.clone_with_heap(vm.heap),
                Some(descriptor.clone_with_heap(vm.heap)),
            )
        }
        _ => return None,
    };
    Some((setter, receiver))
}

/// A Python function whose call pushes a frame or returns a value (a generator or coroutine),
/// never a host call or a constructor's initializer frame. Unlike `is_plain_sync_function`,
/// bound methods are excluded: the caller supplies the receiver itself.
fn is_unbound_function(value: &Value, vm: &VM<'_>) -> bool {
    match value {
        Value::DefFunction(_) => true,
        Value::Ref(id) => matches!(vm.heap.get(*id), HeapData::Closure(_) | HeapData::FunctionDefaults(_)),
        _ => false,
    }
}

/// Resolve a data descriptor's mutation hook on its type and discard the hook's result.
pub(crate) fn mutate(
    descriptor: &Value,
    object: &Value,
    value: Option<Value>,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    let setting = value.is_some();
    let mut guard = DropGuard::new(value, vm);
    let (_, vm) = guard.as_parts_mut();
    if let Value::Ref(id) = descriptor
        && matches!(vm.heap.get(*id), HeapData::BuiltinDescriptor(_))
    {
        let (value, vm) = guard.into_parts();
        builtin_descriptor::mutate(*id, object, value, vm)
    } else {
        let name = if setting { "__set__" } else { "__delete__" };
        let (Value::Ref(instance), Some(class)) = (descriptor, descriptor_class(descriptor, vm)) else {
            return Err(ExcType::type_error("mutation requires a data descriptor"));
        };
        let Some(function) = class_member(class, name, vm) else {
            return Err(ExcType::attribute_error_descriptor_hook(name));
        };
        let (value, vm) = guard.into_parts();
        vm.heap.inc_ref(*instance);
        vm.heap.inc_ref(class);
        vm.call_frozen_exact(
            FrozenFunction::DescriptorMutation,
            [
                Value::from(FrozenFunctions::BindDescriptor),
                function,
                Value::Ref(*instance),
                Value::Ref(class),
                object.clone_with_heap(vm.heap),
                value.unwrap_or(Value::None),
                Value::Bool(setting),
            ],
        )
    }
}

/// Notify the original namespace's descriptors, resolving each hook when it runs.
pub(crate) fn finish_class(class: Value, kwargs: KwargsValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    defer_drop!(class, vm);
    let Value::Ref(id) = class else { unreachable!() };
    let HeapData::Class(cls) = vm.heap.get(*id) else {
        unreachable!()
    };
    let members = cls
        .namespace()
        .iter()
        .filter(|(_, member)| may_have_name_hook(member, vm))
        .map(|(name, member)| {
            Tuple::two(
                [member.clone_with_heap(vm.heap), name.clone_with_heap(vm.heap)],
                vm.heap,
            )
        })
        .collect::<TupleVec>();
    if members.is_empty() {
        run_init_subclass(*id, kwargs, vm)?;
        return Ok(CallResult::Value(class.clone_with_heap(vm.heap)));
    }
    let mut members = DropGuard::new(members, vm);
    let kwargs = pack_kwargs(kwargs, members.as_parts_mut().1)?;
    let (members, vm) = members.into_parts();
    let members = Tuple::allocate(members, vm.heap);
    vm.call_frozen_exact(
        FrozenFunction::DescriptorNames,
        [
            class.clone_with_heap(vm.heap),
            members,
            Value::from(FrozenFunctions::SetNameLookup),
            Value::from(FrozenFunctions::InitSubclass),
            kwargs,
        ],
    )
}

/// Run the inherited hook after all name notifications have returned.
pub(crate) fn init_subclass(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let (args, kwargs) = args.into_parts();
    defer_drop!(args, vm);
    let [Value::Ref(id)] = args.as_slice() else {
        kwargs.drop_with(vm);
        return Err(ExcType::type_error("expected a class"));
    };
    if !matches!(vm.heap.get(*id), HeapData::Class(_)) {
        kwargs.drop_with(vm);
        return Err(ExcType::type_error("expected a class"));
    }
    run_init_subclass(*id, kwargs, vm)?;
    Ok(CallResult::Value(Value::None))
}

/// Earlier name hooks may replace a later descriptor type's hook.
pub(crate) fn lookup_set_name(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let NameHookArgs { descriptor, missing } = NameHookArgs::from_args(args, vm)?;
    defer_drop!(descriptor, vm);
    defer_drop!(missing, vm);
    if let Value::Ref(id) = descriptor
        && let HeapData::BuiltinDescriptor(d) = vm.heap.get(*id)
        && d.kind() == Type::Property
    {
        let function = Value::ModuleFunction(ModuleFunctions::Descriptor(DescriptorMethod::SetName));
        Ok(CallResult::Value(bind_method(&function, *id, vm)))
    } else if let Value::Ref(instance) = descriptor
        && let Some(owner) = descriptor_class(descriptor, vm)
        && let Some(function) = class_member(owner, "__set_name__", vm)
    {
        defer_drop!(function, vm);
        get(function, Some(*instance), owner, vm)
    } else {
        Ok(CallResult::Value(missing.clone_with_heap(vm.heap)))
    }
}

/// The next namespace descriptor and the caller's unique missing sentinel.
#[derive(FromArgs)]
#[from_args(name = "descriptor name hook", style = unpack)]
struct NameHookArgs {
    #[from_args(pos_only)]
    descriptor: Value,
    #[from_args(pos_only)]
    missing: Value,
}

/// Include user instances whose type may gain a hook during an earlier notification.
fn may_have_name_hook(value: &Value, vm: &VM<'_>) -> bool {
    descriptor_class(value, vm).is_some()
        || matches!(value, Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::BuiltinDescriptor(d) if d.kind() == Type::Property))
}
