//! The session's native, vendored and file modules. Host modules are not cached.

use std::collections::BTreeMap;

use crate::{
    heap::{ContainsHeap, DropWithContext, Heap, HeapData, HeapId},
    intern::StringId,
    value::Value,
};

/// Modules imported in this session, by canonical dotted name. Every `HeapId` is owned.
/// File modules are cached before their body runs, so circular imports see the partial
/// module. A failed import removes the entry so the next import retries.
// TODO: back a live `sys.modules` dict with this, and add `importlib.reload`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ModuleCache(BTreeMap<String, CachedModule>);

/// A cached module, and whether its body is still running.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CachedModule {
    module: HeapId,
    initializing: bool,
    // TODO: move this ID to FileModule. Reclaiming source text also requires
    // compiled code to keep its traceback source alive independently of the module.
    /// Interned filename and source of this particular load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<StringId>,
}

impl ModuleCache {
    /// Whether no module is cached.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether any cached module came from a file, including vendored source.
    pub fn has_file_modules(&self, heap: &Heap) -> bool {
        self.0.values().any(|cached| is_file_module(heap, cached.module))
    }

    /// Whether `name` identifies a cached file module.
    pub fn is_file_module_cached(&self, name: &str, heap: &Heap) -> bool {
        self.get_id(name).is_some_and(|id| is_file_module(heap, id))
    }

    /// An owned reference to the module cached as `name`.
    pub fn get(&self, name: &str, heap: &impl ContainsHeap) -> Option<Value> {
        self.0.get(name).map(|cached| {
            heap.heap().inc_ref(cached.module);
            Value::Ref(cached.module)
        })
    }

    /// The module cached as `name`, borrowed.
    pub fn get_id(&self, name: &str) -> Option<HeapId> {
        self.0.get(name).map(|cached| cached.module)
    }

    /// Caches a fully initialized native module, taking a reference to it.
    pub fn insert_native(&mut self, name: &str, module: HeapId, heap: &mut impl ContainsHeap) {
        self.insert(name.to_owned(), module, false, heap);
    }

    /// Caches a file module before its body runs, taking a reference to it.
    pub fn insert_file(&mut self, name: String, module: HeapId, heap: &mut impl ContainsHeap) {
        self.insert(name, module, true, heap);
    }

    fn insert(&mut self, name: String, module: HeapId, initializing: bool, heap: &mut impl ContainsHeap) {
        heap.heap().inc_ref(module);
        let cached = CachedModule {
            module,
            initializing,
            source: None,
        };
        if let Some(old) = self.0.insert(name, cached) {
            heap.dec_ref(old.module);
        }
    }

    /// Records the source only after the module's body has been compiled.
    pub fn set_source(&mut self, name: &str, source: StringId) {
        self.0.get_mut(name).expect("module just cached").source = Some(source);
    }

    /// Source of the cached load, if recorded by its producer.
    pub fn source(&self, name: &str) -> Option<StringId> {
        self.0.get(name)?.source
    }

    /// Whether `module`, cached as `name`, is still running its body.
    pub fn is_initializing(&self, name: &str, module: HeapId) -> bool {
        self.0
            .get(name)
            .is_some_and(|cached| cached.module == module && cached.initializing)
    }

    /// Marks `name` initialised once `module`'s body has returned.
    pub fn finish(&mut self, name: &str, module: HeapId) {
        if let Some(cached) = self.0.get_mut(name)
            && cached.module == module
        {
            cached.initializing = false;
        }
    }

    /// Forgets `name` if it still caches `module`, whose body raised.
    pub fn remove_failed(&mut self, name: &str, module: HeapId, heap: &mut impl ContainsHeap) {
        if self.0.get(name).is_some_and(|cached| cached.module == module) {
            self.0.remove(name);
            heap.dec_ref(module);
        }
    }

    /// Forgets every module whose body never finished, when the execution
    /// running it is abandoned, so the next import runs the file again.
    pub fn remove_unfinished(&mut self, heap: &mut impl ContainsHeap) {
        self.0.retain(|_, cached| {
            if cached.initializing {
                heap.dec_ref(cached.module);
            }
            !cached.initializing
        });
    }
}

/// A file module has its own globals dict, even in dumps that omit the source ID.
fn is_file_module(heap: &Heap, id: HeapId) -> bool {
    matches!(heap.get(id), HeapData::Module(module) if module.namespace().is_some())
}

impl<C: ContainsHeap> DropWithContext<C> for ModuleCache {
    fn drop_with(self, ctx: &mut C) {
        for cached in self.0.into_values() {
            ctx.dec_ref(cached.module);
        }
        // drop-lint: ignore drop ModuleCache -- TODO: triage
    }
}
