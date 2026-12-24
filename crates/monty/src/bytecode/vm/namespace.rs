//! Frame namespaces: where a frame resolves names that are not stack slots.
//!
//! Ordinary frames resolve every name at compile time to a stack slot or a
//! `VM::globals` slot. Code compiled at runtime by `eval()` / `exec()` cannot:
//! its top level may run against a locals dict, an explicit globals dict, or
//! both, and functions it defines under a globals dict keep resolving their
//! globals through that dict at every call. [`FrameNamespace`] records which
//! case a frame is in; the descriptor owns the dict references it names.

use std::{iter, ops::Not};

use ahash::{AHashMap, AHashSet};

use super::{CallFrame, LazyBinding, VM};
use crate::{
    bytecode::{
        FrameExit, NAME_CALLABLE, NAME_CLASS, NAME_CLASS_CELL, NAME_GLOBAL_ONLY, NAME_IF_MISSING, NAME_REQUIRE_BINDING,
    },
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput},
    heap_data::CellValue,
    intern::{CompileInterns, FunctionId, StaticStrings, StringId},
    prepare::SnippetNames,
    types::{Dict, ForwardRef, PyTrait, Type},
    value::Value,
};

/// Where a frame's global names live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum FrameGlobals {
    /// The module's dense `VM::globals` array, addressed by slot.
    Slots,
    /// An explicit `exec()` / `eval()` globals dict, addressed by name. The
    /// frame owns a reference to it.
    Dict(HeapId),
}

/// The namespaces a frame resolves names through, for the frames that need
/// any: an ordinary frame (locals in stack slots, globals in `VM::globals`)
/// carries `None`, so the common case costs one null pointer.
///
/// Every `HeapId` here is OWNED by the frame: released exactly once by
/// `VM::cleanup_frame_state`, or handed to a serialized frame by
/// `CallFrame::serialize`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum FrameNamespace {
    /// A function or class body defined under an explicit globals dict: locals
    /// in stack slots, globals looked up by name in `globals`.
    Function {
        /// The `exec()` / `eval()` globals dict the function was defined under.
        globals: HeapId,
    },
    /// The top-level frame of an `eval()` / `exec()` snippet: names are looked
    /// up at runtime through `locals` (when present) and then `globals`.
    Snippet {
        /// Where the snippet's globals live.
        globals: FrameGlobals,
        /// The snippet's locals dict, if it runs with one distinct from its globals.
        locals: Option<HeapId>,
        /// Bound slot globals shadow `locals`: the lookup order CPython's
        /// `get_type_hints` gives a class forward reference (module, then class).
        #[serde(default, skip_serializing_if = "Not::not")]
        globals_first: bool,
        /// What a name nothing resolves loads as.
        #[serde(default)]
        missing: MissingNames,
    },
    /// A frame running an `__annotate__` function (PEP 649): names resolve by
    /// name through `classdict`, a copy of the class namespace for a class's
    /// annotations, then `globals` — CPython's `LOAD_FROM_DICT_OR_GLOBALS` —
    /// with `missing` supplying CPython's "fake globals" for `FORWARDREF` and `STRING`.
    Annotate {
        /// Where the function's globals live.
        globals: FrameGlobals,
        /// The class namespace consulted first, for a class's `__annotate__`.
        classdict: Option<HeapId>,
        /// What a name nothing resolves loads as.
        missing: MissingNames,
    },
}

/// What a snippet does with a name nothing resolves.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) enum MissingNames {
    /// Ask the host for a slot global, then raise `NameError`.
    #[default]
    Raise,
    /// Load a `ForwardRef` stringifier instead: an annotation evaluating in
    /// `annotationlib.Format.FORWARDREF`, where every operation on the result
    /// composes source text (see `types/forward_ref.rs`).
    ForwardRef {
        /// The function or class the annotation belongs to, or `None`; OWNED.
        owner: Value,
        /// Whether the annotation was written in a class body.
        is_class: bool,
        /// Stringify every name, bound or not: annotationlib's retry after an
        /// annotation raised, which runs it against empty globals.
        every_name: bool,
    },
    /// Raise `NameError` without asking the host: the plain evaluation
    /// `annotationlib`'s `FORWARDREF` tries first, which must never suspend.
    NameError,
}

impl<C: ContainsHeap> DropWithContext<C> for MissingNames {
    fn drop_with(self, ctx: &mut C) {
        if let Self::ForwardRef { owner, .. } = self {
            owner.drop_with(ctx);
        }
    }
}

