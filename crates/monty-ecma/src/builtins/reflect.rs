//! `Reflect` and the `Proxy` constructor; proxy semantics live in `vm/proxy.rs`.

use super::{NativeFn, arg, function, install_function, install_tag, install_value, plain_object};
use crate::{
    error::RunResult,
    heap::{FunctionObject, HeapId, ObjectClass, PropFlags, PropertyKey},
    intern::StaticAtom,
    value::JsValue,
    vm::Vm,
};

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    let reflect = plain_object(vm);
    for native in [
        NativeFn::ReflectApply,
        NativeFn::ReflectConstruct,
        NativeFn::ReflectDefineProperty,
        NativeFn::ReflectDeleteProperty,
        NativeFn::ReflectGet,
        NativeFn::ReflectGetOwnPropertyDescriptor,
        NativeFn::ReflectGetPrototypeOf,
        NativeFn::ReflectHas,
        NativeFn::ReflectIsExtensible,
        NativeFn::ReflectOwnKeys,
        NativeFn::ReflectPreventExtensions,
        NativeFn::ReflectSet,
        NativeFn::ReflectSetPrototypeOf,
    ] {
        install_function(vm, reflect, native);
    }
    install_tag(vm, reflect, "Reflect");
    install_value(vm, global, "Reflect", JsValue::Ref(reflect), PropFlags::HIDDEN);
    let proxy = install_function(vm, global, NativeFn::Proxy);
    install_function(vm, proxy, NativeFn::ProxyRevocable);
}

// === Proxy ===

/// `new Proxy(target, handler)`.
pub(super) fn proxy(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], construct: bool) -> RunResult<JsValue> {
    if !construct {
        return Err(vm.type_error("Constructor Proxy requires 'new'"));
    }
    let (target, handler) = proxy_parts(vm, args)?;
    Ok(JsValue::Ref(vm.new_proxy(target, handler)))
}

/// `Proxy.revocable(target, handler)`: `{ proxy, revoke }`.
pub(super) fn revocable(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (target, handler) = proxy_parts(vm, args)?;
    let proxy = vm.new_proxy(target, handler);
    // `revoke` is the native bound to the proxy as `this`
    let native = vm.new_function_object(FunctionObject::Native(NativeFn::ProxyRevoke), StaticAtom::Empty.id(), 0);
    vm.session.heap.inc_ref(proxy);
    let revoke = vm.new_function_object(
        FunctionObject::Bound {
            target: native,
            this: JsValue::Ref(proxy),
            args: Box::new([]),
        },
        StaticAtom::Empty.id(),
        0,
    );
    let result = plain_object(vm);
    let proxy_key = super::key(vm, "proxy");
    vm.define_data(result, proxy_key, JsValue::Ref(proxy));
    let revoke_key = super::key(vm, "revoke");
    vm.define_data(result, revoke_key, JsValue::Ref(revoke));
    Ok(JsValue::Ref(result))
}

/// The function `Proxy.revocable` returns as `revoke`, called with the proxy as `this`.
pub(super) fn revoke(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    if let JsValue::Ref(id) = this {
        vm.revoke_proxy(*id);
    }
    Ok(JsValue::Undefined)
}

fn proxy_parts(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<(HeapId, HeapId)> {
    match (arg(args, 0), arg(args, 1)) {
        (JsValue::Ref(target), JsValue::Ref(handler)) => Ok((*target, *handler)),
        _ => Err(vm.type_error("Cannot create proxy with a non-object as target or handler")),
    }
}

// === Reflect ===

/// The object a `Reflect` method works on.
fn target_arg(vm: &mut Vm<'_>, args: &[JsValue], method: &str) -> RunResult<HeapId> {
    match arg(args, 0) {
        JsValue::Ref(id) => Ok(*id),
        _ => Err(vm.type_error(&format!("Reflect.{method} called on non-object"))),
    }
}

fn key_arg(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<PropertyKey> {
    vm.coerce_key(arg(args, 1).clone_with_heap(&vm.session.heap))
}

pub(super) fn apply(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], c: bool) -> RunResult<JsValue> {
    if !arg(args, 2).is_object() {
        return Err(vm.type_error("CreateListFromArrayLike called on non-object"));
    }
    function::proto_apply(vm, arg(args, 0), &args[1.min(args.len())..], c)
}

pub(super) fn construct(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let target = arg(args, 0);
    let new_target = if args.len() > 2 { arg(args, 2) } else { target };
    for value in [target, new_target] {
        if !vm.is_constructor_value(value) {
            // V8 shows a function by its source text here
            let shown = if vm.is_callable(value) {
                vm.coerce_string(value)?.to_string_lossy()
            } else {
                vm.inspect_short(value)?
            };
            return Err(vm.type_error(&format!("{shown} is not a constructor")));
        }
    }
    if !arg(args, 1).is_object() {
        return Err(vm.type_error("CreateListFromArrayLike called on non-object"));
    }
    let list = function::array_like_to_vec(vm, arg(args, 1).clone_with_heap(&vm.session.heap))?;
    let target = target.clone_with_heap(&vm.session.heap);
    let new_target = new_target.clone_with_heap(&vm.session.heap);
    vm.construct_with(target, list, new_target)
}

pub(super) fn define_property(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "defineProperty")?;
    let key = key_arg(vm, args)?;
    let descriptor = arg(args, 2);
    if !descriptor.is_object() {
        let shown = vm.inspect_short(descriptor)?;
        return Err(vm.type_error(&format!("Property description must be an object: {shown}")));
    }
    let defined = if vm.is_proxy(id) {
        vm.proxy_define_property(id, key, descriptor)?
    } else {
        super::object::define_own_property(vm, id, key, descriptor)?
    };
    Ok(JsValue::Bool(defined))
}

