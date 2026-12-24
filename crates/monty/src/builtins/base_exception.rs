//! Native exception constructors and their inherited descriptors.

use std::mem;

use monty_macros::pyattrs;

use crate::{
    args::{ArgPosIter, ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, ExceptionArgs, PyException, RunResult},
    heap::{DropGuard, DropWithContext, HeapObjectRead},
    intern::StaticStrings,
    py_attrs::{self, PyAttrs},
    types::{Type, TypeRef, str::PyStr},
    value::Value,
};

pub(crate) struct BaseException;

#[pyattrs]
impl<'h> PyAttrs<'h> for BaseException {
    type Receiver = HeapObjectRead<'h, PyException>;

    #[pystaticmethod(DunderNew)]
    fn __new__(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
        exception_new(Type::BaseException, args, vm)
    }

    #[pymethod(DunderInit)]
    fn __init__<'a>(exc: &mut HeapObjectRead<'a, PyException>, args: ArgValues, vm: &mut VM<'a>) -> RunResult<Value> {
        let args = positional(exc, args, vm)?;
        exc.replace_args(args, vm);
        Ok(Value::None)
    }
}

// CPython gives these types their own __new__. For example KeyError inherits
// LookupError.__new__, so its first argument must derive from LookupError.
macro_rules! exception_allocators {
    ($($owner:ident),* $(,)?) => {$(
        pub(crate) struct $owner;

        // drop-lint: ignore 18 call ArgValues -- Each generated static method forwards args to exception_new via __new__.
        #[pyattrs]
        impl<'h> PyAttrs<'h> for $owner {
            type Receiver = HeapObjectRead<'h, PyException>;

            #[pystaticmethod(DunderNew)]
            fn __new__(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
                exception_new(Type::$owner, args, vm)
            }
        }
    )*};
}

exception_allocators!(
    Exception,
    KeyboardInterrupt,
    ArithmeticError,
    AssertionError,
    BufferError,
    LookupError,
    MemoryError,
    OSError,
    RuntimeError,
    TypeError,
    ValueError,
    OverflowError,
    ZeroDivisionError,
    IndexError,
    NotImplementedError,
    RecursionError,
    UnicodeDecodeError,
    UnicodeEncodeError,
);

/// Implements `owner.__new__(cls, /, *args, **kwargs)` for built-in exceptions.
///
/// `owner` defines the allocator and restricts which classes it accepts.
/// For example, `LookupError.__new__(KeyError, key)` allocates a `KeyError`
/// with `args == (key,)` without running `__init__`.
fn exception_new(owner: Type, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let name = owner.name();
    // Static methods receive the explicit class as the first positional argument.
    let (cls, args) = py_attrs::take_receiver(args).map_err(|args| {
        args.drop_with(vm);
        ExcType::type_error(format!("{name}.__new__(): not enough arguments"))
    })?;
    defer_drop!(cls, vm);
    let Some(class) = TypeRef::from_value(cls, vm.heap) else {
        args.drop_with(vm);
        return Err(ExcType::type_error(format!(
            "{name}.__new__(X): X is not a type object ({})",
            cls.py_type_name(vm)
        )));
    };
    if !class.is_subclass_of(owner.into(), vm.heap) {
        args.drop_with(vm);
        let actual = class.name(vm.heap, vm.interns);
        return Err(ExcType::type_error(format!(
            "{name}.__new__({actual}): {actual} is not a subtype of {name}"
        )));
    }
    // Exception matching uses the nearest built-in exception type in cls's MRO.
    let ty = class
        .mro(vm.heap)
        .find_map(|base| base.native()?.exc_type())
        .expect("validated exception class");
    // CPython checks the underlying tp_new slot as well as the subtype.
    // Most exception descriptors share BaseException's allocator. OSError
    // subclasses, including io.UnsupportedOperation, use OSError's instead.
    let unsafe_target = match Type::from(ty) {
        // Pydantic's native types have their own allocators and qualified tp_name.
        target @ (Type::ValidationError | Type::PydanticSerializationError) => Some(target.name()),
        Type::MemoryError if owner != Type::MemoryError => Some(Type::MemoryError.name()),
        target if owner != Type::OSError && target.is_subclass_of(Type::OSError) => Some(target.dunder_name()),
        _ => None,
    };
    if let Some(target) = unsafe_target {
        args.drop_with(vm);
        return Err(ExcType::type_error_unsafe_new(name, target, target));
    }
    // MemoryError leaves argument storage to __init__. Other allocators
    // populate .args from positional arguments alone.
    let args = if owner == Type::MemoryError {
        args.drop_with(vm);
        ExceptionArgs::Empty
    } else {
        let (pos, kwargs) = args.into_parts();
        kwargs.drop_with(vm);
        ExceptionArgs::from_values(pos, vm)
    };
    Ok(Value::allocate(
        PyException::from_parts(class.to_owned_ref(vm.heap), ty, args),
        vm.heap,
    ))
}

fn positional<'a>(exc: &HeapObjectRead<'a, PyException>, args: ArgValues, vm: &mut VM<'a>) -> RunResult<ArgPosIter> {
    let name = Type::from(exc.get(vm.heap).exc_type()).name();
    args.into_pos_only(name, vm.heap)
}