impl FrameNamespace {
    /// The globals dict a function created in this frame must carry, so its
    /// own frames resolve globals the same way; `None` for slot globals.
    pub(crate) fn dict_globals(&self) -> Option<HeapId> {
        match self {
            Self::Snippet {
                globals: FrameGlobals::Slots,
                ..
            }
            | Self::Annotate {
                globals: FrameGlobals::Slots,
                ..
            } => None,
            Self::Function { globals }
            | Self::Snippet {
                globals: FrameGlobals::Dict(globals),
                ..
            }
            | Self::Annotate {
                globals: FrameGlobals::Dict(globals),
                ..
            } => Some(*globals),
        }
    }
}

/// The namespace for a frame of a function that carries `globals`: an owned
/// reference to the dict (inc_ref'd here), or `None` for slot globals.
#[inline]
pub(crate) fn function_namespace(globals: Option<HeapId>, heap: &impl ContainsHeap) -> Option<Box<FrameNamespace>> {
    globals.map(|globals| {
        heap.heap().inc_ref(globals);
        Box::new(FrameNamespace::Function { globals })
    })
}

impl<C: ContainsHeap> DropWithContext<C> for FrameNamespace {
    fn drop_with(self, ctx: &mut C) {
        match self {
            Self::Function { globals } => ctx.dec_ref(globals),
            Self::Snippet {
                globals,
                locals,
                missing,
                ..
            }
            | Self::Annotate {
                globals,
                classdict: locals,
                missing,
            } => {
                if let FrameGlobals::Dict(globals) = globals {
                    ctx.dec_ref(globals);
                }
                if let Some(locals) = locals {
                    ctx.dec_ref(locals);
                }
                missing.drop_with(ctx);
            }
        }
    }
}

impl<'h> VM<'h> {
    /// The namespace an `eval()` / `exec()` snippet runs in, from the call's
    /// `globals` / `locals` dicts (owned references, or `None`), and the mode
    /// its top level compiles in.
    ///
    /// Without a `globals` dict the snippet inherits the caller's: a snippet
    /// frame's own namespace (so nested implicit calls share it), a
    /// dict-namespaced function's dict, or the module slots. Without a
    /// `locals` dict a function frame contributes a snapshot of its locals
    /// (PEP 667), a module frame nothing.
    pub(crate) fn snippet_namespace(
        &mut self,
        globals: Option<HeapId>,
        locals: Option<HeapId>,
    ) -> RunResult<(SnippetNames, Box<FrameNamespace>)> {
        let locals = if globals.is_none() && locals.is_none() && self.namespace_frame().code.class_namespace {
            let frame = self.namespace_frame();
            let mapping = &self.stack[frame.stack_base()];
            let Some(dict) = mapping
                .ref_id()
                .filter(|id| matches!(self.heap.get(*id), HeapData::Dict(_)))
            else {
                return Err(ExcType::not_implemented("eval and exec require a dict class namespace").into());
            };
            self.heap.inc_ref(dict);
            Some(dict)
        } else {
            locals
        };
        let (globals, locals) = match globals {
            Some(dict) => (FrameGlobals::Dict(dict), locals),
            None => match self.namespace_frame().namespace.as_deref() {
                Some(FrameNamespace::Snippet {
                    globals,
                    locals: frame_locals,
                    ..
                }) => {
                    let (globals, frame_locals) = (*globals, *frame_locals);
                    if let FrameGlobals::Dict(dict) = globals {
                        self.heap.inc_ref(dict);
                    }
                    let locals = match (locals, frame_locals) {
                        (Some(dict), _) => Some(dict),
                        (None, Some(dict)) => {
                            self.heap.inc_ref(dict);
                            Some(dict)
                        }
                        (None, None) => None,
                    };
                    (globals, locals)
                }
                Some(FrameNamespace::Function { globals }) => {
                    let dict = *globals;
                    let locals = match locals {
                        Some(dict) => Some(dict),
                        None => Some(self.snapshot_locals()?),
                    };
                    self.heap.inc_ref(dict);
                    (FrameGlobals::Dict(dict), locals)
                }
                // An annotation's `eval()` sees the annotate function's globals and locals.
                Some(FrameNamespace::Annotate { globals, .. }) => {
                    let globals = *globals;
                    let locals = match locals {
                        Some(dict) => Some(dict),
                        None => Some(self.snapshot_locals()?),
                    };
                    if let FrameGlobals::Dict(dict) = globals {
                        self.heap.inc_ref(dict);
                    }
                    (globals, locals)
                }
                None => {
                    let locals = match (locals, self.namespace_frame().function_id) {
                        (Some(dict), _) => Some(dict),
                        (None, Some(_)) => Some(self.snapshot_locals()?),
                        (None, None) => None,
                    };
                    (FrameGlobals::Slots, locals)
                }
            },
        };
        let names = match (globals, locals) {
            (FrameGlobals::Dict(_), _) => SnippetNames::NameOverDict,
            (FrameGlobals::Slots, Some(_)) => SnippetNames::NameOverSlots,
            (FrameGlobals::Slots, None) => SnippetNames::Slots,
        };
        Ok((
            names,
            Box::new(FrameNamespace::Snippet {
                globals,
                locals,
                globals_first: false,
                missing: MissingNames::Raise,
            }),
        ))
    }

