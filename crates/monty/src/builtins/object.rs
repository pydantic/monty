//! The members `object` provides to every class: `__new__`, `__init__`,
//! `__init_subclass__` and `__setattr__`.
//!
//! They are reached as `object.__init__`, through a class that defines no
//! override (`Foo.__init__`).

use monty_macros::pyattrs;

use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    hash::{HashValue, identity_hash},
    heap::{DropWithContext, HeapObjectRead, HeapRead},
    py_attrs::PyAttrs,
    types::{BoundMethod, PyClassId, PyTrait, Type, TypeRef, str::PyStr, r#type::bind_init_subclass},
    value::Value,
};

/// An `object()` instance stores only its heap identity.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Object;

#[pyattrs]
impl<'h> PyAttrs<'h> for Object {
    type Receiver = HeapRead<'h, Object>;

    #[pyvalue(DunderSetattr)]
    fn __setattr__(_vm: &mut VM<'_>) -> Value {
        Value::from(BuiltinsFunctions::ObjectSetattr)
    }

    #[pystaticmethod(DunderNew)]
    fn __new__(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
        builtin_object_new(vm, args)
    }

    #[pyvalue(DunderInit)]
    fn __init__(_vm: &mut VM<'_>) -> Value {
        Value::from(BuiltinsFunctions::ObjectInit)
    }

    #[pyvalue(DunderInitSubclass)]
    fn __init_subclass__(_vm: &mut VM<'_>) -> Value {
        Value::from(BuiltinsFunctions::ObjectInitSubclass)
    }
}

pub(crate) fn object_method(name: &str) -> Option<BuiltinsFunctions> {
    Some(match name {
        // Exists so a class that hooks attribute writes has a way to perform
        // one (see `limitations/classes.md`).
        "__setattr__" => BuiltinsFunctions::ObjectSetattr,
        "__new__" => BuiltinsFunctions::ObjectNew,
        "__init__" => BuiltinsFunctions::ObjectInit,
        "__init_subclass__" => BuiltinsFunctions::ObjectInitSubclass,
        _ => return None,
    })
}

impl<'h> HeapObjectRead<'h, Object> {
    fn get_attr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> Option<Value> {
        let class = Value::from(Type::Object);
        if attr.as_str(vm) == "__class__" {
            return Some(class);
        }

        let value = Type::Object.class_constant(attr, vm)?;
        // The table exposes unbound values. `__new__` stays unbound on instances.
        Some(match value {
            Value::Builtin(Builtins::Function(BuiltinsFunctions::ObjectInitSubclass)) => {
                bind_init_subclass(class, value, vm.heap)
            }
            Value::Builtin(Builtins::Function(BuiltinsFunctions::ObjectInit | BuiltinsFunctions::ObjectSetattr)) => {
                BoundMethod::allocate(self.clone_value(vm.heap), value, vm.heap)
            }
            value => value,
        })
        // drop-lint: ignore 2 drop value::Value -- The unused class is the immediate builtin type object.
    }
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

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        Ok(self.get_attr(attr, vm).map(CallResult::Value))
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        if let Some(value) = self.get_attr(attr, vm) {
            defer_drop!(value, vm);
            vm.call_function(value, args)
        } else {
            args.drop_with(vm);
            Err(ExcType::attribute_error("object", attr.as_str(vm)))
        }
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
/// arguments so the initializer can handle them. Otherwise, even a simple
/// `__init__(self, x)` would need a matching `__new__` just to discard `x`.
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
        // Even if `__init__` accepts `x`, a custom `__new__` must call `super().__new__(cls)` without it.
        if class.defines("__new__", vm) {
            return Err(ExcType::type_error(
                "object.__new__() takes exactly one argument (the type to instantiate)",
            ));
        }
        // With `object.__new__` inherited, only a custom `__init__` can consume the extra arguments.
        if !class.defines("__init__", vm) {
            return Err(takes_no_arguments(class, vm));
        }
    }
    Ok(class.allocate(vm.heap))
}

/// Arguments of `object.__init__(self, /, *args, **kwargs)`.
#[derive(FromArgs)]
#[from_args(name = "object.__init__")]
struct ObjectInitArgs {
    #[from_args(pos_only, default)]
    instance: Option<Value>,
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(varkwargs)]
    kwargs: KwargsValues,
}

/// `object.__init__(self, /, *args, **kwargs)` leaves the instance unchanged and returns `None`.
///
/// Python passes the same constructor arguments to `__new__` and `__init__`. If the receiver's
/// type overrides `__new__` but inherits `object.__init__` (as `int` does), the allocator handles
/// those arguments and this initializer ignores them.
///
/// Otherwise, extra positional or keyword arguments raise `TypeError`. If the type overrides
/// `__init__`, even a call through `super()` must pass no extra arguments, and CPython names
/// `object.__init__` in the error. If it inherits both methods from `object`, the error names
/// the receiver's type instead.
pub(crate) fn builtin_object_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ObjectInitArgs { instance, args, kwargs } = ObjectInitArgs::from_args(args, vm)?;
    let excess = !args.is_empty() || !kwargs.is_empty();
    args.drop_with(vm);
    kwargs.drop_with(vm);
    let Some(instance) = instance else {
        return Err(ExcType::type_error(
            "descriptor '__init__' of 'object' object needs an argument",
        ));
    };
    defer_drop!(instance, vm);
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
    match ty {
        // Immutable native types construct in `__new__` and inherit `object.__init__`.
        TypeRef::Native(base) if base != Type::Object && !native_overrides_init(base) => Ok(Value::None),
        _ => Err(init_takes_one_argument("object")),
    }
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

/// Arguments of `object.__init_subclass__(cls, /)`, which accepts no keywords.
#[derive(FromArgs)]
#[from_args(name = "object.__init_subclass__")]
struct ObjectInitSubclassArgs {
    #[from_args(pos_only, default)]
    cls: Option<Value>,
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(varkwargs)]
    kwargs: KwargsValues,
}

/// `object.__init_subclass__(cls)`: the hook run after a class statement,
/// which does nothing but reject arguments the statement passed.
pub(crate) fn builtin_object_init_subclass(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ObjectInitSubclassArgs { cls, args, kwargs } = ObjectInitSubclassArgs::from_args(args, vm)?;
    let given = args.len();
    let has_kwargs = !kwargs.is_empty();
    args.drop_with(vm);
    kwargs.drop_with(vm);
    let name = match cls {
        Some(cls) => {
            defer_drop!(cls, vm);
            match TypeRef::from_value(cls, vm.heap) {
                Some(ty) => ty.dunder_name(vm.heap, vm.interns).into_owned(),
                None => "object".to_owned(),
            }
        }
        None => "object".to_owned(),
    };
    if given > 0 {
        Err(ExcType::type_error(format!(
            "{name}.__init_subclass__() takes no arguments ({given} given)"
        )))
    } else if has_kwargs {
        Err(ExcType::type_error_no_kwargs(&format!("{name}.__init_subclass__")))
    } else {
        Ok(Value::None)
    }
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
