//! Imports of modules from `.py` files.
//!
//! A vendored CPython module (see `modules::vendored`) is compiled from the
//! source embedded in the binary, with no OS call.
//! Any other import the sandbox neither provides nor caches is one `import` OS call
//! carrying the module's dotted name and the directories its file may be in:
//! the working directory for a top-level name, the package's `__path__` for a
//! submodule. The host does the whole search, checking its own modules first
//! as CPython checks built-in modules before `sys.path`, and answers with a
//! host module, the [`ModuleFile`] it found, or not-found. A found file is
//! compiled and run here as the module, so each module costs one round trip.
//! A relative import names its package by its dots alone (`..`); the package is
//! resolved here from the frame's `__package__`, and its submodules then load by
//! absolute name like any other.

use std::{str::FromStr, sync::Arc};

use monty_types::{
    ExcType, ExtFunctionResult, ImportArgs, MAX_SEARCH_DIRS, ModuleFile, OsFunctionCall, SANDBOX_MODULE_NAMES,
    is_identifier,
};

use super::{
    FrameExit, FrameNamespace, FrameResult, VM,
    namespace::{FrameGlobals, MissingNames},
};
use crate::{
    builtins::eval_exec::{SnippetSource, compile_and_push},
    bytecode::CallResult,
    exception_private::{ExcTypeExt, ExceptionRaise, RunError, RunResult, SimpleException},
    heap::{DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput},
    intern::{StaticStrings, StringId},
    modules::{
        StandardLib,
        vendored::{VENDORED_PREFIX, VendoredSource},
    },
    os_dispatch::PendingEffect,
    prepare::SnippetNames,
    types::{Dict, List, Module, sequence::SequenceItems},
    value::Value,
    virtual_path::posix_join,
};

/// Where a top-level import searches, in order: CPython's `sys.path`.
// TODO(site-packages): configured entries (e.g. a read-only site-packages
// mount from `OsPolicy`), exposed read-only as `sys.path`.
#[derive(Clone, Copy)]
enum SearchEntry {
    /// The working directory, CPython's `''` entry.
    Cwd,
}

/// The search path of a top-level import.
const SEARCH_PATH: &[SearchEntry] = &[SearchEntry::Cwd];

/// What an import raises when the host has no module.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum OnMiss {
    /// `import name` and `import pkg.sub` raise `ModuleNotFoundError`.
    ModuleNotFound,
    /// A deferred dotted child must also be checked for pending descendants.
    LazySubmodule,
    /// An attribute read probing for a submodule named by a lazy `from` declaration.
    AttributeError,
    /// `from pkg import sub` raises `ImportError` naming `pkg`'s file.
    CannotImport {
        /// The parent package's file, for the message.
        origin: String,
        /// Whether the parent's body was still running, which the message points out.
        partial: bool,
    },
}

/// An `import` call in flight, armed as its pending effect: a submodule's
/// suspended instruction does not name the module, and a miss's error depends
/// on the statement.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingImport {
    /// The fully-qualified dotted module name, e.g. `pkg.sub`.
    name: String,
    on_miss: OnMiss,
}

impl PendingImport {
    /// A top-level `import name`, which raises `ModuleNotFoundError` on a miss.
    pub(crate) fn top_level(name: String) -> Self {
        Self {
            name,
            on_miss: OnMiss::ModuleNotFound,
        }
    }

    /// Whether the result must become an attribute on the file package.
    fn binds_lazy_child(&self) -> bool {
        matches!(self.on_miss, OnMiss::LazySubmodule | OnMiss::AttributeError)
    }

    /// Suspends with the `import` call for this module, searching `search_path`.
    fn suspend(self, search_path: Vec<String>) -> CallResult {
        CallResult::OsCallWithEffect {
            call: OsFunctionCall::Import(ImportArgs {
                module: self.name.clone(),
                search_path,
            }),
            effect: PendingEffect::Import(self),
        }
    }
}

