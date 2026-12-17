//! Deferred imports run their original import bytecode in the binding's namespace.

use std::iter;

use super::{CallFrame, CallResult, FrameGlobals, FrameNamespace, FrameResult, Opcode, VM, function_namespace};
use crate::{
    exception_private::{ExcType, RunResult, SimpleException},
    heap::{HeapId, HeapReadOutput},
    intern::{FunctionId, StringId},
    value::Value,
};

/// Where a successful import can replace its marker. A resolver frame owns the namespace dict, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::bytecode) enum LazyBinding {
    Slot(u16),
    Name(StringId),
    /// An opaque marker copied through a dict can appear under a name that was never interned.
    Detached,
}

impl VM<'_> {
    /// Pushes the marker without consulting the finder. Dynamic `exec` can have separate locals.
    pub(super) fn load_lazy_import(&mut self, resolver: FunctionId) -> RunResult<()> {
        let (globals, locals) = self.frame_namespace();
        if locals.is_some_and(|id| globals != FrameGlobals::Dict(id)) {
            Err(SimpleException::new_msg(ExcType::SyntaxError, "'lazy import' is only allowed at module level").into())
        } else {
            self.push(Value::LazyImport(resolver));
            Ok(())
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
        name: Option<StringId>,
    ) -> RunResult<Option<CallResult>> {
        let binding = name.map_or(LazyBinding::Detached, LazyBinding::Name);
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
    pub(super) fn finish_lazy_import(&mut self, binding: LazyBinding, value: &Value) {
        let resolver = self.current_frame.function_id.expect("lazy import has a resolver");
        match binding {
            LazyBinding::Slot(slot) => {
                if matches!(self.globals[usize::from(slot)], Value::LazyImport(id) if id == resolver) {
                    self.set_global_slot(slot, value.clone_with_heap(self.heap));
                }
            }
            LazyBinding::Name(name) => {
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
                dict.resolve_lazy_import(name, resolver, value, self);
            }
            LazyBinding::Detached => {}
        }
    }
}

/// A resolver's identity includes its binding and owning namespace, not just its bytecode.
fn is_resolving(frame: &CallFrame<'_>, resolver: FunctionId, binding: LazyBinding, dict: Option<HeapId>) -> bool {
    frame.function_id == Some(resolver)
        && matches!(frame.result, FrameResult::LazyImport(current) if current == binding)
        && frame.namespace.as_deref().and_then(FrameNamespace::dict_globals) == dict
}
