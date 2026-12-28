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
    heap::{DropWithContext, HeapData, HeapId, HeapObjectRead, HeapRead},
    py_attrs::PyAttrs,
    types::{
        BoundMethod, Dict, Instance, PyTrait, Type, TypeRef,
        instance::{class_defines, class_lookup, namespace_member},
        str::PyStr,
        r#type::bind_init_subclass,
    },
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
    #[from_args(pos_only, default)]
    cls: Option<Value>,
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(varkwargs)]
    kwargs: KwargsValues,
}

/// `object.__new__(cls, *args, **kwargs)`: a new, empty instance of the class `cls`.
///
/// Extra arguments are an error unless the class overrides `__init__` and not
/// `__new__`, CPython's `object_new` rule. A native type with its own layout
/// requires its own allocator.
pub(crate) fn builtin_object_new(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ObjectNewArgs { cls, args, kwargs } = ObjectNewArgs::from_args(args, vm)?;
    let excess = !args.is_empty() || !kwargs.is_empty();
    args.drop_with(vm);
    kwargs.drop_with(vm);
    let Some(cls) = cls else {
        return Err(ExcType::type_error("object.__new__(): not enough arguments"));
    };
    defer_drop!(cls, vm);

    let class_id = match TypeRef::from_value(cls, vm.heap) {
        Some(TypeRef::Native(Type::Object)) => return new_object(excess, vm),
        Some(TypeRef::Native(ty)) => {
            let name = ty.dunder_name();
            return Err(ExcType::type_error_unsafe_object_new(name, name));
        }
        Some(ty @ TypeRef::Class(id)) if matches!(vm.heap.get(id), HeapData::Class(_)) && !ty.is_metaclass(vm.heap) => {
            if ty.nearest_exc_type(vm.heap).is_some() {
                let name = ty.dunder_name(vm.heap, vm.interns);
                let mut allocator = None;
                for (index, ancestor) in ty.mro(vm.heap).enumerate() {
                    vm.heap.tracker().check_time_every(index)?;
                    let found = match ancestor {
                        TypeRef::Class(anc_id) => namespace_member(anc_id, "__new__", vm.heap, vm.interns).is_none(),
                        TypeRef::Native(_) => true,
                    };
                    if found {
                        allocator = Some(ancestor);
                        break;
                    }
                }
                let base = allocator
                    .unwrap_or(TypeRef::Native(Type::BaseException))
                    .dunder_name(vm.heap, vm.interns);
                return Err(ExcType::type_error_unsafe_object_new(&name, &base));
            }
            id
        }
        Some(ty @ TypeRef::Class(id)) => {
            // Metaclasses, named tuple classes and host classes require their own allocators.
            let name = ty.dunder_name(vm.heap, vm.interns);
            let base = match vm.heap.get(id) {
                // Metaclasses and opaque host classes name their own constructor.
                HeapData::Class(_) | HeapData::HostClassType(_) => name.as_ref(),
                // For named tuples, the native base owns the instance layout.
                _ => ty
                    .mro(vm.heap)
                    .find_map(TypeRef::native)
                    .map_or("object", Type::dunder_name),
            };
            return Err(ExcType::type_error_unsafe_object_new(&name, base));
        }
        None => {
            return Err(ExcType::type_error(format!(
                "object.__new__(X): X is not a type object ({})",
                cls.py_type_name(vm)
            )));
        }
    };
    if excess {
        if class_defines(class_id, "__new__", vm) {
            return Err(ExcType::type_error(
                "object.__new__() takes exactly one argument (the type to instantiate)",
            ));
        }
        if !class_defines(class_id, "__init__", vm) {
            return Err(takes_no_arguments(class_id, vm));
        }
    }
    vm.heap.inc_ref(class_id);
    let instance = Instance::new(class_id, Dict::new());
    Ok(Value::allocate(instance, vm.heap))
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

/// `object.__init__(self, *args, **kwargs)`: does nothing, but rejects extra
/// arguments unless the class overrides `__new__` and not `__init__`, CPython's
/// `object_init` rule.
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
    match instance.py_type(vm) {
        TypeRef::Class(class_id) if matches!(vm.heap.get(class_id), HeapData::Class(_)) => {
            if TypeRef::Class(class_id).nearest_exc_type(vm.heap).is_some()
                && matches!(
                    class_lookup(class_id, "__init__", vm.heap, vm.interns),
                    Some(Value::Builtin(Builtins::Function(BuiltinsFunctions::ObjectInit)))
                )
            {
                Ok(Value::None)
            } else if class_defines(class_id, "__init__", vm) {
                Err(init_takes_one_argument("object"))
            } else if class_defines(class_id, "__new__", vm) {
                Ok(Value::None)
            } else {
                let name = TypeRef::Class(class_id).name(vm.heap, vm.interns);
                Err(init_takes_one_argument(&name))
            }
        }
        // Immutable native types construct in `__new__` and leave `object.__init__`
        // in place, so CPython lets it ignore their arguments.
        TypeRef::Native(ty) if ty != Type::Object && !native_overrides_init(ty) => Ok(Value::None),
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
pub(crate) fn takes_no_arguments(class_id: HeapId, vm: &VM<'_>) -> RunError {
    let name = TypeRef::Class(class_id).name(vm.heap, vm.interns);
    ExcType::type_error(format!("{name}() takes no arguments"))
}