impl<'h> HeapObjectRead<'h, PyException> {
    fn set_field(&self, field: StaticStrings, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        self.set_attr_inner(&PyStr::Interned(vm.interns.intern_static(field)), value, vm)
    }

    fn replace_args(&self, args: ArgPosIter, vm: &mut VM<'h>) {
        let args = ExceptionArgs::from_values(args, vm);
        mem::replace(&mut self.get_mut(vm.heap).args, args).drop_with(vm);
    }
}

pub(crate) struct StopIteration;

#[pyattrs]
impl<'h> PyAttrs<'h> for StopIteration {
    type Receiver = HeapObjectRead<'h, PyException>;

    #[pymethod(DunderInit)]
    fn __init__<'a>(exc: &mut HeapObjectRead<'a, PyException>, args: ArgValues, vm: &mut VM<'a>) -> RunResult<Value> {
        let args = positional(exc, args, vm)?;
        let value = args
            .as_slice()
            .first()
            .map_or(Value::None, |v| v.clone_with_heap(vm.heap));
        exc.replace_args(args, vm);
        exc.set_field(StaticStrings::Value, value, vm)?;
        Ok(Value::None)
    }
}

pub(crate) struct SystemExit;

#[pyattrs]
impl<'h> PyAttrs<'h> for SystemExit {
    type Receiver = HeapObjectRead<'h, PyException>;

    #[pymethod(DunderInit)]
    fn __init__<'a>(exc: &mut HeapObjectRead<'a, PyException>, args: ArgValues, vm: &mut VM<'a>) -> RunResult<Value> {
        let args = positional(exc, args, vm)?;
        exc.replace_args(args, vm);
        let code = match &exc.get(vm.heap).args {
            ExceptionArgs::Empty => return Ok(Value::None),
            ExceptionArgs::OneValue(v) => v.clone_with_heap(vm.heap),
            ExceptionArgs::Tuple(id) => {
                vm.heap.inc_ref(*id);
                Value::Ref(*id)
            }
            ExceptionArgs::OneStr(_) => unreachable!("only Rust errors use inline strings"),
        };
        exc.set_field(StaticStrings::Code, code, vm)?;
        Ok(Value::None)
    }
}

pub(crate) struct AttributeError;

#[derive(FromArgs)]
#[from_args(name = "AttributeError")]
struct AttributeErrorArgs {
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(default = Value::None)]
    name: Value,
    #[from_args(default = Value::None)]
    obj: Value,
}

#[pyattrs]
impl<'h> PyAttrs<'h> for AttributeError {
    type Receiver = HeapObjectRead<'h, PyException>;

    #[pymethod(DunderInit)]
    fn __init__<'a>(exc: &mut HeapObjectRead<'a, PyException>, args: ArgValues, vm: &mut VM<'a>) -> RunResult<Value> {
        let AttributeErrorArgs { args, name, obj } = AttributeErrorArgs::from_args(args, vm)?;
        exc.replace_args(ArgPosIter::Vec(args.into_iter()), vm);
        let mut obj = DropGuard::new(obj, vm);
        exc.set_field(StaticStrings::Name, name, obj.ctx())?;
        let (obj, vm) = obj.into_parts();
        exc.set_field(StaticStrings::Obj, obj, vm)?;
        Ok(Value::None)
    }
}

pub(crate) struct NameError;

#[derive(FromArgs)]
#[from_args(name = "NameError")]
struct NameErrorArgs {
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(default = Value::None)]
    name: Value,
}

#[pyattrs]
impl<'h> PyAttrs<'h> for NameError {
    type Receiver = HeapObjectRead<'h, PyException>;

    #[pymethod(DunderInit)]
    fn __init__<'a>(exc: &mut HeapObjectRead<'a, PyException>, args: ArgValues, vm: &mut VM<'a>) -> RunResult<Value> {
        let NameErrorArgs { args, name } = NameErrorArgs::from_args(args, vm)?;
        exc.replace_args(ArgPosIter::Vec(args.into_iter()), vm);
        exc.set_field(StaticStrings::Name, name, vm)?;
        Ok(Value::None)
    }
}

pub(crate) struct ImportError;

#[derive(FromArgs)]
#[from_args(name = "ImportError")]
struct ImportErrorArgs {
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(default = Value::None)]
    name: Value,
    #[from_args(default = Value::None)]
    path: Value,
}

#[pyattrs]
impl<'h> PyAttrs<'h> for ImportError {
    type Receiver = HeapObjectRead<'h, PyException>;

    #[pymethod(DunderInit)]
    fn __init__<'a>(exc: &mut HeapObjectRead<'a, PyException>, args: ArgValues, vm: &mut VM<'a>) -> RunResult<Value> {
        let ImportErrorArgs { args, name, path } = ImportErrorArgs::from_args(args, vm)?;
        exc.replace_args(ArgPosIter::Vec(args.into_iter()), vm);
        let mut path = DropGuard::new(path, vm);
        exc.set_field(StaticStrings::Name, name, path.ctx())?;
        let (path, vm) = path.into_parts();
        exc.set_field(StaticStrings::Path, path, vm)?;
        Ok(Value::None)
    }
}
