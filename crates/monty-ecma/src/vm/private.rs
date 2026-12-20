//! Private class members (`#x`): own properties keyed by a private symbol,
//! reached only through the class's code. They skip proxies and the
//! prototype chain, and `own_keys` never lists them.

use std::mem;

use super::Vm;
use crate::{
    error::RunResult,
    heap::{HeapId, PropFlags, PropertyKey, Slot},
    intern::SymbolId,
    string::JsString,
    value::JsValue,
};

/// What an object holds under a private name.
enum Found {
    Data { writable: bool },
    Accessor { getter: JsValue, setter: JsValue },
    Missing,
}

impl Vm<'_> {
    /// The private name `key` holds, if it is one.
    pub(crate) fn private_symbol(&self, key: &JsValue) -> Option<SymbolId> {
        match key {
            JsValue::Symbol(symbol) if self.session.interns.is_private(*symbol) => Some(*symbol),
            _ => None,
        }
    }

    /// Whether `key` is a private name, which `Object.freeze` and friends leave alone.
    pub(crate) fn is_private_key(&self, key: PropertyKey) -> bool {
        matches!(key, PropertyKey::Symbol(symbol) if self.session.interns.is_private(symbol))
    }

    /// The private names `object` holds.
    pub(crate) fn private_keys(&self, object: HeapId) -> Vec<PropertyKey> {
        self.object(object).map_or_else(Vec::new, |o| {
            o.props
                .keys()
                .copied()
                .filter(|key| self.is_private_key(*key))
                .collect()
        })
    }

    /// `obj.#x`.
    pub(crate) fn private_get(&mut self, object: &JsValue, symbol: SymbolId) -> RunResult<JsValue> {
        let key = PropertyKey::Symbol(symbol);
        if let JsValue::Ref(id) = object
            && let Some(Slot::Data { value, .. }) = self.object(*id).and_then(|o| o.props.get(&key))
        {
            return Ok(value.clone_with_heap(&self.session.heap));
        }
        match self.find_private(object, symbol) {
            Found::Accessor {
                getter: JsValue::Undefined,
                setter,
            } => {
                setter.drop_with(&mut self.session.heap);
                let name = self.private_name(symbol);
                Err(self.type_error(&format!("'{name}' was defined without a getter")))
            }
            Found::Accessor { getter, setter } => {
                setter.drop_with(&mut self.session.heap);
                self.call(getter, object.clone_with_heap(&self.session.heap), Vec::new())
            }
            Found::Data { .. } | Found::Missing => {
                let name = self.private_name(symbol);
                Err(self.type_error(&format!(
                    "Cannot read private member {name} from an object whose class did not declare it"
                )))
            }
        }
    }

    /// `obj.#x = value`.
    pub(crate) fn private_set(&mut self, object: &JsValue, symbol: SymbolId, value: JsValue) -> RunResult<()> {
        let name = self.private_name(symbol);
        match self.find_private(object, symbol) {
            Found::Data { writable: true } => {
                let JsValue::Ref(id) = object else {
                    unreachable!("found on an object")
                };
                let old = match self
                    .object_mut(*id)
                    .and_then(|o| o.props.get_mut(&PropertyKey::Symbol(symbol)))
                {
                    Some(Slot::Data { value: slot, .. }) => mem::replace(slot, value),
                    _ => value,
                };
                old.drop_with(&mut self.session.heap);
                Ok(())
            }
            Found::Data { writable: false } => {
                value.drop_with(&mut self.session.heap);
                Err(self.type_error(&format!("Private method '{name}' is not writable")))
            }
            Found::Accessor {
                getter,
                setter: JsValue::Undefined,
            } => {
                getter.drop_with(&mut self.session.heap);
                value.drop_with(&mut self.session.heap);
                Err(self.type_error(&format!("'{name}' was defined without a setter")))
            }
            Found::Accessor { getter, setter } => {
                getter.drop_with(&mut self.session.heap);
                let result = self.call(setter, object.clone_with_heap(&self.session.heap), vec![value])?;
                result.drop_with(&mut self.session.heap);
                Ok(())
            }
            Found::Missing => {
                value.drop_with(&mut self.session.heap);
                Err(self.type_error(&format!(
                    "Cannot write private member {name} to an object whose class did not declare it"
                )))
            }
        }
    }

    /// Adds a private field (or, `method` set, a read-only private method) to `object`.
    pub(crate) fn private_define(
        &mut self,
        object: HeapId,
        symbol: SymbolId,
        value: JsValue,
        method: bool,
    ) -> RunResult<()> {
        let key = PropertyKey::Symbol(symbol);
        if self.object(object).is_some_and(|o| o.props.contains_key(&key)) {
            value.drop_with(&mut self.session.heap);
            let name = self.private_name(symbol);
            return Err(self.type_error(&format!("Cannot initialize {name} twice on the same object")));
        }
        let flags = if method {
            PropFlags::HIDDEN.read_only()
        } else {
            PropFlags::HIDDEN
        };
        self.define_with_flags(object, key, value, flags);
        Ok(())
    }

    /// `#x in obj`.
    pub(crate) fn private_has(&mut self, object: &JsValue, symbol: SymbolId) -> RunResult<bool> {
        let JsValue::Ref(id) = object else {
            let name = self.private_name(symbol);
            let shown = self.coerce_string(object)?.to_string_lossy();
            return Err(self.type_error(&format!("Cannot use 'in' operator to search for '{name}' in {shown}")));
        };
        Ok(self
            .object(*id)
            .is_some_and(|o| o.props.contains_key(&PropertyKey::Symbol(symbol))))
    }

    fn find_private(&self, object: &JsValue, symbol: SymbolId) -> Found {
        let JsValue::Ref(id) = object else {
            return Found::Missing;
        };
        match self.object(*id).and_then(|o| o.props.get(&PropertyKey::Symbol(symbol))) {
            Some(Slot::Data { flags, .. }) => Found::Data {
                writable: flags.writable(),
            },
            Some(Slot::Accessor { getter, setter, .. }) => Found::Accessor {
                getter: getter.clone_with_heap(&self.session.heap),
                setter: setter.clone_with_heap(&self.session.heap),
            },
            None => Found::Missing,
        }
    }

    /// The source name of a private symbol, `#x`.
    fn private_name(&self, symbol: SymbolId) -> String {
        self.session
            .interns
            .symbol(symbol)
            .description
            .as_ref()
            .map_or_default(JsString::to_string_lossy)
    }
}
