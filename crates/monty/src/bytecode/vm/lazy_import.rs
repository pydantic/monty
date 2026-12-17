//! Deferred imports run their original import bytecode in the binding's namespace.

use std::{
    collections::{BTreeMap, BTreeSet},
    iter, mem,
};

use super::{CallFrame, CallResult, FrameGlobals, FrameNamespace, FrameResult, Opcode, VM, function_namespace};
use crate::{
    exception_private::{ExcType, ExcTypeExt, RunResult, SimpleException},
    function::LazyImportSpec,
    heap::{DropGuard, HeapData, HeapId, HeapReadOutput},
    intern::{FunctionId, Interns, StringId},
    types::{Module, Set},
    value::Value,
};

/// Session-local import targets. Children of an unaliased dotted import can be reached
/// through any reference to the parent module, independently of the root binding.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct LazyImports {
    children: BTreeMap<(StringId, StringId), StringId>,
    pending: BTreeSet<LazyTarget>,
}

/// A module, or one attribute to import from it.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
struct LazyTarget {
    module: String,
    attribute: Option<StringId>,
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

impl VM<'_> {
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
        let targets = mem::take(&mut self.lazy_imports.pending);
        let result = self.snapshot_lazy_targets(&targets);
        self.lazy_imports.pending = targets;
        result
    }

    /// An absent module attribute may be a child requested by `lazy import pkg.child`.
    pub(crate) fn lazy_child_path(&self, parent: &Module, child: &str) -> Option<StringId> {
        if self.lazy_imports.children.is_empty() {
            return None;
        }
        let key = (
            self.interns.get_string_id_by_name(parent.name_str(self.interns))?,
            self.interns.get_string_id_by_name(child)?,
        );
        self.lazy_imports.children.get(&key).copied()
    }

    /// Loads just the child being read; any siblings remain pending.
    pub(crate) fn resolve_lazy_child(&mut self, parent: HeapId, path: StringId) -> RunResult<CallResult> {
        let name = self.interns.get_str(path);
        self.import_file_submodule(parent, name).unwrap_or_else(|| {
            let package = match self.heap.get(parent) {
                HeapData::Module(module) if module.id().is_none() => Some(module.name_str(self.interns)),
                _ => None,
            };
            Err(ExcType::module_not_found_error(name, package))
        })
    }

    /// A loaded module is no longer pending, even if its parent attribute is later deleted.
    pub(super) fn finish_lazy_module(&mut self, name: &str) {
        if !self.lazy_imports.pending.is_empty() {
            self.lazy_imports.pending.remove(&LazyTarget {
                module: name.to_owned(),
                attribute: None,
            });
        }
        if !self.lazy_imports.children.is_empty()
            && let Some(key) = child_key(name, self.interns)
        {
            self.lazy_imports.children.remove(&key);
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

    fn snapshot_lazy_targets(&mut self, targets: &BTreeSet<LazyTarget>) -> RunResult<Value> {
        let mut guard = DropGuard::new(Set::new(), self);
        let (names, vm) = guard.as_parts_mut();
        for (index, target) in targets.iter().enumerate() {
            vm.heap.tracker().check_memory_time_every(index)?;
            if !vm.lazy_target_loaded(target) {
                let suffix = target.attribute.map_or("", |attribute| vm.interns.get_str(attribute));
                let name = vm.copy_lazy_path(&target.module, suffix)?;
                names.add(Value::from_str(name, vm.heap), vm)?;
            }
        }
        let (names, vm) = guard.into_parts();
        Ok(Value::allocate(names, vm.heap))
    }

    /// Records pending names independently of how the root is bound.
    fn register_lazy_import(&mut self, spec: &LazyImportSpec) -> RunResult<()> {
        let Some(target) = self.lazy_target(spec)? else {
            return Ok(());
        };
        if spec.binds_root {
            let path = target.module.as_str();
            for prefix in path
                .match_indices('.')
                .skip(1)
                .map(|(end, _)| &path[..end])
                .chain(iter::once(path))
            {
                if self.loaded_lazy_module(prefix).is_none()
                    && let Some(key) = child_key(prefix, self.interns)
                    && !self.lazy_imports.children.contains_key(&key)
                {
                    self.heap.tracker().check_allocation(64)?;
                    let id = self
                        .interns
                        .get_string_id_by_name(prefix)
                        .expect("compiled submodule path");
                    self.lazy_imports.children.insert(key, id);
                }
            }
        }
        if !self.lazy_target_loaded(&target) && !self.lazy_imports.pending.contains(&target) {
            self.heap.tracker().check_allocation(128)?;
            self.lazy_imports.pending.insert(target);
        }
        Ok(())
    }

    /// A relative target may have no package. Leave its error for the first use.
    fn lazy_target(&self, spec: &LazyImportSpec) -> RunResult<Option<LazyTarget>> {
        let path = self.interns.get_str(spec.module);
        let suffix = path.trim_start_matches('.');
        let level = path.len() - suffix.len();
        let (base, suffix) = if level == 0 {
            (path, "")
        } else if let Ok(base) = self.relative_base(level) {
            (base, suffix)
        } else {
            return Ok(None);
        };
        let module = self.copy_lazy_path(base, suffix)?;
        Ok(Some(LazyTarget {
            module,
            attribute: spec.attribute,
        }))
    }

    /// Preflights the whole name, including any relative suffix or imported attribute.
    fn copy_lazy_path(&self, base: &str, suffix: &str) -> RunResult<String> {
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
    fn lazy_target_loaded(&self, target: &LazyTarget) -> bool {
        self.loaded_lazy_module(&target.module).is_some_and(|id| {
            target.attribute.is_none_or(|attribute| match self.heap.get(id) {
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
            } else if !self.lazy_imports.pending.is_empty()
                && let Some(target) = self.lazy_target(spec)?
            {
                self.lazy_imports.pending.remove(&target);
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

    /// A non-package cannot defer a child, except a native alias such as `os.path`.
    fn check_lazy_root(&self, spec: &LazyImportSpec, value: &Value) -> RunResult<()> {
        let path = self.interns.get_str(spec.module);
        let (root, rest) = path.split_once('.').expect("unaliased dotted import");
        let child = rest.split_once('.').map_or(rest, |(child, _)| child);
        if let Some(module) = value.get_as::<Module>(self.heap)
            && module.id().is_none()
            && module.peek_attr("__path__", self).is_none()
            && !module
                .peek_attr(child, self)
                .is_some_and(|value| module.namespace().is_none() && value.get_as::<Module>(self.heap).is_some())
        {
            Err(ExcType::module_not_found_error(
                &path[..root.len() + 1 + child.len()],
                Some(root),
            ))
        } else {
            Ok(())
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
