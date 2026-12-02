//! Implementation of Python's `builtins` module.
//!
//! Stdlib code imports it to reach a builtin its own module shadows
//! (`reprlib` calls `builtins.repr`; `enum` does `import builtins as bltns`).
//! The module is an ordinary one, filled from the same table bare builtin names
//! resolve from. Monty resolves those names from that fixed table, not from this
//! module, so it is read-only like every bundled module; see `limitations/builtins.md`.

use strum::VariantNames;

use crate::{
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::VM,
    exception_private::ExcType,
    intern::{LegacyIteratorMode, StaticStrings},
    types::{Module, Type},
    value::Value,
};

/// Creates the `builtins` module holding every builtin Monty implements.
///
/// It has no `__all__`, as in CPython, so `from builtins import *` binds every public name.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::Builtins, vm.interns);
    for name in builtin_names() {
        if let Some(value) = builtin_value(name, vm.interns.legacy_iterator_mode) {
            module.set_attr_runtime(name, value, vm);
        }
    }
    module
}

/// Every candidate builtin name: the keyword constants, `__debug__`, and each
/// builtin function, exception and type name. Unresolvable ones are skipped.
fn builtin_names() -> impl Iterator<Item = &'static str> {
    ["True", "False", "None", "Ellipsis", "NotImplemented", "__debug__"]
        .into_iter()
        .chain(BuiltinsFunctions::VARIANTS.iter().copied())
        .chain(ExcType::VARIANTS.iter().copied())
        .chain(Type::ALL.iter().filter_map(|ty| ty.builtin_name()))
}

/// The value bare `name` resolves to as a builtin, or `None` if it is not one.
///
/// Dotted names are refused: some internal callables and module exceptions parse
/// under names like `object.__setattr__` or `json.JSONDecodeError`, which no bare name can spell.
fn builtin_value(name: &str, mode: Option<LegacyIteratorMode>) -> Option<Value> {
    match name {
        "True" | "__debug__" => Some(Value::Bool(true)),
        "False" => Some(Value::Bool(false)),
        "None" => Some(Value::None),
        _ if name.contains('.') => None,
        _ => Builtins::value_from_name(name, mode),
    }
}