    /// Admits a snippet before publishing its compilation and installing its frame.
    /// A recursion-limit rejection discards both the overlay and the owned namespace.
    /// `overlay` is `None` when `func_id` is already committed (a cached hint snippet).
    pub(crate) fn push_snippet_frame(
        &mut self,
        func_id: FunctionId,
        overlay: Option<CompileInterns<'_>>,
        namespace: Box<FrameNamespace>,
    ) -> RunResult<()> {
        let mut namespace_guard = DropGuard::new(namespace, self);
        let (_, vm) = namespace_guard.as_parts_mut();
        debug_assert!(!vm.current_frame.is_parked, "snippet needs an executing caller");
        vm.incr_recursion()?;
        // Publication makes the code borrowable for the run. Nothing fallible or
        // re-entrant may intervene between admission and installing the frame.
        if let Some(overlay) = overlay {
            overlay.commit();
        }
        let (namespace, vm) = namespace_guard.into_parts();
        let code = &vm.interns.get_function(func_id).code;
        let frame = CallFrame::new_function(
            code,
            vm.stack.len(),
            0,
            vm.exception_stack.len(),
            func_id,
            vm.current_offset(),
            Some(namespace),
        );
        vm.push_admitted_frame(frame);
        Ok(())
        // drop-lint: ignore drop std::option::Option<CompileInterns<'_>> — Rejected code has only immediate constants.
    }

    /// The dict `locals()` returns in the current frame.
    ///
    /// A snippet with a locals dict returns that dict itself; one that runs
    /// straight in a globals dict returns the dict. Every other frame gets a
    /// snapshot: named stack slots for a function, bound slots for a module.
    pub(crate) fn locals_dict(&mut self) -> RunResult<Value> {
        let frame = self.namespace_frame();
        if frame.code.class_namespace {
            return Ok(self.stack[frame.stack_base()].clone_with_heap(self.heap));
        }
        let dict_id = match frame.namespace.as_deref() {
            Some(
                FrameNamespace::Snippet { locals: Some(dict), .. }
                | FrameNamespace::Snippet {
                    globals: FrameGlobals::Dict(dict),
                    locals: None,
                    ..
                },
            ) => {
                let dict = *dict;
                self.heap.inc_ref(dict);
                dict
            }
            Some(FrameNamespace::Snippet {
                globals: FrameGlobals::Slots,
                locals: None,
                ..
            }) => self.snapshot_globals()?,
            Some(FrameNamespace::Function { .. } | FrameNamespace::Annotate { .. }) => self.snapshot_locals()?,
            None if self.namespace_frame().function_id.is_none() => self.snapshot_globals()?,
            None => self.snapshot_locals()?,
        };
        Ok(Value::Ref(dict_id))
    }

    /// The dict `globals()` returns in the current frame.
    ///
    /// A snippet or function running under an explicit globals dict returns
    /// that dict itself; any frame backed by module slots gets a fresh snapshot
    /// of the bound module globals.
    pub(crate) fn globals_dict(&mut self) -> RunResult<Value> {
        let dict_id = match self
            .namespace_frame()
            .namespace
            .as_deref()
            .and_then(FrameNamespace::dict_globals)
        {
            Some(dict) => {
                self.heap.inc_ref(dict);
                dict
            }
            None => self.snapshot_globals()?,
        };
        Ok(Value::Ref(dict_id))
    }