pub(super) fn delete_property(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "deleteProperty")?;
    let key = key_arg(vm, args)?;
    if vm.is_proxy(id) {
        return vm.proxy_delete(id, key).map(JsValue::Bool);
    }
    let fixed = vm.object(id).is_some_and(|o| match (&o.class, key) {
        (ObjectClass::Array | ObjectClass::Arguments, PropertyKey::Index(index)) => {
            o.frozen_elements && (index as usize) < o.elements.len()
        }
        _ => o.props.get(&key).is_some_and(|slot| !slot.flags().configurable()),
    });
    if fixed {
        return Ok(JsValue::Bool(false));
    }
    vm.delete(&JsValue::Ref(id), key).map(JsValue::Bool)
}

pub(super) fn get(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "get")?;
    let key = key_arg(vm, args)?;
    let receiver = if args.len() > 2 { arg(args, 2) } else { arg(args, 0) };
    vm.get_from(id, key, receiver)
}

pub(super) fn get_own_property_descriptor(
    vm: &mut Vm<'_>,
    _: &JsValue,
    args: &[JsValue],
    _: bool,
) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "getOwnPropertyDescriptor")?;
    let key = key_arg(vm, args)?;
    Ok(vm.own_property_descriptor(id, key)?.unwrap_or(JsValue::Undefined))
}

pub(super) fn get_prototype_of(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "getPrototypeOf")?;
    vm.prototype_of(id)
}

pub(super) fn has(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "has")?;
    let key = key_arg(vm, args)?;
    vm.has_property_checked(id, key).map(JsValue::Bool)
}

pub(super) fn is_extensible(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "isExtensible")?;
    vm.is_extensible_checked(id).map(JsValue::Bool)
}

pub(super) fn own_keys(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "ownKeys")?;
    let mut keys = vm.own_keys_checked(id, false)?;
    // an array's `length` follows its indices
    if matches!(
        vm.object(id).map(|o| &o.class),
        Some(ObjectClass::Array | ObjectClass::Arguments)
    ) {
        let at = keys
            .iter()
            .take_while(|key| matches!(key, PropertyKey::Index(_)))
            .count();
        keys.insert(at, PropertyKey::Atom(StaticAtom::Length.id()));
    }
    vm.tracker().check_allocation(keys.len().saturating_mul(64))?;
    let values = keys.into_iter().map(|key| vm.key_to_value(key)).collect();
    vm.new_array(values)
}

pub(super) fn prevent_extensions(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "preventExtensions")?;
    vm.prevent_extensions_checked(id).map(JsValue::Bool)
}

pub(super) fn set(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "set")?;
    let key = key_arg(vm, args)?;
    let value = arg(args, 2).clone_with_heap(&vm.session.heap);
    let receiver = if args.len() > 3 { arg(args, 3) } else { arg(args, 0) };
    vm.try_set(id, key, value, receiver).map(JsValue::Bool)
}

pub(super) fn set_prototype_of(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = target_arg(vm, args, "setPrototypeOf")?;
    let proto = match arg(args, 1) {
        JsValue::Ref(proto) => Some(*proto),
        JsValue::Null => None,
        other => {
            let shown = vm.inspect_short(other)?;
            return Err(vm.type_error(&format!("Object prototype may only be an Object or null: {shown}")));
        }
    };
    vm.set_prototype_checked(id, proto).map(JsValue::Bool)
}