/// A file module an import reaches through, read before the search for one of its submodules.
struct FileParent {
    name: String,
    origin: String,
    /// Whether its body is still running, as in a circular import.
    initializing: bool,
    /// Whether it is a vendored CPython module, whose submodules are all vendored too.
    vendored: bool,
    /// The package's `__path__`; `None` for a plain module, which has no submodules.
    search_path: Option<Vec<String>>,
}

impl VM<'_> {
    /// `import name` for a name that is not a native module: the cached or
    /// vendored module, else the host's `import` call, searching [`SEARCH_PATH`].
    pub(super) fn import_top_level(&mut self, name: &str) -> RunResult<CallResult> {
        self.find_module(name.to_owned(), OnMiss::ModuleNotFound, |vm| {
            Some(
                SEARCH_PATH
                    .iter()
                    .map(|entry| match entry {
                        SearchEntry::Cwd => vm.cwd.to_string(),
                    })
                    .collect(),
            )
        })
    }

    /// `from .. import name` and the head of `from ..pkg import name`: the package
    /// `level` dots name, counted up from the frame's `__package__` as CPython does.
    pub(super) fn import_relative_package(&mut self, level: usize) -> RunResult<CallResult> {
        let base = self.relative_base(level)?.to_owned();
        // `exec()` globals can name anything, but only dotted identifiers may reach the host
        if let Some(invalid) = invalid_prefix(&base) {
            return Err(ExcType::module_not_found_error(invalid, None));
        }
        // A built-in (`os`, or the dotted `os.path`) or top-level name loads as `import base` would.
        let static_name = StaticStrings::from_str(&base).ok();
        match base.rsplit_once('.') {
            Some((parent, _)) if static_name.and_then(StandardLib::from_static).is_none() => {
                match self.modules.get(&base, self.heap) {
                    Some(module) => Ok(CallResult::Value(module)),
                    None => self.reimport_package(&base, parent),
                }
            }
            _ => self.import_absolute(&base, static_name),
        }
    }

    /// A dotted package missing from the cache, which a failed import of it removed:
    /// imported again as a submodule of `parent` when that is cached.
    /// CPython would import a missing `parent` too, but one instruction can run only one
    /// import, so an uncached file parent raises `ModuleNotFoundError` naming `base`.
    fn reimport_package(&mut self, base: &str, parent: &str) -> RunResult<CallResult> {
        let Some(parent_module) = self.modules.get_id(parent) else {
            let builtin = StaticStrings::from_str(parent).ok().and_then(StandardLib::from_static);
            return Err(ExcType::module_not_found_error(base, builtin.map(|_| parent)));
        };
        self.import_file_submodule(parent_module, base)
            .unwrap_or_else(|| Err(ExcType::module_not_found_error(base, Some(parent))))
    }

    /// The absolute name of the package `level` dots name from the current frame's package.
    pub(super) fn relative_base(&self, level: usize) -> RunResult<&str> {
        let mut base = self.frame_package()?;
        for _ in 1..level {
            base = base
                .rsplit_once('.')
                .ok_or_else(ExcType::relative_import_beyond_top_level)?
                .0;
        }
        Ok(base)
    }

    /// The package a relative import in the current frame resolves against, as CPython's
    /// `_calc___package__` finds it: `__package__`, else `__name__`, less its last
    /// component unless `__path__` is set. Slot globals (the main script) have none.
    fn frame_package(&self) -> RunResult<&str> {
        let globals = self
            .current_frame
            .namespace
            .as_deref()
            .and_then(FrameNamespace::dict_globals)
            .map(|globals| self.heap.get(globals));
        let Some(HeapData::Dict(globals)) = globals else {
            return Err(ExcType::relative_import_no_parent());
        };
        let get = |key| globals.get_by_str(key, self.heap, self.interns);
        let package = match get("__package__") {
            Some(package) if !matches!(package, Value::None) => package
                .as_str_heap(self.heap, self.interns)
                .ok_or_else(|| SimpleException::new_msg(ExcType::TypeError, "package must be a string"))?,
            _ => {
                let name = get("__name__")
                    .ok_or_else(|| SimpleException::new_msg(ExcType::KeyError, "'__name__' not in globals"))?
                    .as_str_heap(self.heap, self.interns)
                    .ok_or_else(|| SimpleException::new_msg(ExcType::TypeError, "__name__ must be a string"))?;
                match get("__path__") {
                    Some(_) => name,
                    None => name.rsplit_once('.').map_or("", |(parent, _)| parent),
                }
            }
        };
        if package.is_empty() {
            Err(ExcType::relative_import_no_parent())
        } else {
            Ok(package)
        }
    }

    /// `import pkg.sub` past a file module: the cached submodule `name`, else the
    /// host's `import` call searching the package's `__path__`. `None` when
    /// `parent` is not a file module.
    pub(super) fn import_file_submodule(&mut self, parent: HeapId, name: &str) -> Option<RunResult<CallResult>> {
        self.find_file_submodule(parent, name, OnMiss::ModuleNotFound)
    }

    /// Resolves a deferred dotted child, validating any further deferred component.
    pub(super) fn import_lazy_submodule(&mut self, parent: HeapId, name: &str) -> Option<RunResult<CallResult>> {
        self.find_file_submodule(parent, name, OnMiss::LazySubmodule)
    }

    fn find_file_submodule(&mut self, parent: HeapId, name: &str, on_miss: OnMiss) -> Option<RunResult<CallResult>> {
        let parent = self.file_parent(parent)?;
        Some(match parent.search_path {
            None => Err(ExcType::module_not_found_error(name, Some(&parent.name))),
            Some(dirs) => self.find_module(name.to_owned(), on_miss, |_| (!parent.vendored).then_some(dirs)),
        })
    }

    /// An ordinary attribute read can find a submodule proposed by a lazy `from` declaration.
    /// A finder miss stays an attribute miss; an exception in the submodule body propagates.
    pub(super) fn probe_lazy_submodule(&mut self, id: HeapId, child: &str) -> RunResult<Option<CallResult>> {
        let Some(parent) = self.file_parent(id) else {
            return Ok(None);
        };
        let Some(dirs) = parent.search_path else {
            return Ok(None);
        };
        let name = self.copy_lazy_path(&parent.name, child)?;
        self.find_module(name, OnMiss::AttributeError, |_| (!parent.vendored).then_some(dirs))
            .map(Some)
    }

    /// `from pkg import name` where `pkg` has no attribute `name`: for a file
    /// package, its submodule `name`. `None` when `parent` is not a file module.
    pub(super) fn import_file_attr(&mut self, parent: &Value, name_id: StringId) -> Option<RunResult<CallResult>> {
        let parent = self.file_parent(parent.ref_id()?)?;
        let attr = self.interns.get_str(name_id);
        Some(match parent.search_path {
            None => Err(cannot_import(attr, &parent.name, &parent.origin, parent.initializing)),
            Some(dirs) => {
                let name = format!("{}.{attr}", parent.name);
                let on_miss = OnMiss::CannotImport {
                    origin: parent.origin,
                    partial: parent.initializing,
                };
                self.find_module(name, on_miss, |_| (!parent.vendored).then_some(dirs))
            }
        })
    }

    /// Looks up a cached or vendored module before asking the host.
    /// Reserved names and a `None` search path never reach the host.
    fn find_module(
        &mut self,
        name: String,
        on_miss: OnMiss,
        search_path: impl FnOnce(&Self) -> Option<Vec<String>>,
    ) -> RunResult<CallResult> {
        let lazy_child = matches!(on_miss, OnMiss::LazySubmodule);
        if let Some(id) = self.modules.get_id(&name) {
            if self.is_pending_lazy_child(&name) && !self.modules.is_initializing(&name, id) {
                if lazy_child {
                    self.check_lazy_descendant(&name, id)?;
                }
                // A failed descendant check can leave a cached module not yet bound on its parent.
                self.publish_file_submodule(&name, id)?;
            }
            self.heap.inc_ref(id);
            Ok(CallResult::Value(Value::Ref(id)))
        } else if let Some((module_index, vendored)) = VendoredSource::find_with_index(&name) {
            if self.interns.uses_shared_vendored() {
                self.run_vendored_module(module_index, vendored, lazy_child)?;
            } else {
                // Restored session carries captured vendored IDs in 0x8000..; compile any
                // newly imported vendored module into session-local 0x0000..0x7FFF to avoid collisions.
                self.run_file_module(&name, &vendored.path(), &Arc::from(vendored.source()), lazy_child)?;
            }
            Ok(CallResult::FramePushed)
        } else if !SANDBOX_MODULE_NAMES.contains(&name.as_str())
            && let Some(dirs) = search_path(self)
        {
            Ok(PendingImport { name, on_miss }.suspend(dirs))
        } else {
            Err(missed_import(&name, on_miss))
        }
    }

    /// Takes the armed `import` call, if the paused OS call is one.
    pub(crate) fn take_pending_import(&mut self) -> Option<PendingImport> {
        match self.pending_effect.take() {
            Some(PendingEffect::Import(pending)) => Some(pending),
            other => {
                self.pending_effect = other;
                None
            }
        }
    }

    /// Resumes an `import` call with the host's answer: a host module value,
    /// the module's file to run, an exception raised without carets, or
    /// not-found. Futures are rejected because imports cannot await.
    pub(crate) fn resume_import(
        &mut self,
        pending: PendingImport,
        result: ExtFunctionResult,
        eager_call_id: Option<u32>,
    ) -> Result<FrameExit, RunError> {
        match (result, eager_call_id) {
            (ExtFunctionResult::Return(obj), None) => {
                if pending.binds_lazy_child() {
                    // drop-lint: ignore drop std::option::Option<os_dispatch::PendingEffect> -- take_pending_import emptied the slot.
                    self.pending_effect = Some(PendingEffect::Import(pending));
                }
                self.resume(obj)
            }
            (ExtFunctionResult::ModuleFile(file), None) => {
                self.resume_import_file(&pending.name, file, matches!(pending.on_miss, OnMiss::LazySubmodule))
            }
            (ExtFunctionResult::Error(exc), None) => {
                let mut raise = ExceptionRaise::from(exc);
                raise.hide_caret = true;
                self.resume_with_exception(RunError::Exc(raise))
            }
            (ExtFunctionResult::NotFound(_), None) => {
                self.resume_with_exception(missed_import(&pending.name, pending.on_miss))
            }
            (ExtFunctionResult::Future(_), _) | (_, Some(_)) => {
                let message = format!("import of '{}' cannot be answered with a future", pending.name);
                self.resume_with_exception(SimpleException::new_msg(ExcType::RuntimeError, message).into())
            }
        }
    }

    /// Runs the file the host found as the module `name`.
    fn resume_import_file(&mut self, name: &str, file: ModuleFile, lazy_child: bool) -> Result<FrameExit, RunError> {
        if file.is_stub() {
            let message = format!("import of '{name}' cannot execute a type stub");
            return self.resume_with_exception(SimpleException::new_msg(ExcType::RuntimeError, message).into());
        }
        let source = Arc::from(file.source);
        // Compiling is execution: it counts against the time limits.
        self.heap.tracker().on_execution_start();
        let result = self.run_file_module(name, &file.path, &source, lazy_child);
        self.heap.tracker().on_execution_stop();
        match result {
            Ok(()) => self.run_external(),
            Err(err) => self.resume_with_exception(err),
        }
    }

    /// After a module body returns: marks it initialised and binds a submodule
    /// on its parent package, as CPython does once the import succeeds. A no-op
    /// for an `__init__` frame.
    pub(super) fn finish_module_init(&mut self, lazy_child: bool) -> RunResult<()> {
        let Some((module, name)) = self.file_module_on_stack() else {
            return Ok(());
        };
        self.modules.finish(&name, module);
        if lazy_child {
            self.check_lazy_descendant(&name, module)?;
        }
        self.publish_file_submodule(&name, module)
    }

    /// Binds a host answer on the parent without adding it to the module cache.
    pub(super) fn finish_host_import(&mut self, pending: &PendingImport, value: Value) -> RunResult<Value> {
        let mut guard = DropGuard::new(value, self);
        let (value, vm) = guard.as_parts_mut();
        if matches!(pending.on_miss, OnMiss::LazySubmodule)
            && let Some(id) = value.ref_id()
        {
            vm.check_lazy_descendant(&pending.name, id)?;
        }
        vm.publish_submodule(&pending.name, |vm| value.clone_with_heap(vm.heap))?;
        Ok(guard.into_inner())
    }

    /// Publishes a cached file module without taking its cache reference.
    fn publish_file_submodule(&mut self, name: &str, module: HeapId) -> RunResult<()> {
        self.publish_submodule(name, |vm| {
            vm.heap.inc_ref(module);
            Value::Ref(module)
        })
    }

    /// Publishes a loaded child on its parent and clears its pending targets.
    fn publish_submodule(&mut self, name: &str, value: impl FnOnce(&Self) -> Value) -> RunResult<()> {
        self.finish_lazy_module(name);
        let Some((parent_name, leaf)) = name.rsplit_once('.') else {
            return Ok(());
        };
        let namespace = match self.modules.get_id(parent_name).map(|parent| self.heap.get(parent)) {
            Some(HeapData::Module(parent)) => parent.namespace(),
            _ => None,
        };
        let Some(namespace) = namespace else {
            return Ok(());
        };
        let key = Value::from_str(leaf, self.heap);
        let value = value(self);
        let HeapReadOutput::Dict(dict) = self.heap.read(namespace) else {
            unreachable!("a file module's namespace is a dict")
        };
        let old = dict.set(key, value, self)?;
        old.drop_with(self);
        Ok(())
    }

    /// After a module fails to load (its body raised or did not compile):
    /// forgets the file module on top of the stack, so the next import retries
    /// the file. Returns whether one was there.
    pub(super) fn forget_failed_module(&mut self) -> bool {
        match self.file_module_on_stack() {
            Some((module, name)) => {
                self.modules.remove_failed(&name, module, self.heap);
                true
            }
            None => false,
        }
    }

    /// Runs `source`, read from `path`, as the module `name`: caches the module,
    /// pushes it as the import's result, then pushes its body's frame, which
    /// leaves it there on return (see `CallFrame::is_initializer`).
    fn run_file_module(&mut self, name: &str, path: &str, source: &Arc<str>, lazy_child: bool) -> RunResult<()> {
        let namespace = self.module_namespace(name, path);
        let module = Module::file(name.to_owned(), namespace, path.to_owned());
        let module_id = self.heap.allocate(HeapData::Module(Box::new(module)));
        self.modules.insert_file(name.to_owned(), module_id, self.heap);
        self.may_have_unfinished_imports = true;
        self.push(Value::Ref(module_id));

        self.heap.inc_ref(namespace);
        let frame_namespace = Box::new(FrameNamespace::Snippet {
            globals: FrameGlobals::Dict(namespace),
            locals: None,
            globals_first: false,
            missing: MissingNames::Raise,
        });
        // TODO(site-packages): reuse compiled code across sessions; a large
        // package otherwise recompiles every module in every session.
        let kind = SnippetSource::File { path };
        match compile_and_push(kind, source, SnippetNames::NameOverDict, frame_namespace, self) {
            Ok(function) => {
                self.modules
                    .set_source(name, self.interns.get_function(function).name.position.filename);
                let frame = self.current_frame_mut();
                frame.is_initializer = true;
                if lazy_child {
                    frame.result = FrameResult::LazySubmodule;
                }
                Ok(())
            }
            Err(err) => {
                self.forget_failed_module();
                self.pop().drop_with(self);
                Err(err)
            }
        }
    }

    /// Runs a vendored stdlib module from the process-wide `VendoredStore`, avoiding
    /// per-session source copies, compilation, and `Interns` page allocations.
    fn run_vendored_module(
        &mut self,
        module_index: usize,
        vendored: &'static VendoredSource,
        lazy_child: bool,
    ) -> RunResult<()> {
        let compiled = crate::modules::vendored::VendoredStore::get_or_compile(module_index);
        let namespace = self.vendored_module_namespace(compiled);
        let module = Module::vendored(compiled.name_id, namespace, compiled.path_id);
        let module_id = self.heap.allocate(HeapData::Module(Box::new(module)));
        self.modules.insert_static_file(vendored.name(), module_id, self.heap);
        self.may_have_unfinished_imports = true;
        self.push(Value::Ref(module_id));

        self.heap.inc_ref(namespace);
        let frame_namespace = Box::new(FrameNamespace::Snippet {
            globals: FrameGlobals::Dict(namespace),
            locals: None,
            globals_first: false,
            missing: MissingNames::Raise,
        });
        match self.push_snippet_frame(compiled.init_func_id, None, frame_namespace) {
            Ok(()) => {
                self.interns.record_vendored_module(module_index);
                self.modules.set_source(vendored.name(), compiled.filename_id);
                let frame = self.current_frame_mut();
                frame.is_initializer = true;
                if lazy_child {
                    frame.result = FrameResult::LazySubmodule;
                }
                Ok(())
            }
            Err(err) => {
                self.forget_failed_module();
                self.pop().drop_with(self);
                Err(err)
            }
        }
    }

    /// Builds a vendored module's globals dict using pre-interned `StringId`s and exact capacity.
    fn vendored_module_namespace(
        &mut self,
        compiled: &'static crate::modules::vendored::CompiledVendoredModule,
    ) -> HeapId {
        let mut dict = Dict::with_capacity(if compiled.package_dir_id.is_some() { 4 } else { 3 });
        let keys = compiled.dunder_keys;
        for (key, value) in [
            (keys.name, Value::InternString(compiled.name_id)),
            (keys.file, Value::InternString(compiled.path_id)),
            (keys.package, Value::InternString(compiled.package_id)),
        ] {
            dict.set_without_growth_check(Value::InternString(key), value, self)
                // drop-lint: ignore drop std::option::Option<value::Value> -- fresh dict has no duplicate keys.
                .expect("module dunder keys are interned strings, so hashing cannot fail");
        }
        if let Some(dir_id) = compiled.package_dir_id {
            let path_list = List::allocate(vec![Value::InternString(dir_id)], self.heap);
            dict.set_without_growth_check(Value::InternString(keys.path), path_list, self)
                // drop-lint: ignore drop std::option::Option<value::Value> -- fresh dict has no duplicate keys.
                .expect("module dunder keys are interned strings, so hashing cannot fail");
        }
        self.heap.allocate(HeapData::Dict(dict))
    }

    /// A new module's globals: `__name__`, `__file__`, `__package__`, and
    /// `__path__` for a package, which a `path` ending in `/__init__.py` is.
    /// Returns an owned reference.
    fn module_namespace(&mut self, name: &str, path: &str) -> HeapId {
        let package_dir = path.strip_suffix("/__init__.py");
        let package = match (package_dir, name.rsplit_once('.')) {
            (Some(_), _) => name,
            (None, Some((parent, _))) => parent,
            (None, None) => "",
        };
        let mut entries = vec![
            ("__name__", Value::from_str(name, self.heap)),
            ("__file__", Value::from_str(path, self.heap)),
            ("__package__", Value::from_str(package, self.heap)),
        ];
        if let Some(dir) = package_dir {
            let dir = Value::from_str(dir, self.heap);
            entries.push(("__path__", List::allocate(vec![dir], self.heap)));
        }
        let mut dict = Dict::new();
        for (key, value) in entries {
            let key = Value::from_str(key, self.heap);
            // Few string keys into an empty dict: hashing cannot fail and growth is negligible.
            dict.set_without_growth_check(key, value, self)
                // drop-lint: ignore drop std::option::Option<value::Value> — TODO: triage refcount finding.
                .expect("module dunder keys are strings, so hashing cannot fail");
        }
        self.heap.allocate(HeapData::Dict(dict))
    }

    /// `value` as a file module, with what an import of one of its submodules needs.
    fn file_parent(&self, id: HeapId) -> Option<FileParent> {
        let HeapData::Module(module) = self.heap.get(id) else {
            return None;
        };
        let namespace = module.namespace()?;
        let HeapData::Dict(dict) = self.heap.get(namespace) else {
            return None;
        };
        let search_path = dict
            .get_by_str("__path__", self.heap, self.interns)
            .map(|path| self.search_path(path));
        let name = module.name_str(self.interns);
        let origin = module.origin(self.interns).unwrap_or_default();
        Some(FileParent {
            initializing: self.modules.is_initializing(name, id),
            vendored: origin.starts_with(VENDORED_PREFIX),
            name: name.to_owned(),
            origin: origin.to_owned(),
            search_path,
        })
    }

    /// A package's `__path__` as directories joined to the
    /// working directory, skipping anything that is not a `str` or that holds
    /// a NUL byte (the host skips those too), up to the [`MAX_SEARCH_DIRS`] it searches.
    fn search_path(&self, path: &Value) -> Vec<String> {
        let Some(dirs) = SequenceItems::from_value(path, self.heap) else {
            return Vec::new();
        };
        dirs.filter_map(|dir| {
            let dir = dir.as_str_heap(self.heap, self.interns)?;
            (!dir.contains('\0')).then(|| posix_join(self.cwd, dir))
        })
        .take(MAX_SEARCH_DIRS)
        .collect()
    }

    /// The file module on top of the operand stack, where an import pushes it
    /// before running its body, with its dotted name. Also checked on `__init__` returns.
    fn file_module_on_stack(&self) -> Option<(HeapId, String)> {
        if !self.may_have_unfinished_imports || self.modules.is_empty() {
            return None;
        }
        let id = self.stack.last()?.ref_id()?;
        match self.heap.get(id) {
            HeapData::Module(module) if module.namespace().is_some() => {
                Some((id, module.name_str(self.interns).to_owned()))
            }
            _ => None,
        }
    }
}