    /// A fresh dict of the bound module globals, for `globals()` and module-scope `locals()`.
    fn snapshot_globals(&mut self) -> RunResult<HeapId> {
        let dict_id = self.heap.allocate(HeapData::Dict(Dict::new()));
        // Owned by the guard until every entry is in, so a failed insert frees it.
        let mut dict_guard = DropGuard::new(Value::Ref(dict_id), self);
        let (_, this) = dict_guard.as_parts_mut();
        for slot in 0..this.global_names.len() {
            if !matches!(this.globals[slot], Value::Undefined) {
                let name_id = this.global_names.names()[slot];
                let value = this.globals[slot].clone_with_heap(this.heap);
                this.namespace_set(dict_id, name_id, value)?;
            }
        }
        let (dict, _) = dict_guard.into_parts();
        Ok(dict.into_ref_id().expect("snapshot dict is a heap reference"))
    }

    /// `LoadName`: resolves `name_id` through the frame's namespace and pushes it.
    ///
    /// With slot globals the tail of the lookup is [`load_global`](Self::load_global)
    /// (or the callable variant under `NAME_CALLABLE`), so builtins, module
    /// dunders and the host `NameLookup` suspension behave exactly as for
    /// compiled code. Dict globals see the dict and builtins only: CPython
    /// resolves nothing else for `exec(src, {})`.
    pub(super) fn load_name(&mut self, slot: u16, name_id: StringId, flags: u8) -> RunResult<Option<FrameExit>> {
        if flags & NAME_CLASS != 0 {
            let value = self.class_namespace_get(name_id)?;
            if let Some(value) = value {
                self.push(value);
                return Ok(None);
            }
            if flags & NAME_CLASS_CELL != 0 {
                self.load_cell(slot)?;
                return Ok(None);
            }
        }
        let (globals, locals) = self.frame_namespace();
        let stringify = self.frame_stringifies_names();
        let without_host = self.frame_names_without_host();
        if stringify == Some(true) {
            let stringifier = self.stringifier(name_id);
            self.push(stringifier);
            return Ok(None);
        }
        if flags & NAME_GLOBAL_ONLY == 0
            && let Some(locals) = locals
        {
            if globals == FrameGlobals::Slots
                && self.frame_globals_first()
                && !matches!(self.globals[usize::from(slot)], Value::Undefined)
            {
                let value = self.globals[usize::from(slot)].clone_with_heap(self.heap);
                self.push_import_binding(value, LazyBinding::Slot(slot), None)?;
                return Ok(None);
            }
            if let Some(value) = self.namespace_get(locals, name_id)? {
                self.push_import_binding(value, LazyBinding::Name(name_id), Some(locals))?;
                return Ok(None);
            }
        }
        match globals {
            FrameGlobals::Slots if flags & NAME_REQUIRE_BINDING != 0 => {
                let value = &self.globals[usize::from(slot)];
                if matches!(value, Value::Undefined) {
                    Err(self.name_error(slot, Some(name_id)))
                } else {
                    self.push_import_binding(value.clone_with_heap(self.heap), LazyBinding::Slot(slot), None)?;
                    Ok(None)
                }
            }
            FrameGlobals::Slots if flags & NAME_CALLABLE != 0 && stringify.is_none() && !without_host => {
                self.load_global_callable(slot, name_id)?;
                Ok(None)
            }
            // An unresolved name stringifies, or raises, rather than asking the host.
            FrameGlobals::Slots => match self.load_global(slot)? {
                Some(FrameExit::NameLookup { .. }) if stringify.is_some() => {
                    let stringifier = self.stringifier(name_id);
                    self.push(stringifier);
                    Ok(None)
                }
                Some(FrameExit::NameLookup { .. }) if without_host => {
                    Err(ExcType::name_error(self.interns.get_str(name_id)).into())
                }
                exit => Ok(exit),
            },
            FrameGlobals::Dict(dict) => {
                if let Some(value) = self.namespace_get(dict, name_id)? {
                    self.push_import_binding(value, LazyBinding::Name(name_id), Some(dict))?;
                } else if flags & NAME_REQUIRE_BINDING != 0 {
                    return Err(self.name_error(slot, Some(name_id)));
                } else if flags & NAME_CLASS != 0
                    && self.interns.static_string(name_id) == Some(StaticStrings::DunderName)
                {
                    // With explicit globals CPython finds the builtins module's own __name__.
                    self.push(Value::from_str("builtins", self.heap));
                } else if let Some(builtin) = self.builtin_for_name(name_id) {
                    self.push(builtin);
                } else if stringify.is_some() {
                    let stringifier = self.stringifier(name_id);
                    self.push(stringifier);
                } else {
                    return Err(ExcType::name_error(self.interns.get_str(name_id)).into());
                }
                Ok(None)
            }
        }
    }

