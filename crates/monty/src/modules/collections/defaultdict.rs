//! Runtime behaviour for `collections.defaultdict`.
//!
//! A defaultdict is a `dict` tagged with a defaultdict [`DictKind`](crate::types::DictKind),
//! carrying its `default_factory`. The only behavioural addition is the
//! missing-key hook below; everything else is the inherited dict surface.

use crate::{
    args::ArgValues,
    bytecode::VM,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::HeapObjectRead,
    types::Dict,
    value::Value,
};

/// Implements `defaultdict.__missing__(key)` — the hook a missing-key access
/// invokes: if a `default_factory` is set, call it, insert `key -> factory()`,
/// and return the value; otherwise raise `KeyError`.
///
/// Shared by the getitem miss path (`Value::py_getitem`) and the explicit
/// `__missing__` method. The factory runs via `VM::evaluate_function`, so a
/// factory that performs external/OS calls is unsupported (documented).
pub(crate) fn defaultdict_missing<'h>(
    dict: &mut HeapObjectRead<'h, Dict>,
    key: &Value,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let factory = dict.get(vm.heap).default_factory().map(|f| f.clone_with_heap(vm.heap));
    let Some(factory) = factory else {
        return Err(ExcType::key_error(key, vm));
    };
    let value = match vm.evaluate_function(&factory, ArgValues::Empty) {
        Ok(value) => value,
        Err(e) => {
            factory.drop_with(vm);
            return Err(e);
        }
    };
    factory.drop_with(vm);

    // Insert only if `key` is still absent, matching CPython's
    // `PyDict_SetDefault` in `defaultdict.__missing__`: if a re-entrant
    // `default_factory` already populated `key`, keep and return that value.
    dict.set_default(key.clone_with_heap(vm.heap), value, vm)
}
