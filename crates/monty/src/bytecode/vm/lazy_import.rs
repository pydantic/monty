//! Deferred imports run their original import bytecode in the binding's namespace.

use std::{
    collections::{BTreeMap, BTreeSet},
    iter, mem,
};

use monty_types::is_identifier;

use super::{CallFrame, CallResult, FrameGlobals, FrameNamespace, FrameResult, Opcode, VM, function_namespace};
use crate::{
    exception_private::{ExcType, ExcTypeExt, RunResult, SimpleException},
    function::LazyImportSpec,
    heap::{DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput},
    intern::{FunctionId, Interns, StringId},
    types::{Module, Set, str::PyStr},
    value::Value,
};

/// Session-local targets reachable through any reference to their parent module.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct LazyImports {
    /// Dotted imports require these children to be modules.
    children: BTreeMap<(StringId, StringId), StringId>,
    /// Module paths implied by `from` imports; a finder miss is an attribute miss.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    from_children: BTreeSet<(StringId, StringId)>,
    targets: BTreeMap<String, PendingTargets>,
}

/// Declarations that import this module or names from it.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct PendingTargets {
    module: bool,
    attributes: BTreeSet<StringId>,
}

impl PendingTargets {
    fn is_empty(&self) -> bool {
        !self.module && self.attributes.is_empty()
    }
}

impl LazyImports {
    /// Whether a module read can skip all lazy import bookkeeping.
    fn has_no_targets(&self) -> bool {
        self.children.is_empty() && self.from_children.is_empty() && self.targets.is_empty()
    }

    /// Clears one target without disturbing other declarations for the same module.
    fn remove_target(&mut self, module: &str, attribute: Option<StringId>) {
        if let Some(targets) = self.targets.get_mut(module) {
            if let Some(attribute) = attribute {
                targets.attributes.remove(&attribute);
            } else {
                targets.module = false;
            }
            if targets.is_empty() {
                self.targets.remove(module);
            }
        }
    }
}

/// Where a successful import can replace its marker. A resolver frame owns the namespace dict, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::bytecode) enum LazyBinding {
    Slot(u16),
    Name(StringId),
    /// Kept for dumps that did not retain dynamic attribute names.
    Detached,
    Attribute(StringId),
}

impl<'h> VM<'h> {
    /// Pushes the marker without consulting the finder. Dynamic `exec` can have separate locals.
    pub(super) fn load_lazy_import(&mut self, resolver: FunctionId) -> RunResult<()> {
        let (globals, locals) = self.frame_namespace();
        if locals.is_some_and(|id| globals != FrameGlobals::Dict(id)) {
            Err(SimpleException::new_msg(ExcType::SyntaxError, "'lazy import' is only allowed at module level").into())
        } else {
            if let Some(spec) = self.interns.get_function(resolver).lazy_import.as_deref() {
                self.register_lazy_import(spec)?;
            }
            self.push(Value::LazyImport(resolver));
            Ok(())
        }
    }

    /// Copies the unresolved target names without triggering imports.
    pub(crate) fn sys_lazy_modules(&mut self) -> RunResult<Value> {
        let targets = mem::take(&mut self.lazy_imports.targets);
        let result = self.snapshot_lazy_targets(&targets);
        self.lazy_imports.targets = targets;
        result
    }

    /// Probes for a pending child only after ordinary module attribute lookup misses.
    pub(crate) fn resolve_lazy_child(&mut self, id: HeapId, attr: &PyStr<'h>) -> RunResult<Option<CallResult>> {
        // `LoadAttrImport` has its own eager submodule fallback and error handling.
        if self.lazy_imports.has_no_targets() || self.suspended_import_from().is_some() {
            return Ok(None);
        }
        let HeapData::Module(parent) = self.heap.get(id) else {
            unreachable!("lazy child lookup requires a module");
        };
        let name = parent.name_str(self.interns);
        let Some(child_id) = self.interns.get_string_id_by_name(attr.as_str(self)) else {
            return Ok(None);
        };
        let key = self
            .interns
            .get_string_id_by_name(name)
            .map(|parent| (parent, child_id));
        if let Some(path) = key.and_then(|key| self.lazy_imports.children.get(&key)) {
            let path = self.interns.get_str(*path);
            let native = parent.id().is_none();
            self.import_lazy_submodule(id, path)
                .unwrap_or_else(|| {
                    let name = path.rsplit_once('.').map(|(parent, _)| parent);
                    Err(ExcType::module_not_found_error(path, name.filter(|_| native)))
                })
                .map(Some)
        } else if parent.namespace().is_some()
            && (key.is_some_and(|key| self.lazy_imports.from_children.contains(&key))
                || self
                    .lazy_imports
                    .targets
                    .get(name)
                    .is_some_and(|targets| targets.attributes.contains(&child_id)))
        {
            self.probe_lazy_submodule(id, self.interns.get_str(child_id))
        } else {
            Ok(None)
        }
    }

