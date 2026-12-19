//! ES modules. `ImportModule` resolves a specifier against the importing
//! module's path and, the first time a path is named, suspends with an OS
//! `ReadText` the host answers through its mounts. The module is compiled and
//! its body runs as a function whose one argument is its namespace and whose
//! return value is that namespace, which lands where `ImportModule` pushes.
//!
//! Exported bindings live in cells the namespace holds, so importers read
//! each export through it and see later assignments (live bindings).

use std::{collections::BTreeMap, iter, mem, sync::Arc};

use indexmap::IndexMap;
use monty_types::{ExcType, ExtFunctionResult, MontyException, MontyPath, OsFunctionCall};
use oxc_allocator::Allocator;
use serde::{Deserialize, Serialize};

use super::{
    Completion, Step, Vm,
    call::Invocation,
    host::{HostRequest, OsAnswer},
};
use crate::{
    compile::{CompileTarget, compile},
    dialect::Dialect,
    error::{CompileError, RunResult, Throw},
    heap::{ExportBinding, HeapId, JsHeapData, ModuleRecord, ObjectClass, PropFlags, PropertyKey, Target},
    intern::{AtomId, StaticAtom, WellKnownSymbol},
    parse::parse,
    realm::ErrorKind,
    resolve::Analysis,
    value::JsValue,
};

/// The loaded modules, by the path each was read from.
pub(crate) type ModuleRegistry = BTreeMap<String, HeapId>;

/// How far `export * from` and `export { x } from` chains are followed.
const MAX_EXPORT_DEPTH: usize = 64;

/// A module read the host has been asked for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ModuleLoad {
    /// The paths to try in turn: the resolved specifier, then TypeScript's
    /// spellings of it.
    candidates: Vec<String>,
    /// The candidate being read.
    next: usize,
    /// The module whose `import` this is, for the not-found message.
    importer: String,
    /// The promise an `import()` returned (owned), which the module settles;
    /// `None` for a static import, which the module's namespace answers.
    promise: Option<HeapId>,
}

