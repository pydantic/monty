//! `Proxy` objects. Each internal operation asks the handler for its trap
//! and forwards to the target when there is none. Internal paths that cannot
//! run code (`own_keys`, `has_own_id`, `get_prototype`) forward to the
//! target without consulting traps.

use super::{MAX_REENTRANCY, Vm};
use crate::{
    builtins::{
        function::array_like_to_vec,
        key,
        object::{define_own_property, describe_property},
    },
    error::{RunResult, Throw},
    heap::{HeapId, JsHeapData, JsObject, ObjectClass, PropertyKey, ProxyData, Slot},
    intern::StaticAtom,
    value::JsValue,
};

/// A trap lookup: the target and handler (owned references) and the trap, if the handler has one.
struct Trap {
    target: JsValue,
    handler: JsValue,
    function: Option<JsValue>,
}

impl Vm<'_> {
    /// `new Proxy(target, handler)` for two objects.
    pub(crate) fn new_proxy(&mut self, target: HeapId, handler: HeapId) -> HeapId {
        let callable = self.is_callable_id(target);
        let constructor = self.is_constructor_value(&JsValue::Ref(target));
        self.session.heap.inc_ref(target);
        self.session.heap.inc_ref(handler);
        self.session.heap.allocate(JsHeapData::Object(JsObject::with_class(
            None,
            ObjectClass::Proxy(Box::new(ProxyData {
                target: Some(target),
                handler: Some(handler),
                callable,
                constructor,
            })),
        )))
    }

    /// Whether `id` is a proxy, revoked or not.
    pub(crate) fn is_proxy(&self, id: HeapId) -> bool {
        matches!(self.object(id).map(|o| &o.class), Some(ObjectClass::Proxy(_)))
    }

    /// The object behind any chain of proxies, for paths that cannot run traps;
    /// a revoked proxy stands for itself.
    pub(crate) fn proxy_target_deep(&self, mut id: HeapId) -> HeapId {
        while let Some(ObjectClass::Proxy(data)) = self.object(id).map(|o| &o.class)
            && let Some(target) = data.target
        {
            id = target;
        }
        id
    }

    /// `Proxy.revocable`'s `revoke`: drops the target and handler.
    pub(crate) fn revoke_proxy(&mut self, id: HeapId) {
        let parts = match self.object_mut(id).map(|o| &mut o.class) {
            Some(ObjectClass::Proxy(data)) => [data.target.take(), data.handler.take()],
            _ => [None, None],
        };
        for part in parts.into_iter().flatten() {
            self.session.heap.dec_ref(part);
        }
    }

    /// The handler's `name` trap, or a `TypeError` for a revoked proxy.
    fn proxy_trap(&mut self, id: HeapId, name: &str) -> RunResult<Trap> {
        let parts = match self.object(id).map(|o| &o.class) {
            Some(ObjectClass::Proxy(data)) => data.target.zip(data.handler),
            _ => None,
        };
        let Some((target, handler)) = parts else {
            return Err(self.type_error(&format!("Cannot perform '{name}' on a proxy that has been revoked")));
        };
        self.session.heap.inc_ref(target);
        self.session.heap.inc_ref(handler);
        let (target, handler) = (JsValue::Ref(target), JsValue::Ref(handler));
        let trap_key = key(self, name);
        let trap = match self.get(&handler, trap_key) {
            Ok(trap) => trap,
            Err(err) => {
                self.drop_all(target, vec![handler]);
                return Err(err);
            }
        };
        let trap = if trap.is_nullish() {
            None
        } else if self.is_callable(&trap) {
            Some(trap)
        } else {
            let shown = self.inspect_short(&trap);
            self.drop_all(target, vec![handler, trap]);
            return Err(self.type_error(&format!("{} is not a function", shown?)));
        };
        Ok(Trap {
            target,
            handler,
            function: trap,
        })
    }

    /// Calls a trap and reads its result's truthiness.
    fn call_trap_bool(&mut self, trap: JsValue, handler: JsValue, args: Vec<JsValue>) -> RunResult<bool> {
        let result = self.call(trap, handler, args)?;
        let truthy = self.to_boolean(&result);
        result.drop_with(&mut self.session.heap);
        Ok(truthy)
    }

    /// The `TypeError` for a trap that reported failure.
    pub(crate) fn falsish_trap(&mut self, trap: &str, key: Option<PropertyKey>) -> Throw {
        match key {
            Some(key) => {
                let shown = self.key_display(key);
                self.type_error(&format!(
                    "'{trap}' on proxy: trap returned falsish for property '{shown}'"
                ))
            }
            None => self.type_error(&format!("'{trap}' on proxy: trap returned falsish")),
        }
    }

    /// `[[Get]]` on a proxy.
    pub(crate) fn proxy_get(&mut self, id: HeapId, key: PropertyKey, receiver: &JsValue) -> RunResult<JsValue> {
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "get")?;
        if let Some(trap) = trap {
            let name = self.key_to_value(key);
            let receiver = receiver.clone_with_heap(&self.session.heap);
            self.call(trap, handler, vec![target, name, receiver])
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.get_from(target_id, key, receiver));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[Set]]` on a proxy, consuming `value`: whether it succeeded.
    pub(crate) fn proxy_set(
        &mut self,
        id: HeapId,
        key: PropertyKey,
        value: JsValue,
        receiver: &JsValue,
    ) -> RunResult<bool> {
        let trap = match self.proxy_trap(id, "set") {
            Ok(trap) => trap,
            Err(err) => {
                value.drop_with(&mut self.session.heap);
                return Err(err);
            }
        };
        let Trap {
            target,
            handler,
            function: trap,
        } = trap;
        if let Some(trap) = trap {
            let name = self.key_to_value(key);
            let receiver = receiver.clone_with_heap(&self.session.heap);
            self.call_trap_bool(trap, handler, vec![target, name, value, receiver])
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.try_set(target_id, key, value, receiver));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// Defines a data property on a proxy that is a `[[Set]]`'s receiver.
    pub(crate) fn proxy_define_value(&mut self, id: HeapId, key: PropertyKey, value: JsValue) -> RunResult<()> {
        let trap = match self.proxy_trap(id, "defineProperty") {
            Ok(trap) => trap,
            Err(err) => {
                value.drop_with(&mut self.session.heap);
                return Err(err);
            }
        };
        let Trap {
            target,
            handler,
            function: trap,
        } = trap;
        let JsValue::Ref(target_id) = target else {
            unreachable!("a proxy target is an object")
        };
        if let Some(trap) = trap {
            let descriptor = self.new_object();
            let JsValue::Ref(descriptor_id) = descriptor else {
                unreachable!("an object")
            };
            self.define_data(descriptor_id, PropertyKey::Atom(StaticAtom::Value.id()), value);
            if self
                .own_property_descriptor(target_id, key)?
                .map(|d| d.drop_with(&mut self.session.heap))
                .is_none()
            {
                for name in [StaticAtom::Writable, StaticAtom::Enumerable, StaticAtom::Configurable] {
                    self.define_data(descriptor_id, PropertyKey::Atom(name.id()), JsValue::Bool(true));
                }
            }
            let name = self.key_to_value(key);
            if self.call_trap_bool(trap, handler, vec![target, name, descriptor])? {
                Ok(())
            } else {
                Err(self.falsish_trap("defineProperty", Some(key)))
            }
        } else {
            handler.drop_with(&mut self.session.heap);
            let result = if self.is_proxy(target_id) {
                self.proxy_define_value(target_id, key, value)
            } else {
                self.set_own(target_id, key, value)
            };
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[HasProperty]]`, running proxy traps along the chain.
    pub(crate) fn has_property_checked(&mut self, object: HeapId, key: PropertyKey) -> RunResult<bool> {
        let mut current = object;
        loop {
            if self.is_proxy(current) {
                return self.proxy_has(current, key);
            }
            let Some(object) = self.object(current) else {
                return Ok(false);
            };
            if self.has_own(object, key) {
                return Ok(true);
            }
            match object.proto {
                Some(proto) => current = proto,
                None => return Ok(false),
            }
        }
    }

    fn proxy_has(&mut self, id: HeapId, key: PropertyKey) -> RunResult<bool> {
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "has")?;
        if let Some(trap) = trap {
            let name = self.key_to_value(key);
            self.call_trap_bool(trap, handler, vec![target, name])
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.has_property_checked(target_id, key));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[Delete]]` on a proxy: whether it succeeded.
    pub(crate) fn proxy_delete(&mut self, id: HeapId, key: PropertyKey) -> RunResult<bool> {
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "deleteProperty")?;
        if let Some(trap) = trap {
            let name = self.key_to_value(key);
            self.call_trap_bool(trap, handler, vec![target, name])
        } else {
            handler.drop_with(&mut self.session.heap);
            let result = self.forward(|vm| vm.delete(&target, key));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[OwnPropertyKeys]]`, running proxy traps; with `enumerable_only`,
    /// the enumerable string keys as `Object.keys` lists them.
    pub(crate) fn own_keys_checked(&mut self, id: HeapId, enumerable_only: bool) -> RunResult<Vec<PropertyKey>> {
        if !self.is_proxy(id) {
            return Ok(self.own_keys(id, enumerable_only));
        }
        let keys = self.proxy_own_keys(id)?;
        if !enumerable_only {
            return Ok(keys);
        }
        let mut out = Vec::new();
        for key in keys {
            if matches!(key, PropertyKey::Symbol(_)) {
                continue;
            }
            if let Some(descriptor) = self.own_property_descriptor(id, key)? {
                let enumerable = self.get_atom(&descriptor, StaticAtom::Enumerable.id());
                descriptor.drop_with(&mut self.session.heap);
                let enumerable = enumerable?;
                if self.to_boolean(&enumerable) {
                    out.push(key);
                }
                enumerable.drop_with(&mut self.session.heap);
            }
        }
        Ok(out)
    }

    fn proxy_own_keys(&mut self, id: HeapId) -> RunResult<Vec<PropertyKey>> {
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "ownKeys")?;
        if let Some(trap) = trap {
            let result = self.call(trap, handler, vec![target])?;
            if !result.is_object() {
                let shown = self.inspect_short(&result);
                result.drop_with(&mut self.session.heap);
                return Err(self.type_error(&format!("CreateListFromArrayLike called on non-object: {}", shown?)));
            }
            let items = array_like_to_vec(self, result)?;
            let mut keys = Vec::with_capacity(items.len());
            let mut items = items.into_iter();
            while let Some(item) = items.next() {
                if matches!(item, JsValue::Atom(_) | JsValue::Str(_) | JsValue::Symbol(_)) {
                    keys.push(self.coerce_key(item)?);
                } else {
                    let shown = self.inspect_short(&item);
                    item.drop_with(&mut self.session.heap);
                    for rest in items {
                        rest.drop_with(&mut self.session.heap);
                    }
                    return Err(self.type_error(&format!("{} is not a valid property name", shown?)));
                }
            }
            Ok(keys)
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.own_keys_checked(target_id, false));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[GetOwnProperty]]` as a descriptor object, running proxy traps.
    pub(crate) fn own_property_descriptor(&mut self, id: HeapId, key: PropertyKey) -> RunResult<Option<JsValue>> {
        if !self.is_proxy(id) {
            return describe_property(self, id, key);
        }
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "getOwnPropertyDescriptor")?;
        if let Some(trap) = trap {
            let name = self.key_to_value(key);
            let result = self.call(trap, handler, vec![target, name])?;
            match result {
                JsValue::Undefined => Ok(None),
                ref value if value.is_object() => Ok(Some(result)),
                other => {
                    other.drop_with(&mut self.session.heap);
                    let shown = self.key_display(key);
                    Err(self.type_error(&format!(
                        "'getOwnPropertyDescriptor' on proxy: trap returned neither object nor undefined for property '{shown}'"
                    )))
                }
            }
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.own_property_descriptor(target_id, key));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// Whether `key` is an own property, running proxy traps.
    pub(crate) fn has_own_checked(&mut self, id: HeapId, key: PropertyKey) -> RunResult<bool> {
        if !self.is_proxy(id) {
            return Ok(self.has_own_id(id, key));
        }
        Ok(self
            .own_property_descriptor(id, key)?
            .map(|descriptor| descriptor.drop_with(&mut self.session.heap))
            .is_some())
    }

    /// `[[DefineOwnProperty]]` on a proxy from a descriptor object: whether it succeeded.
    pub(crate) fn proxy_define_property(
        &mut self,
        id: HeapId,
        key: PropertyKey,
        descriptor: &JsValue,
    ) -> RunResult<bool> {
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "defineProperty")?;
        if let Some(trap) = trap {
            let name = self.key_to_value(key);
            let descriptor = descriptor.clone_with_heap(&self.session.heap);
            self.call_trap_bool(trap, handler, vec![target, name, descriptor])
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = define_own_property(self, target_id, key, descriptor);
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[GetPrototypeOf]]` as an owned value (`null` for none), running proxy traps.
    pub(crate) fn prototype_of(&mut self, id: HeapId) -> RunResult<JsValue> {
        if !self.is_proxy(id) {
            return Ok(match self.get_prototype(id) {
                Some(proto) => {
                    self.session.heap.inc_ref(proto);
                    JsValue::Ref(proto)
                }
                None => JsValue::Null,
            });
        }
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "getPrototypeOf")?;
        if let Some(trap) = trap {
            let result = self.call(trap, handler, vec![target])?;
            if result.is_object() || result == JsValue::Null {
                Ok(result)
            } else {
                result.drop_with(&mut self.session.heap);
                Err(self.type_error("'getPrototypeOf' on proxy: trap returned neither object nor null"))
            }
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.prototype_of(target_id));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[SetPrototypeOf]]`: whether it succeeded (a cycle or a fixed object refuses).
    pub(crate) fn set_prototype_checked(&mut self, id: HeapId, proto: Option<HeapId>) -> RunResult<bool> {
        if !self.is_proxy(id) {
            let mut current = proto;
            while let Some(ancestor) = current {
                if ancestor == id {
                    return Ok(false);
                }
                current = self.get_prototype(ancestor);
            }
            if self.object(id).is_some_and(|o| !o.extensible && o.proto != proto) {
                return Ok(false);
            }
            self.set_prototype(id, proto);
            return Ok(true);
        }
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "setPrototypeOf")?;
        if let Some(trap) = trap {
            let proto = proto.map_or(JsValue::Null, |proto| {
                self.session.heap.inc_ref(proto);
                JsValue::Ref(proto)
            });
            self.call_trap_bool(trap, handler, vec![target, proto])
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.set_prototype_checked(target_id, proto));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[IsExtensible]]`, running proxy traps.
    pub(crate) fn is_extensible_checked(&mut self, id: HeapId) -> RunResult<bool> {
        if !self.is_proxy(id) {
            return Ok(self.object(id).is_some_and(|o| o.extensible));
        }
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "isExtensible")?;
        if let Some(trap) = trap {
            self.call_trap_bool(trap, handler, vec![target])
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.is_extensible_checked(target_id));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[PreventExtensions]]`: whether it succeeded.
    pub(crate) fn prevent_extensions_checked(&mut self, id: HeapId) -> RunResult<bool> {
        if !self.is_proxy(id) {
            if let Some(object) = self.object_mut(id) {
                object.extensible = false;
            }
            return Ok(true);
        }
        let Trap {
            target,
            handler,
            function: trap,
        } = self.proxy_trap(id, "preventExtensions")?;
        if let Some(trap) = trap {
            self.call_trap_bool(trap, handler, vec![target])
        } else {
            handler.drop_with(&mut self.session.heap);
            let JsValue::Ref(target_id) = target else {
                unreachable!("a proxy target is an object")
            };
            let result = self.forward(|vm| vm.prevent_extensions_checked(target_id));
            target.drop_with(&mut self.session.heap);
            result
        }
    }

    /// `[[Call]]` on a proxy, consuming `this` and `args`.
    pub(crate) fn proxy_call(&mut self, id: HeapId, this: JsValue, args: Vec<JsValue>) -> RunResult<JsValue> {
        let trap = match self.proxy_trap(id, "apply") {
            Ok(trap) => trap,
            Err(err) => {
                self.drop_all(this, args);
                return Err(err);
            }
        };
        let Trap {
            target,
            handler,
            function: trap,
        } = trap;
        if let Some(trap) = trap {
            let list = match self.new_array(args) {
                Ok(list) => list,
                Err(err) => {
                    self.drop_all(trap, vec![handler, target, this]);
                    return Err(err);
                }
            };
            self.call(trap, handler, vec![target, this, list])
        } else {
            handler.drop_with(&mut self.session.heap);
            self.forward(|vm| vm.call(target, this, args))
        }
    }

    /// `[[Construct]]` on a proxy, consuming `args` and `new_target`.
    pub(crate) fn proxy_construct(
        &mut self,
        id: HeapId,
        args: Vec<JsValue>,
        new_target: JsValue,
    ) -> RunResult<JsValue> {
        let trap = match self.proxy_trap(id, "construct") {
            Ok(trap) => trap,
            Err(err) => {
                self.drop_all(new_target, args);
                return Err(err);
            }
        };
        let Trap {
            target,
            handler,
            function: trap,
        } = trap;
        if let Some(trap) = trap {
            let list = match self.new_array(args) {
                Ok(list) => list,
                Err(err) => {
                    self.drop_all(trap, vec![handler, target, new_target]);
                    return Err(err);
                }
            };
            let result = self.call(trap, handler, vec![target, list, new_target])?;
            if result.is_object() {
                Ok(result)
            } else {
                result.drop_with(&mut self.session.heap);
                Err(self.type_error("proxy [[Construct]] must return an object"))
            }
        } else {
            handler.drop_with(&mut self.session.heap);
            self.forward(|vm| vm.construct_with(target, args, new_target))
        }
    }

    /// Runs a proxy's forwarding to its target, counted against the native
    /// nesting limit so a long proxy chain throws instead of exhausting the stack.
    fn forward<T>(&mut self, body: impl FnOnce(&mut Self) -> RunResult<T>) -> RunResult<T> {
        if self.native_depth >= MAX_REENTRANCY {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.native_depth += 1;
        let result = body(self);
        self.native_depth -= 1;
        result
    }

    /// `[[Set]]` that reports failure instead of throwing, consuming `value`:
    /// `Reflect.set` and a proxy without a `set` trap.
    pub(crate) fn try_set(
        &mut self,
        start: HeapId,
        key: PropertyKey,
        value: JsValue,
        receiver: &JsValue,
    ) -> RunResult<bool> {
        if self.is_proxy(start) {
            return self.proxy_set(start, key, value, receiver);
        }
        if self.set_would_fail(start, key, receiver) {
            value.drop_with(&mut self.session.heap);
            return Ok(false);
        }
        self.set_with_receiver(start, key, value, receiver)?;
        Ok(true)
    }

    /// Whether an ordinary `[[Set]]` from `start` would be refused; a proxy
    /// on the chain decides for itself.
    fn set_would_fail(&self, start: HeapId, key: PropertyKey, receiver: &JsValue) -> bool {
        let mut current = start;
        while let Some(object) = self.object(current) {
            if matches!(object.class, ObjectClass::Proxy(_) | ObjectClass::Module(_)) {
                return matches!(object.class, ObjectClass::Module(_));
            }
            match object.props.get(&key) {
                Some(Slot::Data { flags, .. }) if !flags.writable() => return true,
                Some(Slot::Data { .. }) => break,
                Some(Slot::Accessor { setter, .. }) => return setter.is_nullish(),
                None => match object.proto {
                    Some(proto) => current = proto,
                    None => break,
                },
            }
        }
        let JsValue::Ref(receiver) = receiver else {
            return true;
        };
        let Some(object) = self.object(*receiver) else {
            return true;
        };
        if let (ObjectClass::Array | ObjectClass::Arguments, PropertyKey::Index(index)) = (&object.class, key) {
            let exists = (index as usize) < object.elements.len();
            return (object.frozen_elements && exists) || (!exists && !object.extensible);
        }
        match object.props.get(&key) {
            Some(Slot::Data { flags, .. }) => !flags.writable(),
            Some(Slot::Accessor { .. }) => *receiver != start,
            None => !object.extensible && !self.has_own(object, key),
        }
    }
}