    /// Whether this module still has a deferred attribute on its parent package.
    pub(super) fn is_pending_lazy_child(&self, name: &str) -> bool {
        (!self.lazy_imports.children.is_empty() || !self.lazy_imports.from_children.is_empty())
            && child_key(name, self.interns).is_some_and(|key| {
                self.lazy_imports.children.contains_key(&key) || self.lazy_imports.from_children.contains(&key)
            })
    }

    /// A non-package loaded through a deferred attribute cannot in turn defer a descendant.
    pub(super) fn check_lazy_descendant(&self, name: &str, id: HeapId) -> RunResult<()> {
        let Some(parent) = self.interns.get_string_id_by_name(name) else {
            return Ok(());
        };
        if let Some((&(owner, _), &path)) = self
            .lazy_imports
            .children
            .range((parent, StringId::from_index(0))..)
            .next()
            && owner == parent
            && let HeapData::Module(module) = self.heap.get(id)
        {
            self.check_lazy_package(module, self.interns.get_str(path))
        } else {
            Ok(())
        }
    }

    /// A loaded child satisfies both `import pkg.child` and `from pkg import child` targets.
    pub(super) fn finish_lazy_module(&mut self, name: &str) {
        if self.lazy_imports.has_no_targets() {
            return;
        }
        self.lazy_imports.remove_target(name, None);
        if let Some((parent, child)) = name.rsplit_once('.')
            && let Some(child_id) = self.interns.get_string_id_by_name(child)
        {
            self.lazy_imports.remove_target(parent, Some(child_id));
            if let Some(parent_id) = self.interns.get_string_id_by_name(parent) {
                self.lazy_imports.children.remove(&(parent_id, child_id));
                self.lazy_imports.from_children.remove(&(parent_id, child_id));
            }
        }
    }

    /// Pushes an ordinary binding, or installs a frame whose return value does so.
    #[inline]
    pub(super) fn push_import_binding(
        &mut self,
        value: Value,
        binding: LazyBinding,
        dict: Option<HeapId>,
    ) -> RunResult<()> {
        if let Value::LazyImport(resolver) = value {
            self.start_lazy_import(resolver, binding, dict)
        } else {
            self.push(value);
            Ok(())
        }
    }

    /// Resolves a lazy import read through the module object, using its globals rather than the caller's.
    pub(crate) fn resolve_lazy_attribute(
        &mut self,
        resolver: FunctionId,
        dict: HeapId,
        name: StringId,
    ) -> RunResult<Option<CallResult>> {
        let binding = LazyBinding::Attribute(name);
        if self.current_frame.bytecode.get(self.instruction_ip) == Some(&(Opcode::LoadAttrImport as u8))
            && is_resolving(&self.current_frame, resolver, binding, Some(dict))
        {
            // The resolver for `lazy from . import child` sees its own binding. Treat it as
            // missing so `LoadAttrImport` can fall back to importing the actual submodule.
            Ok(None)
        } else {
            self.start_lazy_import(resolver, binding, Some(dict))?;
            Ok(Some(CallResult::FramePushed))
        }
    }

    fn snapshot_lazy_targets(&mut self, targets: &BTreeMap<String, PendingTargets>) -> RunResult<Value> {
        let mut guard = DropGuard::new(Set::new(), self);
        let (names, vm) = guard.as_parts_mut();
        let targets = targets.iter().flat_map(|(module, targets)| {
            targets
                .module
                .then_some(None)
                .into_iter()
                .chain(targets.attributes.iter().copied().map(Some))
                .map(move |attribute| (module.as_str(), attribute))
        });
        for (index, (module, attribute)) in targets.enumerate() {
            vm.heap.tracker().check_memory_time_every(index)?;
            if attribute.is_some() || vm.loaded_lazy_module(module).is_none() {
                let suffix = attribute.map_or("", |attribute| vm.interns.get_str(attribute));
                let name = vm.copy_lazy_path(module, suffix)?;
                names.add(Value::from_str(name, vm.heap), vm)?;
            }
        }
        let (names, vm) = guard.into_parts();
        Ok(Value::allocate(names, vm.heap))
    }