    /// Whether the running code was compiled under `from __future__ import
    /// annotations`, which an `eval()` / `exec()` it calls inherits.
    pub(crate) fn frame_future_annotations(&self) -> bool {
        self.current_frame.code.future_annotations()
    }

    /// Whether the current frame stringifies unresolved names, and if so whether
    /// it stringifies every name (see [`MissingNames::ForwardRef`]).
    fn frame_stringifies_names(&self) -> Option<bool> {
        match self.current_frame.namespace.as_deref() {
            Some(
                FrameNamespace::Snippet {
                    missing: MissingNames::ForwardRef { every_name, .. },
                    ..
                }
                | FrameNamespace::Annotate {
                    missing: MissingNames::ForwardRef { every_name, .. },
                    ..
                },
            ) => Some(*every_name),
            _ => None,
        }
    }

    /// Whether the current frame raises `NameError` for a name the host would
    /// otherwise be asked for (see [`MissingNames::NameError`]).
    fn frame_names_without_host(&self) -> bool {
        matches!(
            self.current_frame.namespace.as_deref(),
            Some(
                FrameNamespace::Snippet {
                    missing: MissingNames::NameError,
                    ..
                } | FrameNamespace::Annotate {
                    missing: MissingNames::NameError,
                    ..
                }
            )
        )
    }

    /// A new `ForwardRef` stringifier for `name_id`, owned by the current frame's annotation owner.
    fn stringifier(&mut self, name_id: StringId) -> Value {
        let Some(
            FrameNamespace::Snippet {
                globals,
                missing: MissingNames::ForwardRef { owner, is_class, .. },
                ..
            }
            | FrameNamespace::Annotate {
                globals,
                missing: MissingNames::ForwardRef { owner, is_class, .. },
                ..
            },
        ) = self.current_frame.namespace.as_deref()
        else {
            unreachable!("stringifier requested outside a FORWARDREF evaluation")
        };
        if let FrameGlobals::Dict(dict) = globals {
            self.heap.inc_ref(*dict);
        }
        let forward_ref = ForwardRef::stringifier(
            Value::InternString(name_id),
            owner.clone_with_heap(self.heap),
            *is_class,
            *globals,
        );
        Value::allocate(forward_ref, self.heap)
    }

    /// Whether a `FORWARDREF` annotation evaluation is on the stack, during
    /// which every stringifier composes source text (see `types/forward_ref.rs`).
    pub(crate) fn in_forward_ref_evaluation(&self) -> bool {
        self.suspended_frames
            .iter()
            .chain(iter::once(&self.current_frame))
            .any(|frame| {
                matches!(
                    frame.namespace.as_deref(),
                    Some(
                        FrameNamespace::Snippet {
                            missing: MissingNames::ForwardRef { .. },
                            ..
                        } | FrameNamespace::Annotate {
                            missing: MissingNames::ForwardRef { .. },
                            ..
                        }
                    )
                )
            })
    }

    /// `StoreName`: pops the value and binds `name_id` in the locals dict when
    /// there is one (and `NAME_GLOBAL_ONLY` is clear), else in the globals.
    pub(super) fn store_name(&mut self, slot: u16, name_id: StringId, flags: u8) -> RunResult<()> {
        if flags & NAME_IF_MISSING != 0 {
            match self.class_namespace_get(name_id) {
                Ok(None) => {}
                found => {
                    self.pop().drop_with(self);
                    return found.map(|value| value.drop_with(self));
                }
            }
        }
        let value = self.pop();
        if flags & NAME_CLASS != 0 {
            let mut mapping = self.stack[self.current_frame.stack_base()].clone_with_heap(self.heap);
            let result = mapping.py_setitem(Value::InternString(name_id), value, self);
            mapping.drop_with(self);
            return result;
        }
        match self.frame_namespace() {
            (_, Some(locals)) if flags & NAME_GLOBAL_ONLY == 0 => self.namespace_set(locals, name_id, value),
            (FrameGlobals::Slots, _) => {
                self.set_global_slot(slot, value);
                Ok(())
            }
            (FrameGlobals::Dict(dict), _) => self.namespace_set(dict, name_id, value),
        }
    }