impl Vm<'_> {
    /// `ImportModule`: pushes the namespace of the module `specifier` names,
    /// or suspends to read it.
    pub(super) fn import_module(&mut self, specifier: AtomId) -> RunResult<Step> {
        let specifier = self.session.interns.atom(specifier).to_string_lossy();
        match self.locate_module(&specifier) {
            Located::Loaded(namespace) => {
                self.stack.push(JsValue::Ref(namespace));
                Ok(Step::Continue)
            }
            Located::Read(load) => self.suspend_for(load),
            Located::Failed(error) => Err(Throw::Value(error)),
        }
    }

    /// `ImportDynamic`: pops a specifier and pushes a promise of the module's
    /// namespace; a failure to find or run the module rejects it.
    pub(super) fn import_dynamic(&mut self) -> RunResult<Step> {
        let specifier = self.pop();
        let text = self.coerce_string(&specifier);
        specifier.drop_with(&mut self.session.heap);
        let specifier = text?.to_string_lossy();
        let promise = self.new_promise();
        self.session.heap.inc_ref(promise);
        self.stack.push(JsValue::Ref(promise));
        match self.locate_module(&specifier) {
            Located::Loaded(namespace) => {
                self.resolve_promise(promise, JsValue::Ref(namespace))?;
                JsValue::Ref(promise).drop_with(&mut self.session.heap);
                Ok(Step::Continue)
            }
            Located::Read(mut load) => {
                load.promise = Some(promise);
                self.suspend_for(load)
            }
            Located::Failed(error) => {
                self.reject_promise(promise, error);
                JsValue::Ref(promise).drop_with(&mut self.session.heap);
                Ok(Step::Continue)
            }
        }
    }

    /// Where a specifier leads from the running module: a loaded namespace
    /// (an owned reference), a read to ask the host for, or an error.
    fn locate_module(&mut self, specifier: &str) -> Located {
        let importer = self.current_source_name();
        let Some(resolved) = resolve_specifier(&importer, specifier) else {
            let message = format!("Cannot find package '{specifier}' imported from {importer}");
            return Located::Failed(self.module_not_found(&message));
        };
        let candidates = candidates(&resolved);
        if let Some(namespace) = candidates
            .iter()
            .find_map(|path| self.session.modules.get(path))
            .copied()
        {
            self.session.heap.inc_ref(namespace);
            return Located::Loaded(namespace);
        }
        Located::Read(ModuleLoad {
            candidates,
            next: 0,
            importer,
            promise: None,
        })
    }

    fn suspend_for(&mut self, load: ModuleLoad) -> RunResult<Step> {
        let request = self.read_module(load);
        if self.reentrancy > 0 {
            return Err(self.suspend_blocked(&request));
        }
        Ok(Step::Suspend(request))
    }

    /// The request reading `load`'s current candidate.
    fn read_module(&mut self, load: ModuleLoad) -> HostRequest {
        let path = MontyPath::from(load.candidates[load.next].as_str());
        self.os_request(OsFunctionCall::ReadText(path), OsAnswer::Module(Box::new(load)))
    }

    /// The host's answer to a module read: the module runs, the next
    /// candidate is asked for (as an `Err(Throw::Suspend)`), or the import throws.
    pub(crate) fn apply_module_source(&mut self, result: ExtFunctionResult, mut load: ModuleLoad) -> RunResult<()> {
        let error = match result {
            ExtFunctionResult::Return(value) => match value.as_ref().as_str() {
                Some(source) => {
                    let path = load.candidates.swap_remove(load.next);
                    return self.evaluate_module(path, source, load.promise);
                }
                None => self.new_error(ErrorKind::TypeError, "a module read must be answered with text"),
            },
            ExtFunctionResult::Error(exc) if is_missing(&exc) => {
                if load.next + 1 < load.candidates.len() {
                    load.next += 1;
                    return Err(Throw::Suspend(Box::new(self.read_module(load))));
                }
                let message = format!(
                    "Cannot find module '{}' imported from {}",
                    load.candidates[0], load.importer
                );
                self.module_not_found(&message)
            }
            ExtFunctionResult::Error(exc) => self.exception_value(&exc),
            _ => self.new_error(ErrorKind::TypeError, "a module read must be answered with text"),
        };
        self.fail_import(load.promise, error)
    }

    /// Throws an import's error, or rejects the `import()` promise with it.
    fn fail_import(&mut self, promise: Option<HeapId>, error: JsValue) -> RunResult<()> {
        match promise {
            Some(promise) => {
                self.reject_promise(promise, error);
                JsValue::Ref(promise).drop_with(&mut self.session.heap);
                Ok(())
            }
            None => self.throw_in_feed(error),
        }
    }

    /// Compiles a module and starts its body, registering its namespace first
    /// so a cyclic import finds it.
    fn evaluate_module(&mut self, path: String, source: &str, promise: Option<HeapId>) -> RunResult<()> {
        let index = self.session.interns.add_source(source, &path);
        let compiled = match u32::try_from(index) {
            Ok(feed) if source.len() <= u32::MAX as usize / 2 => {
                let allocator = Allocator::default();
                let dialect = Dialect::from_script_name(&path);
                parse(&allocator, source, dialect, &path).and_then(|(program, scoping)| {
                    let analysis = Analysis::new(&program, scoping);
                    let session = &mut self.session;
                    compile(
                        &program,
                        &analysis,
                        feed,
                        CompileTarget::Module,
                        &mut session.interns,
                        &mut session.script,
                    )
                })
            }
            _ => Err(CompileError::syntax("source is too large", (0, 0))),
        };
        let compiled = match compiled {
            Ok(compiled) => compiled,
            Err(err) => {
                let exc = err.into_exception(&path, source);
                let error = self.exception_value(&exc);
                return self.fail_import(promise, error);
            }
        };
        for function in compiled.functions {
            self.session.interns.add_function(function);
        }
        let id = self.session.interns.add_function(compiled.module);
        let function = Arc::clone(self.session.interns.function(id));
        let namespace = self.new_namespace(path.clone());
        self.session.heap.inc_ref(namespace);
        self.session.modules.insert(path, namespace);
        let args = vec![JsValue::Ref(namespace)];
        match self.push_frame(function, None, args, Invocation::call(JsValue::Undefined)) {
            Ok(()) => {
                if let Some(promise) = promise {
                    // the body's namespace, or its throw, settles the `import()` promise
                    self.frames.last_mut().expect("the module frame").completion =
                        Completion::Settle(Target::Promise(promise));
                }
                Ok(())
            }
            Err(Throw::Value(error)) => self.fail_import(promise, error),
            Err(err) => err_dropping(self, promise, err),
        }
    }

    /// An empty namespace object: no prototype, not extensible, tagged `Module`.
    fn new_namespace(&mut self, path: String) -> HeapId {
        let JsValue::Ref(id) = self.new_object_with_proto(None) else {
            unreachable!("a new object is a reference")
        };
        if let Some(object) = self.object_mut(id) {
            object.class = ObjectClass::Module(Box::new(ModuleRecord {
                path,
                exports: IndexMap::new(),
                stars: Vec::new(),
            }));
            object.extensible = false;
        }
        let tag = self.atom_value("Module");
        let key = PropertyKey::Symbol(WellKnownSymbol::ToStringTag.id());
        self.define_with_flags(id, key, tag, PropFlags::NONE);
        id
    }

    /// Node's `ERR_MODULE_NOT_FOUND` error.
    fn module_not_found(&mut self, message: &str) -> JsValue {
        let error = self.new_error(ErrorKind::Error, message);
        if let JsValue::Ref(id) = error {
            let code = self.atom_value("ERR_MODULE_NOT_FOUND");
            let key = self.session.interns.intern_str("code");
            self.define_with_flags(id, PropertyKey::Atom(key), code, PropFlags::HIDDEN);
        }
        error
    }

    // === Exports ===

    /// The value an export holds (the hole before its declaration runs);
    /// `None` when `namespace` is no module or does not export `name`.
    pub(crate) fn module_export(&self, namespace: HeapId, name: AtomId) -> Option<JsValue> {
        let ObjectClass::Module(record) = &self.object(namespace)?.class else {
            return None;
        };
        let cell = self.export_cell(record, name, 0)?;
        match self.session.heap.get(cell) {
            JsHeapData::Cell(value) => Some(value.clone_with_heap(&self.session.heap)),
            _ => None,
        }
    }

    /// The cell holding export `name` of `record`, following re-exports.
    pub(crate) fn export_cell(&self, record: &ModuleRecord, name: AtomId, depth: usize) -> Option<HeapId> {
        if depth > MAX_EXPORT_DEPTH {
            return None;
        }
        let next = |module: HeapId| match &self.object(module)?.class {
            ObjectClass::Module(record) => Some(record),
            _ => None,
        };
        match record.exports.get(&name) {
            Some(ExportBinding::Cell(cell)) => Some(*cell),
            Some(ExportBinding::Indirect { module, name }) => self.export_cell(next(*module)?, *name, depth + 1),
            // `export *` never re-exports a default
            None if name == StaticAtom::Default.id() => None,
            None => record
                .stars
                .iter()
                .find_map(|star| self.export_cell(next(*star)?, name, depth + 1)),
        }
    }

    /// A namespace's export names, sorted as the specification orders them.
    pub(crate) fn export_names(&self, record: &ModuleRecord) -> Vec<AtomId> {
        let mut names = Vec::new();
        self.collect_export_names(record, 0, &mut names);
        let interns = &self.session.interns;
        names.sort_by(|a, b| interns.atom(*a).cmp(interns.atom(*b)));
        names.dedup();
        names
    }

    fn collect_export_names(&self, record: &ModuleRecord, depth: usize, names: &mut Vec<AtomId>) {
        if depth > MAX_EXPORT_DEPTH {
            return;
        }
        names.extend(
            record
                .exports
                .keys()
                .filter(|name| depth == 0 || **name != StaticAtom::Default.id()),
        );
        for star in &record.stars {
            if let Some(ObjectClass::Module(inner)) = self.object(*star).map(|o| &o.class) {
                self.collect_export_names(inner, depth + 1, names);
            }
        }
    }

    /// `ImportGet`: pops a namespace and pushes export `name`, throwing in
    /// its temporal dead zone.
    pub(super) fn import_get(&mut self, name: AtomId) -> RunResult<()> {
        let namespace = self.pop();
        let value = namespace.heap_id().and_then(|id| self.module_export(id, name));
        namespace.drop_with(&mut self.session.heap);
        match value {
            Some(JsValue::Hole) | None => Err(self.tdz_error(name)),
            Some(value) => {
                self.stack.push(value);
                Ok(())
            }
        }
    }

    /// `ImportCheck`: the `SyntaxError` Node raises when linking an import
    /// of a name the module does not export.
    pub(super) fn import_check(&mut self, name: AtomId, specifier: AtomId) -> RunResult<()> {
        let exported = self.stack.last().and_then(JsValue::heap_id).is_some_and(|id| {
            matches!(self.object(id).map(|o| &o.class), Some(ObjectClass::Module(record)) if self.export_cell(record, name, 0).is_some())
        });
        if exported {
            return Ok(());
        }
        let specifier = self.session.interns.atom(specifier).to_string_lossy();
        let name = self.session.interns.atom(name).to_string_lossy();
        let message = format!("The requested module '{specifier}' does not provide an export named '{name}'");
        Err(self.throw_error(ErrorKind::SyntaxError, &message))
    }

    /// `ExportCell`: exports the cell in `slot` as `name`.
    pub(super) fn export_slot(&mut self, slot: u16, name: AtomId) -> RunResult<()> {
        let JsValue::Ref(cell) = self.local(slot) else {
            return Err(self.internal_error("ExportCell on a slot without a cell"));
        };
        let cell = *cell;
        self.session.heap.inc_ref(cell);
        self.set_export(name, ExportBinding::Cell(cell))
    }

    /// `ExportValue`: pops a value into the module's own cell for `name`.
    pub(super) fn export_value(&mut self, name: AtomId) -> RunResult<()> {
        let value = self.pop();
        let existing = self.own_record().and_then(|record| match record.exports.get(&name) {
            Some(ExportBinding::Cell(cell)) => Some(*cell),
            _ => None,
        });
        if let Some(cell) = existing {
            if let JsHeapData::Cell(contents) = self.session.heap.get_mut(cell) {
                let old = mem::replace(contents, value);
                old.drop_with(&mut self.session.heap);
            }
            Ok(())
        } else {
            let cell = self.session.heap.allocate(JsHeapData::Cell(value));
            self.set_export(name, ExportBinding::Cell(cell))
        }
    }

    /// `ExportFrom`: pops a namespace and re-exports its `name` as `exported`.
    pub(super) fn export_from(&mut self, name: AtomId, exported: AtomId) -> RunResult<()> {
        match self.pop() {
            JsValue::Ref(module) => self.set_export(exported, ExportBinding::Indirect { module, name }),
            other => {
                other.drop_with(&mut self.session.heap);
                Err(self.internal_error("ExportFrom without a namespace"))
            }
        }
    }

    /// `ExportStar`: pops a namespace whose names this module re-exports.
    pub(super) fn export_star(&mut self) -> RunResult<()> {
        let namespace = self.pop();
        if let (Some(own), Some(star)) = (self.own_namespace(), namespace.heap_id())
            && let Some(ObjectClass::Module(record)) = self.object_mut(own).map(|o| &mut o.class)
        {
            record.stars.push(star);
            return Ok(());
        }
        namespace.drop_with(&mut self.session.heap);
        Err(self.internal_error("ExportStar outside a module"))
    }

    /// The running module's namespace: its body's first slot.
    fn own_namespace(&self) -> Option<HeapId> {
        self.local(0).heap_id()
    }

    fn own_record(&self) -> Option<&ModuleRecord> {
        match &self.object(self.own_namespace()?)?.class {
            ObjectClass::Module(record) => Some(record),
            _ => None,
        }
    }

    /// Adds (or replaces) an export of the running module, taking `binding`'s reference.
    fn set_export(&mut self, name: AtomId, binding: ExportBinding) -> RunResult<()> {
        let own = self.own_namespace();
        let Some(ObjectClass::Module(record)) = own.and_then(|id| self.object_mut(id)).map(|o| &mut o.class) else {
            JsValue::Ref(binding.heap_id()).drop_with(&mut self.session.heap);
            return Err(self.internal_error("an export outside a module"));
        };
        let old = record.exports.insert(name, binding);
        if let Some(old) = old {
            JsValue::Ref(old.heap_id()).drop_with(&mut self.session.heap);
        }
        Ok(())
    }

    /// The source name of the running frame's code: a module's path, or the feed's script name.
    pub(crate) fn current_source_name(&self) -> String {
        self.frames
            .last()
            .and_then(|frame| self.session.interns.source_name(frame.function.span.feed as usize))
            .map_or_else(|| self.session.script_name.clone(), str::to_owned)
    }
}