    /// Records pending names independently of how the root is bound.
    fn register_lazy_import(&mut self, spec: &LazyImportSpec) -> RunResult<()> {
        let Some(module) = self.lazy_target_module(spec)? else {
            return Ok(());
        };
        self.register_lazy_children(spec, &module)?;
        if !self.lazy_target_loaded(&module, spec.attribute) {
            let attr_id = match spec.attribute {
                Some(attribute) if attribute.is_vendored() => Some(self.lazy_name_id(self.interns.get_str(attribute))?),
                other => other,
            };
            self.heap.tracker().check_allocation(128)?;
            let targets = self.lazy_imports.targets.entry(module).or_default();
            if let Some(attr_id) = attr_id {
                targets.attributes.insert(attr_id);
            } else {
                targets.module = true;
            }
        }
        Ok(())
    }

    /// Indexes each unloaded prefix on its parent. Relative paths may need new string IDs.
    fn register_lazy_children(&mut self, spec: &LazyImportSpec, module: &str) -> RunResult<()> {
        let relative = self.interns.get_str(spec.module).starts_with('.');
        if relative && !module.split('.').all(is_identifier) {
            // A dynamic __package__ can be invalid. Leave its error to the resolver.
            return Ok(());
        }
        let mut path = module;
        for i in 0.. {
            let Some((parent, child)) = path.rsplit_once('.') else {
                break;
            };
            self.heap.tracker().check_time_every(i)?;
            if self.loaded_lazy_module(path).is_none() {
                if spec.attribute.is_some() {
                    let key = (self.lazy_name_id(parent)?, self.lazy_name_id(child)?);
                    if !self.lazy_imports.from_children.contains(&key) {
                        self.heap.tracker().check_allocation(64)?;
                        self.lazy_imports.from_children.insert(key);
                    }
                } else if let Some(key) = child_key(path, self.interns)
                    && !self.lazy_imports.children.contains_key(&key)
                {
                    let normalized = (
                        self.lazy_name_id(self.interns.get_str(key.0))?,
                        self.lazy_name_id(self.interns.get_str(key.1))?,
                    );
                    if !self.lazy_imports.children.contains_key(&normalized) {
                        self.heap.tracker().check_allocation(64)?;
                        let id = self.lazy_name_id(path)?;
                        self.lazy_imports.children.insert(normalized, id);
                    }
                }
            }
            path = parent;
        }
        Ok(())
    }

    /// Interns a resolved package component that may not appear in the source.
    fn lazy_name_id(&self, name: &str) -> RunResult<StringId> {
        if let Some(id) = self.interns.get_string_id_by_name(name) {
            Ok(id)
        } else {
            self.heap.tracker().check_allocation(name.len().saturating_add(64))?;
            Ok(self.interns.intern_runtime(name))
        }
    }

    /// A relative target may have no package. Leave its error for the first use.
    fn lazy_target_module(&mut self, spec: &LazyImportSpec) -> RunResult<Option<String>> {
        let path = self.interns.get_str(spec.module);
        let suffix = path.trim_start_matches('.');
        let level = path.len() - suffix.len();
        let (base, suffix) = if level == 0 {
            (path, "")
        } else {
            match self.relative_base(level) {
                Ok(base) => (base, suffix),
                Err(error) => {
                    error.drop_with(self);
                    return Ok(None);
                }
            }
        };
        self.copy_lazy_path(base, suffix).map(Some)
    }

    /// Preflights the whole name, including any relative suffix or imported attribute.
    pub(super) fn copy_lazy_path(&self, base: &str, suffix: &str) -> RunResult<String> {
        let size = base
            .len()
            .saturating_add(suffix.len())
            .saturating_add(usize::from(!suffix.is_empty()));
        self.heap.tracker().check_allocation(size)?;
        if suffix.is_empty() {
            Ok(base.to_owned())
        } else {
            let mut path = String::with_capacity(size);
            path.push_str(base);
            path.push('.');
            path.push_str(suffix);
            Ok(path)
        }
    }

    /// A partially initialized module is still pending for introspection.
    fn loaded_lazy_module(&self, name: &str) -> Option<HeapId> {
        let key = if name == "os.path" { "posixpath" } else { name };
        let id = self.modules.get_id(key)?;
        (!self.modules.is_initializing(key, id)).then_some(id)
    }

    /// Tests for an available target without running a descriptor or a lazy import.
    fn lazy_target_loaded(&self, module: &str, attribute: Option<StringId>) -> bool {
        self.loaded_lazy_module(module).is_some_and(|id| {
            attribute.is_none_or(|attribute| match self.heap.get(id) {
                HeapData::Module(module) => module
                    .peek_attr(self.interns.get_str(attribute), self)
                    .is_some_and(|value| !matches!(value, Value::LazyImport(_))),
                _ => false,
            })
        })
    }