/// The error for an import the host has no module for.
fn missed_import(name: &str, on_miss: OnMiss) -> RunError {
    match on_miss {
        OnMiss::ModuleNotFound | OnMiss::LazySubmodule => ExcType::module_not_found_error(name, None),
        OnMiss::AttributeError => {
            let (parent, child) = name.rsplit_once('.').expect("submodule name");
            ExcType::attribute_error_module(Some(parent), child)
        }
        OnMiss::CannotImport { origin, partial } => {
            let (parent, attr) = name.rsplit_once('.').expect("a submodule name is dotted");
            cannot_import(attr, parent, &origin, partial)
        }
    }
}

/// `from parent import attr` failing, noting a parent whose body is still running.
fn cannot_import(attr: &str, parent: &str, origin: &str, partial: bool) -> RunError {
    if partial {
        ExcType::cannot_import_name_partial(attr, parent, origin)
    } else {
        ExcType::cannot_import_name(attr, parent, Some(origin))
    }
}

/// `name` up to its first component that is not an identifier, the module CPython fails to find;
/// `None` when every component is one.
fn invalid_prefix(name: &str) -> Option<&str> {
    let mut end = 0;
    for part in name.split('.') {
        end += part.len();
        if !is_identifier(part) {
            return Some(&name[..end]);
        }
        end += 1;
    }
    None
}
