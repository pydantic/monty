//! The members `object` provides to every class: `__new__`, `__init__`,
//! `__init_subclass__` and `__setattr__`.
//!
//! They are reached as `object.__init__`, through a class that defines no
//! override (`Foo.__init__`).

use monty_macros::pyattrs;

use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    builtins::object_setattr,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    hash::{HashValue, identity_hash},
    heap::{DropWithContext, HeapObjectRead},
    intern::StaticStrings,
    py_attrs::{self, PyAttrs},
    py_value::PyValue,
    types::{PyClassId, PyTrait, Type, TypeRef, str::PyStr},
    value::Value,
};

/// An `object()` instance stores only its heap identity.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Object;

#[pyattrs]
impl<'h> PyAttrs<'h> for Object {
    // Every Python value inherits these methods, regardless of its storage.
    type Receiver = PyValue<'h>;

    #[pymethod(DunderSetattr)]
    fn __setattr__<'h>(obj: &PyValue<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        object_setattr::setattr(obj, args, vm)
    }

    #[pystaticmethod(DunderNew)]
    fn __new__(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
        builtin_object_new(vm, args)
    }

    /// `object.__init__(self, /, *args, **kwargs)` leaves the instance unchanged and returns `None`.
    ///
    /// Python passes the same constructor arguments to `__new__` and `__init__`. If the receiver's
    /// type overrides `__new__` but inherits `object.__init__` (as `int` does), `__new__` handles
    /// those arguments and `object.__init__` ignores them.
    ///
    /// Otherwise, extra positional or keyword arguments raise `TypeError`. If the type overrides
    /// `__init__`, even a call through `super()` must pass no extra arguments, and CPython names
    /// `object.__init__` in the error. If it inherits both methods from `object`, the error names
    /// the receiver's type instead.
    #[pymethod(DunderInit)]
    fn __init__<'h>(instance: &PyValue<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let excess = args.count() != 0 || args.has_kwargs();
        args.drop_with(vm);
        if !excess {
            return Ok(Value::None);
        }
        let ty = instance.py_type(vm);
        if let Some(class) = ty.as_py_class(vm.heap) {
            // Check __init__ first. Even if the class also overrides __new__, its
            // initializer must consume the arguments before calling super().__init__().
            if class.defines("__init__", vm) {
                return Err(init_takes_one_argument("object"));
            }
            if class.defines("__new__", vm) {
                // During construction, this inherited initializer sees the same arguments
                // that Python already passed to the custom __new__.
                return Ok(Value::None);
            }
            // With neither override, CPython reports C.__init__ for an instance
            // of C, even when the caller wrote object.__init__(instance, extra).
            return Err(init_takes_one_argument(class.name(vm)));
        }
        // Only native types that handle arguments in `__new__` and inherit
        // `object.__init__` may accept extra arguments here.
        if ty
            .native()
            .is_none_or(|ty| ty == Type::Object || native_overrides_init(ty))
        {
            return Err(init_takes_one_argument("object"));
        }
        Ok(Value::None)
    }

    #[pyclassmethod(DunderInitSubclass)]
    fn __init_subclass__(_: StaticStrings, cls: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        init_subclass(cls, args, vm).map(|()| CallResult::Value(Value::None))
    }
}

/// Saved builtin descriptors (including those in older dumps) use the same
/// receiver checks and handlers as a direct call through the class.
pub(super) fn call_unbound(key: StaticStrings, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    Type::Object.call_on_class(&PyStr::Interned(vm.interns.intern_static(key)), args, vm)
}

/// A saved class method carries its accessing class in the bound method.
pub(super) fn builtin_object_init_subclass(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (cls, args) = match py_attrs::take_receiver(args) {
        Ok(parts) => parts,
        Err(args) => (Value::from(Type::Object), args),
    };
    defer_drop!(cls, vm);
    let class = TypeRef::from_value(cls, vm.heap).unwrap_or(TypeRef::Native(Type::Object));
    init_subclass(class, args, vm)?;
    Ok(Value::None)
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Object> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Object.into()
    }

    /// Uses the persisted heap ID so dict and set keys keep their hash after restore.
    fn py_hash(&self, _vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(identity_hash(self.id())))
    }

    /// Returns `NotImplemented` for a different object so its `__eq__` can run.
    fn py_eq_impl(&self, other: &Value, _vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(matches!(other, Value::Ref(id) if *id == self.id()).then_some(true))
    }

    /// Only exact `object()` instances reach this hook. They have no instance dictionary,
    /// so `__class__` is the only attribute we need to supply here.
    ///
    /// `Ok(None)` lets `Value::py_getattr` continue with `py_attrs::read_instance_member`,
    /// which binds registered methods according to their kind. If that lookup also misses,
    /// `Value::py_getattr` raises `AttributeError`.
    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        Ok((attr.as_str(vm) == "__class__").then(|| CallResult::Value(Value::from(Type::Object))))
    }
}