    #[cold]
    fn start_lazy_import(&mut self, resolver: FunctionId, binding: LazyBinding, dict: Option<HeapId>) -> RunResult<()> {
        let function = self.interns.get_function(resolver);
        if self
            .suspended_frames
            .iter()
            .chain(iter::once(&self.current_frame))
            .any(|frame| is_resolving(frame, resolver, binding, dict))
        {
            let name = self.interns.get_str(function.name.name_id);
            return Err(SimpleException::new_msg(
                ExcType::ImportError,
                format!("cannot resolve circular lazy import '{name}'"),
            )
            .into());
        }
        let mut frame = CallFrame::new_function(
            &function.code,
            self.stack.len(),
            0,
            self.exception_stack.len(),
            resolver,
            self.current_offset(),
            function_namespace(dict, self.heap),
        );
        frame.result = FrameResult::LazyImport(binding);
        self.push_frame(frame)
    }

    /// Installs the imported value only if code run during the import did not rebind the name.
    pub(super) fn finish_lazy_import(&mut self, binding: LazyBinding, value: &Value) -> RunResult<()> {
        let resolver = self.current_frame.function_id.expect("lazy import has a resolver");
        if let Some(spec) = self.interns.get_function(resolver).lazy_import.as_deref() {
            if spec.binds_root {
                self.check_lazy_root(spec, value)?;
            } else if !self.lazy_imports.targets.is_empty()
                && let Some(module) = self.lazy_target_module(spec)?
            {
                let attr_id = match spec.attribute {
                    Some(attribute) if attribute.is_vendored() => self
                        .interns
                        .get_string_id_by_name(self.interns.get_str(attribute))
                        .or(Some(attribute)),
                    other => other,
                };
                self.lazy_imports.remove_target(&module, attr_id);
            }
        }
        match binding {
            LazyBinding::Slot(slot) => {
                if matches!(self.globals[usize::from(slot)], Value::LazyImport(id) if id == resolver) {
                    self.set_global_slot(slot, value.clone_with_heap(self.heap));
                }
            }
            LazyBinding::Name(name) | LazyBinding::Attribute(name) => {
                let Some(id) = self
                    .current_frame
                    .namespace
                    .as_deref()
                    .and_then(FrameNamespace::dict_globals)
                else {
                    unreachable!("a named lazy binding has a namespace dict")
                };
                let HeapReadOutput::Dict(dict) = self.heap.read(id) else {
                    unreachable!("namespace is not a dict")
                };
                dict.resolve_lazy_import(
                    name,
                    resolver,
                    value,
                    matches!(binding, LazyBinding::Attribute(_)),
                    self,
                )?;
            }
            LazyBinding::Detached => {}
        }
        Ok(())
    }

    /// A file package can defer its child; a native or host module needs a module-valued attribute.
    fn check_lazy_root(&self, spec: &LazyImportSpec, value: &Value) -> RunResult<()> {
        let path = self.interns.get_str(spec.module);
        let (root, rest) = path.split_once('.').expect("unaliased dotted import");
        let child = rest.split_once('.').map_or(rest, |(child, _)| child);
        if let Some(module) = value.get_as::<Module>(self.heap) {
            self.check_lazy_package(module, &path[..root.len() + 1 + child.len()])
        } else {
            Ok(())
        }
    }

    /// Validates the next component while leaving the submodule itself deferred.
    fn check_lazy_package(&self, module: &Module, path: &str) -> RunResult<()> {
        let (parent, child) = path.rsplit_once('.').expect("submodule path");
        let can_defer = if module.namespace().is_some() {
            module.peek_attr("__path__", self).is_some()
        } else {
            module
                .peek_attr(child, self)
                .is_some_and(|value| value.get_as::<Module>(self.heap).is_some())
        };
        if can_defer {
            Ok(())
        } else {
            Err(ExcType::module_not_found_error(
                path,
                module.id().is_none().then_some(parent),
            ))
        }
    }
}

/// Interned parent and leaf identifiers for an absolute submodule path.
fn child_key(path: &str, interns: &Interns) -> Option<(StringId, StringId)> {
    let (parent, child) = path.rsplit_once('.')?;
    Some((
        interns.get_string_id_by_name(parent)?,
        interns.get_string_id_by_name(child)?,
    ))
}

/// A resolver's identity includes its binding and owning namespace, not just its bytecode.
fn is_resolving(frame: &CallFrame<'_>, resolver: FunctionId, binding: LazyBinding, dict: Option<HeapId>) -> bool {
    frame.function_id == Some(resolver)
        && matches!(frame.result, FrameResult::LazyImport(current) if current == binding || matches!(
            (current, binding),
            (LazyBinding::Name(a), LazyBinding::Attribute(b)) | (LazyBinding::Attribute(a), LazyBinding::Name(b)) if a == b
        ))
        && frame.namespace.as_deref().and_then(FrameNamespace::dict_globals) == dict
}
