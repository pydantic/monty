//! Heap-local string identities for compiled code shared across executions.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

use super::VM;
use crate::{
    exception_private::RunResult,
    heap::{ContainsHeap, DropWithContext, HeapId, HeapReader},
    intern::StringId,
    value::Value,
};

/// Each cache owns the strings loaded by its code. The module cache lasts one feed;
/// the function cache lasts as long as the session's append-only function table.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct StringConstants {
    entries: RefCell<BTreeMap<u64, Value>>,
    /// A loop often reloads one literal. Its ID is borrowed from `entries`, which never evicts.
    #[serde(skip)]
    last: Cell<Option<(u64, HeapId)>>,
}

impl VM<'_> {
    /// Function IDs are stable across feeds. Each new module starts numbering literals at zero.
    pub(super) fn load_string(&self, index: u16) -> RunResult<Value> {
        let frame = &self.current_frame;
        let (cache, key) = match frame.function_id {
            Some(id) => (self.function_strings, ((id.index() as u64) << 16) | u64::from(index)),
            None => (&self.module_strings, u64::from(index)),
        };
        cache.get(key, self.heap, || frame.code.string_literal(index))
    }

    /// Expose a compiler name as the same Python string an equal literal would load.
    pub(crate) fn name_string(&self, id: StringId) -> RunResult<Value> {
        let text = self.interns.get_str(id);
        if let Some(value) = Value::compact_interned_str(text) {
            Ok(value)
        } else {
            // The high bit separates names from (u32 function ID, u16 literal index) pairs.
            let key = (1 << 63) | u64::from(id.raw());
            self.function_strings.get(key, self.heap, || text)
        }
    }
}

impl StringConstants {
    /// A hit needs neither the text nor its hash.
    fn get<'a>(&self, key: u64, heap: &HeapReader<'_>, text: impl FnOnce() -> &'a str) -> RunResult<Value> {
        if let Some((previous, id)) = self.last.get()
            && previous == key
        {
            heap.inc_ref(id);
            return Ok(Value::Ref(id));
        }
        let mut entries = self.entries.borrow_mut();
        let value = if let Some(value) = entries.get(&key) {
            value.clone_with_heap(heap)
        } else {
            let value = Value::intern_string(text(), None, heap)?;
            entries.insert(key, value.clone_with_heap(heap));
            value
        };
        if let Value::Ref(id) = value {
            self.last.set(Some((key, id)));
        }
        Ok(value)
    }
}

impl<C: ContainsHeap> DropWithContext<C> for StringConstants {
    fn drop_with(self, ctx: &mut C) {
        for value in self.entries.into_inner().into_values() {
            value.drop_with(ctx);
        }
    }
}
