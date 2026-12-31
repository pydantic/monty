//! Attribute access helpers for the VM.

use std::mem;

use super::VM;
use crate::{
    bytecode::{Opcode, vm::CallResult},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{ContainsHeap, DropWithContext, Heap, HeapData, HeapReadOutput},
    intern::StringId,
    types::{Instance, Module, descriptor, str::PyStr},
    value::Value,
};

/// What a suspended lazy attribute lookup does with the host's answer when it
/// resumes, instead of pushing the value (or raising `AttributeError` on
/// `Undefined`) the way `obj.attr` does.
///
/// Produced by the `getattr()` / `hasattr()` builtins. It rides on
/// [`CallResult::AttrLookup`] and `FrameExit::AttrLookup`, and is armed on
/// [`VM::pending_lookup_effect`] once the lookup reaches the host, so it
/// survives a dump/restore of the suspended session. A lookup that never
/// reaches a host (no host, or a synchronous nested call) is `Undefined`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum PendingLookupEffect {
    /// `hasattr()`: push `True` for a served value (which is dropped),
    /// `False` for `Undefined`.
    HasAttr,
    /// `getattr(obj, name, default)`: push `default` for `Undefined`. Owns
    /// the heap reference until the resume consumes it.
    Default(Value),
    /// A class-pattern attribute read (`MatchAttr`): pushes the served value
    /// (or `None` for `Undefined`) itself and yields the match flag, so the
    /// resumed instruction lands the same `[value, bool]` pair it pushes
    /// when the attribute is answered synchronously.
    MatchAttr,
}

impl PendingLookupEffect {
    /// The value to push for the host's answer: `Some(value)` for a served
    /// attribute, `None` for `Undefined`.
    pub(crate) fn apply(self, answer: Option<Value>, vm: &mut VM<'_>) -> Value {
        match (self, answer) {
            (Self::HasAttr, Some(value)) => {
                value.drop_with(vm);
                Value::Bool(true)
            }
            (Self::HasAttr, None) => Value::Bool(false),
            (Self::Default(default), Some(value)) => {
                default.drop_with(vm);
                value
            }
            (Self::Default(default), None) => default,
            (Self::MatchAttr, Some(value)) => {
                vm.push(value);
                Value::Bool(true)
            }
            (Self::MatchAttr, None) => {
                vm.push(Value::None);
                Value::Bool(false)
            }
        }
        // drop-lint: ignore drop (bytecode::vm::attr::PendingLookupEffect, std::option::Option<value::Value>) -- TODO: triage
    }
}

impl<C: ContainsHeap> DropWithContext<C> for PendingLookupEffect {
    fn drop_with(self, heap: &mut C) {
        if let Self::Default(value) = self {
            value.drop_with(heap);
        }
    }
}