/// `object()` uses the same allocator as `object.__new__(object)`.
pub(crate) fn builtin_object(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let excess = args.count() != 0 || args.has_kwargs();
    args.drop_with(vm);
    new_object(excess, vm)
}

fn new_object(excess: bool, vm: &mut VM<'_>) -> RunResult<Value> {
    if excess {
        Err(ExcType::type_error_takes_no_arguments("object"))
    } else {
        Ok(Value::allocate(Object, vm.heap))
    }
}

/// Arguments of `object.__new__(cls, /, *args, **kwargs)`.
#[derive(FromArgs)]
#[from_args(name = "object.__new__")]
struct ObjectNewArgs {
    // Parse required `cls` as optional so we can raise CPython’s “not enough arguments” error.
    #[from_args(pos_only, default)]
    cls: Option<Value>,
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(varkwargs)]
    kwargs: KwargsValues,
}

/// `object.__new__(cls, *args, **kwargs)`: a new, empty instance of the class `cls`.
///
/// Python passes the same constructor arguments to `__new__` and `__init__`.
/// If a class overrides only `__init__`, `object.__new__` ignores the extra
/// arguments so the initializer can handle them. Otherwise, every class
/// whose `__init__` accepts arguments would also need to define `__new__`.
///
/// If neither method is overridden, no one consumes the arguments, so CPython
/// rejects them. A custom `__new__` must handle them itself and pass only
/// `cls` to `object.__new__`.
///
/// A native type with its own layout requires its own allocator.
pub(crate) fn builtin_object_new(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ObjectNewArgs { cls, args, kwargs } = ObjectNewArgs::from_args(args, vm)?;
    let excess = !args.is_empty() || !kwargs.is_empty();
    args.drop_with(vm);
    kwargs.drop_with(vm);
    let Some(cls) = cls else {
        // `object.__new__(cls=C)` also lands here because `cls` is positional-only.
        return Err(ExcType::type_error("object.__new__(): not enough arguments"));
    };
    defer_drop!(cls, vm);

    let ty = TypeRef::from_value(cls, vm.heap).ok_or_else(|| {
        // `object.__new__(C())` passes an instance where a class is required.
        ExcType::type_error(format!(
            "object.__new__(X): X is not a type object ({})",
            cls.py_type_name(vm)
        ))
    })?;
    // Use the same path as `object()`.
    if ty == Type::Object {
        return new_object(excess, vm);
    }
    let class = ty
        // Native types, named tuples and host classes have their own storage.
        .as_py_class(vm.heap)
        // Metaclasses allocate `PyClass` objects instead of `Instance` objects.
        .filter(|class| !class.get(vm.heap).is_metaclass())
        .ok_or_else(|| ExcType::type_error_unsafe_object_new(ty, vm))?;
    if excess {
        // A custom `__new__` must pass only `cls` to `object.__new__`.
        if class.defines("__new__", vm) {
            return Err(ExcType::type_error(
                "object.__new__() takes exactly one argument (the type to instantiate)",
            ));
        }
        // Extra arguments require a custom `__init__`.
        if !class.defines("__init__", vm) {
            return Err(takes_no_arguments(class, vm));
        }
    }
    Ok(class.allocate(vm.heap))
}

/// Whether a native type defines its own `__init__` (CPython's `tp_init`), as
/// mutable containers and exceptions do; the rest build in `__new__`.
fn native_overrides_init(ty: Type) -> bool {
    ty.exc_type().is_some()
        || matches!(
            ty,
            Type::List
                | Type::Dict
                | Type::DefaultDict
                | Type::Counter
                | Type::Set
                | Type::Deque
                | Type::Property
                | Type::Path
                | Type::Random
                | Type::Module
                | Type::DecimalContext
                | Type::StringIo
                | Type::BytesIo
                | Type::Type
        )
}

/// The default class creation hook rejects all positional and keyword arguments.
pub(super) fn init_subclass(cls: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<()> {
    if matches!(args, ArgValues::Empty) {
        return Ok(());
    }
    let name = cls.dunder_name(vm.heap, vm.interns);
    args.check_zero_args(&format!("{name}.__init_subclass__"), vm.heap)
}

/// CPython's `object.__init__` wording for an initializer given extra arguments.
fn init_takes_one_argument(type_name: &str) -> RunError {
    ExcType::type_error(format!(
        "{type_name}.__init__() takes exactly one argument (the instance to initialize)"
    ))
}

/// `Foo() takes no arguments`, for a class with neither `__init__` nor `__new__`.
pub(crate) fn takes_no_arguments(class: PyClassId, vm: &VM<'_>) -> RunError {
    let name = class.name(vm);
    ExcType::type_error(format!("{name}() takes no arguments"))
}