    /// `DeleteName`: unbinds `name_id` where [`store_name`](Self::store_name)
    /// would bind it; `NameError` if it is not bound there.
    pub(super) fn delete_name(&mut self, slot: u16, name_id: StringId, flags: u8) -> RunResult<()> {
        if flags & NAME_CLASS != 0 {
            let mapping = self.stack[self.current_frame.stack_base()].clone_with_heap(self.heap);
            let result = mapping.py_delitem(Value::InternString(name_id), self);
            mapping.drop_with(self);
            return match result {
                // CPython's DELETE_NAME replaces any Python exception from __delitem__.
                Err(error @ RunError::Exc(_)) => {
                    error.drop_with(self);
                    Err(ExcType::name_error(self.interns.get_str(name_id)).into())
                }
                other => other,
            };
        }
        let removed = match self.frame_namespace() {
            (_, Some(locals)) if flags & NAME_GLOBAL_ONLY == 0 => self.namespace_pop(locals, name_id)?,
            (FrameGlobals::Slots, _) => return self.delete_global(slot),
            (FrameGlobals::Dict(dict), _) => self.namespace_pop(dict, name_id)?,
        };
        if removed {
            Ok(())
        } else {
            Err(ExcType::name_error(self.interns.get_str(name_id)).into())
        }
    }

    /// Builds the dict `locals()` reports for the current frame: a snapshot of
    /// its named stack slots, with captured variables read through their cells
    /// (PEP 667 semantics — writes to the dict never reach the frame).
    ///
    /// Returns an owned reference to the new dict.
    pub(crate) fn snapshot_locals(&mut self) -> RunResult<HeapId> {
        let dict_id = self.heap.allocate(HeapData::Dict(Dict::new()));
        // Owned by the guard until every entry is in, so a failed insert frees it.
        let mut dict_guard = DropGuard::new(Value::Ref(dict_id), self);
        let (_, this) = dict_guard.as_parts_mut();
        let frame = this.namespace_frame();
        let base = frame.stack_base();
        let code = frame.code;
        let names = (0..frame.locals_count).filter_map(|slot| {
            code.local_name(slot)
                .filter(|name_id| *name_id != StringId::default())
                .map(|name_id| (usize::from(slot), name_id))
        });
        let function = frame.function_id.map(|id| this.interns.get_function(id));
        let captured_params: AHashMap<usize, usize> = function
            .into_iter()
            .flat_map(|func| func.cell_var_slots.iter().zip(&func.cell_param_indices))
            .filter_map(|(cell, param)| param.map(|slot| (slot, cell.index())))
            .collect();
        let cell_slots: AHashSet<usize> = function
            .into_iter()
            .flat_map(|func| {
                func.cell_var_slots
                    .iter()
                    .chain(&func.free_var_slots)
                    .map(|slot| slot.index())
            })
            .collect();
        for (slot, name_id) in names.clone().filter(|(slot, _)| !cell_slots.contains(slot)) {
            // Read captured parameters through their cells at their original positions.
            let value = if let Some(&cell) = captured_params.get(&slot) {
                this.stack[base + cell]
                    .get_as::<CellValue>(this.heap)
                    .expect("captured parameter has a cell")
                    .0
                    .clone_with_heap(this.heap)
            } else {
                this.stack[base + slot].clone_with_heap(this.heap)
            };
            this.snapshot_entry(dict_id, name_id, value)?;
        }
        for (slot, name_id) in names.filter(|(slot, _)| cell_slots.contains(slot)) {
            let value = this.stack[base + slot]
                .get_as::<CellValue>(this.heap)
                .map_or(Value::Undefined, |cell| cell.0.clone_with_heap(this.heap));
            this.snapshot_entry(dict_id, name_id, value)?;
        }
        let (dict, _) = dict_guard.into_parts();
        Ok(dict.into_ref_id().expect("snapshot dict is a heap reference"))
    }