/// Where a specifier leads; see [`Vm::locate_module`].
enum Located {
    Loaded(HeapId),
    Read(ModuleLoad),
    Failed(JsValue),
}

/// A resource error starting a module: the `import()` promise is released.
fn err_dropping(vm: &mut Vm<'_>, promise: Option<HeapId>, err: Throw) -> RunResult<()> {
    if let Some(promise) = promise {
        JsValue::Ref(promise).drop_with(&mut vm.session.heap);
    }
    Err(err)
}

/// Whether a failed read means the file is not there.
fn is_missing(exc: &MontyException) -> bool {
    matches!(
        exc.exc_type(),
        ExcType::FileNotFoundError | ExcType::IsADirectoryError | ExcType::NotADirectoryError
    )
}

/// The absolute path a relative or absolute specifier names from `importer`;
/// `None` for a bare (package) specifier. A non-absolute importer (a feed's
/// script name) resolves from `/`.
fn resolve_specifier(importer: &str, specifier: &str) -> Option<String> {
    let specifier = specifier.strip_prefix("file://").unwrap_or(specifier);
    let joined = if specifier.starts_with('/') {
        specifier.to_owned()
    } else if specifier.starts_with("./") || specifier.starts_with("../") || specifier == "." || specifier == ".." {
        let directory = match importer.rsplit_once('/') {
            Some((directory, _)) if importer.starts_with('/') => directory,
            _ => "",
        };
        format!("{directory}/{specifier}")
    } else {
        return None;
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

/// The files a resolved specifier may name: the path itself, then the
/// TypeScript source a `.js` specifier stands for, or, without an extension,
/// the path with each extension and as a directory's `index`.
fn candidates(resolved: &str) -> Vec<String> {
    let file = resolved.rsplit_once('/').map_or(resolved, |(_, file)| file);
    match file.rsplit_once('.').map(|(stem, extension)| (stem.len(), extension)) {
        Some((stem, extension)) if stem > 0 => {
            let base = &resolved[..resolved.len() - extension.len()];
            let alternatives: &[&str] = match extension {
                "js" => &["ts", "tsx"],
                "jsx" => &["tsx"],
                "mjs" => &["mts"],
                "cjs" => &["cts"],
                _ => &[],
            };
            iter::once(resolved.to_owned())
                .chain(alternatives.iter().map(|alt| format!("{base}{alt}")))
                .collect()
        }
        _ => ["ts", "tsx", "js", "jsx", "mts", "mjs"]
            .iter()
            .map(|extension| format!("{resolved}.{extension}"))
            .chain(
                ["ts", "tsx", "js", "jsx"]
                    .iter()
                    .map(|extension| format!("{resolved}/index.{extension}")),
            )
            .collect(),
    }
}
