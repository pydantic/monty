//! Construction and argument formatting for Python subclasses of BaseException.

use std::{fmt::Write, mem};

use monty_macros::pyattrs;

use super::{ExcType, ExcTypeExt, ExceptionChain, ExceptionValue, SimpleException, chained_value};
use crate::{
    args::{ArgPosIter, ArgValues},
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::VM,
    defer_drop,
    exception_private::RunResult,
    heap::{DropWithContext, Heap, HeapData, HeapId, HeapRead, HeapReadOutput, HeapReader},
    py_attrs::{PyAttrs, take_receiver},
    types::{Instance, LazyHeapSet, PyTrait, Tuple, Type, TypeRef, allocate_tuple, list::repr_sequence_fmt},
    value::{VALUE_SIZE, Value},
};

#[pyattrs]
impl<'h> PyAttrs<'h> for ExceptionValue {
    type Receiver = HeapRead<'h, ExceptionValue>;

    #[pyvalue(DunderNew)]
    fn __new__(_vm: &mut VM<'_>) -> Value {
        Type::BaseException.subclass_new_value()
    }

    #[pyvalue(DunderInit)]
    fn __init__(_vm: &mut VM<'_>) -> Value {
        Value::Builtin(Builtins::Function(BuiltinsFunctions::ExceptionInit))
    }
}

impl ExceptionValue {
    fn for_subclass(base: ExcType, args: Value, stop_value: Option<Value>) -> Self {
        let mut exception = SimpleException::new_none(base);
        exception.chain = Some(Box::new(ExceptionChain {
            args: Some(args.into_ref_id().expect("subclass arguments are a tuple")),
            ..ExceptionChain::default()
        }));
        Self {
            exception,
            value: stop_value.map(Box::new),
        }
    }

    pub(crate) fn subclass_args_id(&self) -> Option<HeapId> {
        self.chain.as_ref()?.args
    }

    pub(crate) fn subclass_args(&self, heap: &Heap) -> Value {
        let id = self.subclass_args_id().expect("subclass arguments are a tuple");
        heap.inc_ref(id);
        Value::Ref(id)
    }

    pub(crate) fn replace_subclass_args(&mut self, args: Value) -> Value {
        let id = args.into_ref_id().expect("subclass arguments are a tuple");
        let state = self.chain.as_mut().expect("subclass exception state");
        Value::Ref(state.args.replace(id).expect("subclass arguments are a tuple"))
    }

    pub(crate) fn copy_args(&self, heap: &HeapReader<'_>) -> Self {
        Self::for_subclass(
            self.exc_type(),
            self.subclass_args(heap),
            self.value.as_deref().map(|value| value.clone_with_heap(heap)),
        )
    }

    pub(crate) fn has_subclass_attr(&self, name: &str) -> bool {
        matches!(name, "args" | "__cause__" | "__context__" | "__suppress_context__")
            || (name == "value" && self.value.is_some())
    }

    pub(crate) fn subclass_attr(&self, name: &str, vm: &VM<'_>) -> Option<Value> {
        Some(match name {
            "args" => self.subclass_args(vm.heap),
            "__cause__" => chained_value(self.cause(), vm),
            "__context__" => chained_value(self.context(), vm),
            "__suppress_context__" => Value::Bool(self.suppress_context()),
            "value" => self.value.as_deref()?.clone_with_heap(vm.heap),
            _ => return None,
        })
    }
}

fn positional_tuple(positional: ArgPosIter, vm: &mut VM<'_>) -> RunResult<Value> {
    if positional.len() > 2
        && let Err(error) = vm
            .heap
            .tracker()
            .check_allocation(positional.len().saturating_mul(VALUE_SIZE))
    {
        positional.drop_with(vm);
        return Err(error.into());
    }
    Ok(allocate_tuple(positional.collect(), vm.heap))
}

fn new_instance(class: HeapId, base: Type, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (positional, keywords) = args.into_parts();
    keywords.drop_with(vm);
    let args = positional_tuple(positional, vm)?;
    let stop_value = (base == Type::StopIteration).then(|| {
        args.get_as::<Tuple>(vm.heap)
            .expect("allocated tuple")
            .as_slice()
            .first()
            .map_or(Value::None, |v| v.clone_with_heap(vm.heap))
    });
    let backing = Value::allocate(
        ExceptionValue::for_subclass(base.exc_type().expect("exception base"), args, stop_value),
        vm.heap,
    );
    let instance = Instance::with_native_value(class, backing);
    vm.heap.inc_ref(class);
    Ok(Value::allocate(instance, vm.heap))
}