    /// Finds the Python caller for namespace-sensitive builtins invoked by frozen code.
    /// Private continuation locals must never escape through `globals()`, `locals()`, `eval()` or `exec()`.
    fn namespace_frame(&self) -> &CallFrame<'h> {
        self.suspended_frames
            .iter()
            .chain(iter::once(&self.current_frame))
            .rev()
            .find(|frame| {
                frame
                    .function_id
                    .is_none_or(|id| !self.interns.is_internal_function(id))
            })
            .expect("frozen code has a Python caller")
    }

    /// The caller frame's module name (`__name__`), for synthesizing a new
    /// class's `__module__`: the `"__name__"` entry of an explicit globals dict
    /// when bound, otherwise `'__main__'`.
    pub(crate) fn caller_module_name(&self) -> Value {
        if let Some(globals) = self
            .namespace_frame()
            .namespace
            .as_deref()
            .and_then(FrameNamespace::dict_globals)
            && let HeapData::Dict(dict) = self.heap.get(globals)
            && let Some(name) = dict.get_by_str("__name__", self.heap, self.interns)
        {
            name.clone_with_heap(self.heap)
        } else {
            Value::InternString(self.interns.intern_static(StaticStrings::DunderMain))
        }
    }

    /// Stores one `locals()` entry, skipping unbound slots.
    fn snapshot_entry(&mut self, dict_id: HeapId, name_id: StringId, value: Value) -> RunResult<()> {
        if matches!(value, Value::Undefined) {
            Ok(())
        } else {
            self.namespace_set(dict_id, name_id, value)
        }
    }

    /// The globals and locals the current frame resolves names through.
    ///
    /// A frame with no namespace resolves like compiled module code.
    pub(super) fn frame_namespace(&self) -> (FrameGlobals, Option<HeapId>) {
        match self.current_frame.namespace.as_deref() {
            None => (FrameGlobals::Slots, None),
            Some(FrameNamespace::Function { globals }) => (FrameGlobals::Dict(*globals), None),
            Some(FrameNamespace::Snippet { globals, locals, .. }) => (*globals, *locals),
            Some(FrameNamespace::Annotate { globals, classdict, .. }) => (*globals, *classdict),
        }
    }

    /// Whether the current frame is a snippet whose bound slot globals shadow its locals.
    fn frame_globals_first(&self) -> bool {
        matches!(
            self.current_frame.namespace.as_deref(),
            Some(FrameNamespace::Snippet {
                globals_first: true,
                ..
            })
        )
    }

    /// A class namespace can supply names dynamically through its subscription protocol.
    fn class_namespace_get(&mut self, name_id: StringId) -> RunResult<Option<Value>> {
        let mapping = self.stack[self.current_frame.stack_base()].clone_with_heap(self.heap);
        let vm = &mut *self;
        defer_drop!(mapping, vm);
        if let Value::Ref(id) = mapping
            && mapping.py_type(vm) == Type::Dict
        {
            return vm.namespace_get(*id, name_id);
        }
        match mapping.py_getitem(&Value::InternString(name_id), vm) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.is_catchable(ExcType::KeyError) => {
                error.drop_with(vm);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Looks `name_id` up in a namespace dict, returning an owned value.
    fn namespace_get(&mut self, dict_id: HeapId, name_id: StringId) -> RunResult<Option<Value>> {
        let HeapReadOutput::Dict(dict) = self.heap.read(dict_id) else {
            return Err(RunError::internal("namespace is not a dict"));
        };
        dict.dict_get(&Value::InternString(name_id), self)
    }

    /// Binds `name_id` to `value` in a namespace dict, releasing any old value.
    fn namespace_set(&mut self, dict_id: HeapId, name_id: StringId, value: Value) -> RunResult<()> {
        let HeapReadOutput::Dict(dict) = self.heap.read(dict_id) else {
            value.drop_with(self);
            return Err(RunError::internal("namespace is not a dict"));
        };
        let old = dict.set(Value::InternString(name_id), value, self)?;
        old.drop_with(self);
        Ok(())
    }

    /// Removes `name_id` from a namespace dict; `false` if it was not bound.
    fn namespace_pop(&mut self, dict_id: HeapId, name_id: StringId) -> RunResult<bool> {
        let HeapReadOutput::Dict(dict) = self.heap.read(dict_id) else {
            return Err(RunError::internal("namespace is not a dict"));
        };
        match dict.pop(&Value::InternString(name_id), self)? {
            Some((key, value)) => {
                key.drop_with(self);
                value.drop_with(self);
                Ok(true)
            }
            None => Ok(false),
        }
    }
}