impl VM<'_> {
    /// Borrow the receiver only while reading its field. A possible data descriptor
    /// or an absent field needs the normal attribute machinery.
    #[inline]
    pub(super) fn instance_field(&self, obj: &Value, name: StringId) -> Option<&Value> {
        let instance = obj.get_as::<Instance>(self.heap)?;
        let HeapData::Class(class) = self.heap.get(instance.class()) else {
            unreachable!("instance owns its class")
        };
        if !class.data_descriptor_free() {
            return None;
        }
        instance.attrs().get_by_interned(name, self.heap, self.interns)
    }

    /// Read `local.first.second` without pushing either receiver. No Python
    /// code runs while the intermediate value is borrowed from the first field.
    pub(super) fn load_local_attr_chain(&mut self) -> RunResult<()> {
        let [slot, op1, lo1, hi1, op2, lo2, hi2] = self.current_frame.fetch_array();
        debug_assert_eq!([op1, op2], [Opcode::LoadAttr as u8; 2]);
        let index = self.current_frame.stack_base() + usize::from(slot);
        let first = StringId::from_index(u16::from_le_bytes([lo1, hi1]));
        let Some(receiver) = self.instance_field(&self.stack[index], first) else {
            // Leave both reads for normal dispatch, including a possible unbound local.
            self.current_frame.ip -= 6;
            return self.load_local(u16::from(slot));
        };

        let second = StringId::from_index(u16::from_le_bytes([lo2, hi2]));
        if let Some(value) = self.instance_field(receiver, second) {
            self.push(value.clone_with_heap(self.heap));
        } else {
            // Only the second read needs normal dispatch. Keep its receiver alive.
            let receiver = receiver.clone_with_heap(self.heap);
            self.current_frame.ip -= 3;
            self.push(receiver);
        }
        Ok(())
    }

    /// Replace the receiver in place on a direct field read, leaving it untouched on a miss.
    #[inline]
    pub(super) fn try_load_instance_attr(&mut self, name: StringId) -> bool {
        let Some(value) = self.instance_field(self.peek(), name) else {
            return false;
        };
        let value = value.clone_with_heap(self.heap);
        let obj = self.stack.last_mut().expect("stack underflow");
        mem::replace(obj, value).drop_with(self.heap);
        true
    }

    /// Loads an attribute from an object and pushes it onto the stack.
    ///
    /// Returns an AttributeError if the attribute doesn't exist.
    pub(super) fn load_attr(&mut self, name_id: StringId) -> Result<CallResult, RunError> {
        let this = self;

        let obj = this.pop();
        defer_drop!(obj, this);

        let attr = PyStr::Interned(name_id);
        obj.py_getattr(&attr, this)
    }

    /// Loads a `from ... import` attribute, raising `ImportError` if missing.
    /// A file package's missing attribute may be a submodule, imported here.
    /// `module_id` supplies the error's module name because host values need not be `Module`s.
    pub(super) fn load_attr_import(&mut self, name_id: StringId, module_id: StringId) -> Result<CallResult, RunError> {
        let this = self;

        let obj = this.pop();
        defer_drop!(obj, this);

        let attr = PyStr::Interned(name_id);
        match obj.py_getattr(&attr, this) {
            Ok(result) => Ok(result),
            Err(RunError::Exc(exc)) if exc.exc.exc_type() == ExcType::AttributeError => {
                exc.drop_with(this);
                this.import_file_attr(obj, name_id).unwrap_or_else(|| {
                    let module = this.import_target_name(module_id, obj, None);
                    Err(ExcType::cannot_import_name(
                        this.interns.get_str(name_id),
                        &module,
                        None,
                    ))
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Replaces the stack top with the next submodule of a dotted import.
    /// Missing attributes raise `ModuleNotFoundError` naming `path_id`. Modules also
    /// reject non-module attributes (`math.pi`, the host-served `os.environ`); bundled
    /// ones add "is not a package" to errors, host modules being packages. A file
    /// package imports the submodule's own file, whatever attribute it has.
    pub(super) fn load_submodule(&mut self, name_id: StringId, path_id: StringId) -> Result<CallResult, RunError> {
        let this = self;

        let obj = this.pop();
        defer_drop!(obj, this);

        let name = this.import_target_name(path_id, obj, Some(name_id));
        if let Some(id) = obj.ref_id()
            && let Some(result) = this.import_file_submodule(id, &name)
        {
            return result;
        }
        let package = module_package(obj, this.heap);
        let is_builtin = package == Some(false);
        let attr = PyStr::Interned(name_id);
        match obj.py_getattr(&attr, this) {
            Ok(CallResult::Value(value)) if package.is_some() && module_package(&value, this.heap).is_some() => {
                Ok(CallResult::Value(value))
            }
            // a property's OS call (`os.environ`) is no more a submodule than a value
            Ok(result) if package.is_some() => {
                result.drop_with(this);
                Err(not_a_submodule(&name, is_builtin))
            }
            Ok(result) => Ok(result),
            Err(RunError::Exc(exc)) if exc.exc.exc_type() == ExcType::AttributeError => {
                exc.drop_with(this);
                Err(not_a_submodule(&name, is_builtin))
            }
            Err(e) => Err(e),
        }
    }

    /// The name an import error gives for `path_id`, which is a relative import's dotted
    /// path (`..pkg`) when it starts with a dot: then `module` names it, plus `leaf` if given.
    fn import_target_name(&self, path_id: StringId, module: &Value, leaf: Option<StringId>) -> String {
        let path = self.interns.get_str(path_id);
        match module.ref_id().map(|id| self.heap.get(id)) {
            Some(HeapData::Module(module)) if path.starts_with('.') => {
                let name = module.name_str(self.interns);
                match leaf {
                    Some(leaf) => format!("{name}.{}", self.interns.get_str(leaf)),
                    None => name.to_owned(),
                }
            }
            _ => path.to_owned(),
        }
    }

    /// Returns the suspended `LoadSubmodule` path for errors from lazy attribute lookups.
    pub(crate) fn suspended_submodule(&self) -> Option<StringId> {
        let ip = self.instruction_ip;
        let bytecode = self.current_frame.bytecode;
        (bytecode.get(ip) == Some(&(Opcode::LoadSubmodule as u8))).then(|| {
            // operands: u16 attribute name_id, then u16 path name_id, little-endian
            StringId::from_index(u16::from_le_bytes([bytecode[ip + 3], bytecode[ip + 4]]))
        })
    }

    /// Returns the suspended `LoadAttrImport` module for errors from lazy attribute lookups.
    pub(crate) fn suspended_import_from(&self) -> Option<StringId> {
        let frame = &self.current_frame;
        (frame.bytecode.get(self.instruction_ip) == Some(&(Opcode::LoadAttrImport as u8)))
            .then_some(frame.import_from_module)
            .flatten()
    }

    /// Returns the suspended `LoadModule` name, distinguishing imports from calls to `__import__`.
    pub(crate) fn suspended_import(&self) -> Option<StringId> {
        let ip = self.instruction_ip;
        let bytecode = self.current_frame.bytecode;
        (bytecode.get(ip) == Some(&(Opcode::LoadModule as u8))).then(|| {
            // operand: u16 module name_id, little-endian
            StringId::from_index(u16::from_le_bytes([bytecode[ip + 1], bytecode[ip + 2]]))
        })
    }

    /// Stores a value as an attribute on an object.
    ///
    /// Returns an AttributeError if the attribute cannot be set.
    pub(super) fn store_attr(&mut self, name_id: StringId) -> Result<CallResult, RunError> {
        let this = self;

        let obj = this.pop();
        defer_drop!(obj, this);

        let value = this.pop();
        if let Value::Ref(id) = obj
            && let HeapReadOutput::Instance(instance) = this.heap.read(*id)
            && descriptor::class_descriptor_free(instance.get(this.heap).class(), this)
        {
            let replaced = instance.set_attr(Value::InternString(name_id), value, this)?;
            replaced.drop_with(this);
            return Ok(CallResult::Value(Value::None));
        }
        // py_set_attr takes ownership of value and drops it on error
        descriptor::set_attr(obj, &PyStr::Interned(name_id), value, true, this)
    }
}

/// `Some(is_package)` when `value` is a module: a host module is a package
/// (its submodules are module attributes), a bundled one is not.
fn module_package(value: &Value, heap: &Heap) -> Option<bool> {
    value.get_as::<Module>(heap).map(|module| module.id().is_some())
}

/// Builds a missing-submodule error using the import's spelling of a built-in parent (`os.path`).
fn not_a_submodule(path: &str, is_builtin: bool) -> RunError {
    let parent = is_builtin.then(|| path.rsplit_once('.').map_or(path, |(parent, _)| parent));
    ExcType::module_not_found_error(path, parent)
}
