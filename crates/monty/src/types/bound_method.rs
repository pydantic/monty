//! Methods bound to a receiver.

use std::fmt::Write;

use super::{LazyHeapSet, PyTrait, Type, TypeRef, str::PyStr};
use crate::{
    args::ArgValues,
    bytecode::{CallResult, RunReentryGuard, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    hash::{HashValue, hash_one, identity_hash},
    heap::{DropGuard, DropWithContext, Heap, HeapId, HeapItem, HeapObjectRead, HeapRead},
    identity::Identity,
    modules::copy::{Memo, PyDeepCopy, deep_copy},
    py_attrs::AttrDef,
    value::Value,
};

/// A Python or native method bound to a receiver.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct BoundMethod {
    /// The receiver exposed as `__self__`.
    pub instance: Value,
    /// The underlying Python callable or native method descriptor.
    pub func: Value,
}

impl BoundMethod {
    /// The Python type reported by `type(obj.method)`.
    /// Native methods such as `[].append` report `builtin_function_or_method`.
    /// Monty currently reports Python-defined bound methods as `function`.
    pub(crate) fn kind(&self) -> Type {
        if matches!(self.func, Value::NativeMethod(_)) {
            Type::BuiltinFunction
        } else {
            Type::Function
        }
    }

    /// Allocates `func` bound to `instance`, taking both references.
    pub(crate) fn allocate(instance: Value, func: Value, heap: &Heap) -> Value {
        Value::allocate(Self { instance, func }, heap)
    }
}

impl<'h> HeapRead<'h, BoundMethod> {
    /// Allocates a method binding this one's function to `instance`, whose
    /// reference it takes ownership of.
    ///
    /// How `copy` rebuilds a method: a fresh binding over the same `__func__`,
    /// never a copy of the function, which is shared as all functions are.
    pub(crate) fn allocate_like(&self, instance: Value, vm: &mut VM<'h>) -> Value {
        let func = self.get(vm.heap).func.clone_with_heap(vm.heap);
        BoundMethod::allocate(instance, func, vm.heap)
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, BoundMethod> {
    /// Re-dispatches to the underlying function with the captured receiver
    /// pushed in front of the call's own arguments.
    fn py_call(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        // Nested classmethod bindings forward without pushing a Python frame.
        if let Err(error) = vm.enter_run_reentry() {
            args.drop_with(vm);
            return Err(error.into());
        }
        let mut guard = RunReentryGuard::new(vm);
        let vm = &mut *guard;

        let bound = self.get(vm.heap);
        if let Value::NativeMethod(method) = bound.func
            && let Some(class) = TypeRef::from_value(&bound.instance, vm.heap)
        {
            match method.owner.lookup_attr(&PyStr::Interned(method.name), vm) {
                Some((_, AttrDef::ClassMethod(call))) => return call(class, args, vm),
                // Older dumps stored str.maketrans and bytes.maketrans bound to their class.
                Some((_, AttrDef::StaticMethod(call))) if !method.is_static => return call(args, vm),
                _ => {}
            }
        }
        let instance = bound.instance.clone_with_heap(vm);
        let func = bound.func.clone_with_heap(vm);
        defer_drop!(func, vm);
        vm.call_function(func, args.prepend(instance))
    }

    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).kind().into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let bound = self.get(vm.heap);
        if let Value::NativeMethod(method) = bound.func
            && let Some(other) = other.get_as::<BoundMethod>(vm.heap)
        {
            return Ok(Some(
                matches!(other.func, Value::NativeMethod(m) if m == method)
                    && Identity::new(&bound.instance) == Identity::new(&other.instance),
            ));
        }
        Ok(None)
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let bound = self.get(vm.heap);
        Ok(Some(if let Value::NativeMethod(method) = bound.func {
            hash_one((
                method.owner.legacy_index(),
                method.name.raw(),
                Identity::new(&bound.instance).encoded(),
            ))
        } else {
            identity_hash(self.id())
        }))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let bound = self.get(vm.heap);
        if let Value::NativeMethod(method) = bound.func {
            write!(
                f,
                "<built-in method {} of {} object at 0x{:x}>",
                vm.interns.get_str(method.name),
                bound.instance.py_type_name(vm),
                Identity::new(&bound.instance).encoded()
            )?;
        } else {
            f.write_str("<bound method>")?;
        }
        Ok(())
    }

    /// Bound receivers and functions are inspectable; function metadata forwards to `__func__`.
    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let bound = self.get(vm.heap);
        let name = attr.as_str(vm);
        if name == "__self__" {
            return Ok(Some(CallResult::Value(bound.instance.clone_with_heap(vm.heap))));
        }
        if let Value::NativeMethod(method) = bound.func {
            return Ok(method.bound_attr(&bound.instance, name, vm).map(CallResult::Value));
        }
        match name {
            "__func__" => return Ok(Some(CallResult::Value(bound.func.clone_with_heap(vm.heap)))),
            name if is_function_attr(name) => {}
            _ => return Ok(None),
        }
        let func = bound.func.clone_with_heap(vm.heap);
        defer_drop!(func, vm);
        func.py_getattr(attr, vm).map(Some)
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        let name = attr.as_str(vm);
        // Forward direct metadata calls to the underlying Python function.
        if is_function_attr(name) {
            let bound = self.get(vm.heap);
            if !matches!(bound.func, Value::NativeMethod(_)) {
                let function = bound.func.clone_with_heap(vm.heap);
                defer_drop!(function, vm);
                return function.py_value(vm).py_call_attr(vm, attr, args);
            }
        }
        let mut pending = DropGuard::new(args, vm);
        let (_, vm) = pending.as_parts_mut();
        let callable = self
            .py_getattr(attr, vm)?
            .ok_or_else(|| ExcType::attribute_error(self.py_type_name(vm), attr.as_str(vm)))?
            .require_synchronous(vm)?;
        let (args, vm) = pending.into_parts();
        defer_drop!(callable, vm);
        vm.call_function(callable, args)
    }
}

impl HeapItem for BoundMethod {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.instance.py_dec_ref_ids(stack);
        self.func.py_dec_ref_ids(stack);
    }
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, BoundMethod> {
    /// Copies a bound method by rebinding its function to a deep copy of its
    /// receiver — CPython's `_deepcopy_method`.
    ///
    /// The receiver goes through the memo, so copying an object and one of its
    /// methods together binds the copy to the copied object, and an instance
    /// holding its own method terminates on the shell.
    #[inline(never)]
    fn py_deep_copy(&self, _source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let instance = self.get(vm.heap).instance.clone_with_heap(vm.heap);
        let copied = deep_copy(&instance, memo, vm);
        instance.drop_with(vm);
        Ok(self.allocate_like(copied?, vm))
    }
}

/// Binds a callable to an owned reference to its receiver.
pub(crate) fn bind_method(func: &Value, receiver: HeapId, vm: &VM<'_>) -> Value {
    vm.heap.inc_ref(receiver);
    BoundMethod::allocate(Value::Ref(receiver), func.clone_with_heap(vm.heap), vm.heap)
}

/// Attributes of a Python function that a bound method reads from its `__func__`.
fn is_function_attr(name: &str) -> bool {
    matches!(
        name,
        "__annotations__"
            | "__annotate__"
            | "__defaults__"
            | "__kwdefaults__"
            | "__name__"
            | "__qualname__"
            | "__doc__"
            | "__module__"
    )
}