pub(crate) fn exception_new(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (cls, args) = take_receiver(args).map_err(|args| {
        args.drop_with(vm);
        ExcType::type_error("BaseException.__new__ requires an exception class")
    })?;
    defer_drop!(cls, vm);
    if let Some(ty) = TypeRef::from_value(cls, vm.heap)
        && let Some(base) = ty.exception_base(vm.heap)
    {
        match ty {
            TypeRef::Class(id) => new_instance(id, base, args, vm),
            TypeRef::Native(native) => super::exc_new(native, vm, args),
        }
    } else {
        args.drop_with(vm);
        Err(ExcType::type_error("BaseException.__new__ requires an exception class"))
    }
}

pub(crate) fn exception_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (receiver, args) = take_receiver(args).map_err(|args| {
        args.drop_with(vm);
        ExcType::type_error("BaseException.__init__ requires an exception instance")
    })?;
    defer_drop!(receiver, vm);
    let name = receiver.py_type_name(vm);
    let args = args.reject_kwargs(&name, vm.heap)?;
    if let Some(instance) = receiver.read_as::<Instance>(vm.heap)
        && let Some(exception) = instance.read_exception(vm.heap)
    {
        let (positional, kwargs) = args.into_parts();
        kwargs.drop_with(vm);
        let tuple = positional_tuple(positional, vm)?;
        exception.get_mut(vm.heap).replace_subclass_args(tuple).drop_with(vm);
        return Ok(Value::None);
    }
    if let Some(id) = receiver.ref_id()
        && let HeapReadOutput::Exception(exception) = vm.heap.read(id)
    {
        let ty = exception.get(vm.heap).exc_type();
        let replacement = ty.call(vm, args)?;
        defer_drop!(replacement, vm);
        let replacement = replacement
            .get_as::<ExceptionValue>(vm.heap)
            .expect("native exception constructor");
        let new_arg = replacement.arg.clone();
        let value = replacement.value.as_ref().map(|v| Box::new(v.clone_with_heap(vm.heap)));
        let old = exception.get_mut(vm.heap);
        old.arg = new_arg;
        mem::replace(&mut old.value, value).map(|v| *v).drop_with(vm);
        return Ok(Value::None);
    }
    args.drop_with(vm);
    Err(ExcType::type_error(
        "BaseException.__init__ requires an exception instance",
    ))
}

fn args(id: HeapId, vm: &VM<'_>) -> Value {
    let HeapData::Instance(instance) = vm.heap.get(id) else {
        unreachable!()
    };
    instance
        .exception(vm.heap)
        .expect("custom exception backing")
        .subclass_args(vm.heap)
}

pub(crate) fn str_value(id: HeapId, base: Type, vm: &mut VM<'_>) -> RunResult<Value> {
    let mut guard = vm.recursion_guard()?;
    let vm = &mut *guard;
    let args = args(id, vm);
    defer_drop!(args, vm);
    match args
        .get_as::<Tuple>(vm.heap)
        .expect("exception args are a tuple")
        .as_slice()
    {
        [] => Ok(Value::from_str("", vm.heap)),
        [item] => {
            let item = item.clone_with_heap(vm.heap);
            defer_drop!(item, vm);
            if base == Type::KeyError {
                item.py_repr(vm)
            } else {
                item.py_str(vm)
            }
        }
        _ => args.py_repr(vm),
    }
}

pub(crate) fn repr_fmt(id: HeapId, f: &mut impl Write, vm: &mut VM<'_>, seen: &mut LazyHeapSet) -> RunResult<()> {
    let class = vm.heap.get(id).py_type();
    f.write_str(&class.name(vm.heap, vm.interns))?;
    let args = args(id, vm);
    defer_drop!(args, vm);
    repr_sequence_fmt(
        '(',
        ')',
        |heap, i| {
            args.get_as::<Tuple>(heap)
                .expect("exception args are a tuple")
                .as_slice()
                .get(i)
                .map(|item| item.clone_with_heap(heap))
        },
        f,
        vm,
        seen,
    )
}

pub(crate) fn class_member(name: &str) -> Option<&'static Value> {
    static NEW: Value = Value::Builtin(Builtins::Function(BuiltinsFunctions::ExceptionNew));
    static INIT: Value = Value::Builtin(Builtins::Function(BuiltinsFunctions::ExceptionInit));
    match name {
        "__new__" => Some(&NEW),
        "__init__" => Some(&INIT),
        _ => None,
    }
}
