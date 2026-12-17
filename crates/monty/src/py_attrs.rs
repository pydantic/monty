//! Static attribute definitions for builtin types.

pub(crate) mod pytrait_adapters;

use std::mem;

use crate::{
    args::ArgValues,
    builtins::BuiltinsFunctions,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropGuard, DropWithContext},
    intern::{StaticStrings, StringId},
    py_value::PyValue,
    types::{BoundMethod, PyTrait, Type, TypeRef, builtin_descriptor::BuiltinDescriptor, str::PyStr},
    value::Value,
};

/// The receiver is the bound class object, including when called through an instance.
pub(crate) type ClassMethodCall = for<'h> fn(TypeRef, ArgValues, &mut VM<'h>) -> RunResult<CallResult>;
/// The generated handler checks that the receiver has the payload it expects.
pub(crate) type MethodCall = for<'h> fn(&mut PyValue<'h>, ArgValues, &mut VM<'h>) -> RunResult<CallResult>;

/// Python attribute definitions and the native view passed to their methods.
pub(crate) trait PyAttrs<'h> {
    type Receiver;
    const TABLE: AttrTable;
}

/// Enumeration and generated lookup for one native namespace.
#[derive(Clone, Copy)]
pub(crate) struct AttrTable {
    pub entries: &'static [(StaticStrings, AttrDef)],
    pub lookup: fn(StaticStrings) -> Option<AttrDef>,
}

#[derive(Clone, Copy)]
pub(crate) enum AttrDef {
    Method(MethodCall),
    ClassMethod(ClassMethodCall),
    /// Receives exactly the arguments supplied by the caller.
    StaticMethod(fn(ArgValues, &mut VM<'_>) -> RunResult<CallResult>),
    Value(fn(&mut VM<'_>) -> Value),
}

/// A native callable identified by its defining type and Python name.
///
/// Reading `list.append` returns this descriptor. Reading `items.append` binds it
/// to the original Python instance, which may be a subclass. The call opens its
/// native backing as needed. Class methods such as `dict.fromkeys` bind the class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct NativeMethod {
    pub owner: Type,
    pub name: StringId,
    /// Type queries and descriptor checks can run without access to the intern table.
    /// Older dumps omit this flag and only contain descriptors in this representation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    is_static: bool,
}

impl NativeMethod {
    /// Returns the underlying builtin function without binding a receiver.
    pub(crate) fn static_method(owner: Type, key: StaticStrings, vm: &VM<'_>) -> Value {
        // Preserve the published identity and dump encoding of `object.__new__`.
        if owner == Type::Object && key == StaticStrings::DunderNew {
            Value::from(BuiltinsFunctions::ObjectNew)
        } else {
            Value::NativeMethod(Self {
                owner,
                name: vm.interns.intern_static(key),
                is_static: true,
            })
        }
    }

    /// Builds a descriptor from its defining type and resolved name.
    /// If lookup supplied an owned receiver, the bound method takes that reference for future calls.
    pub(crate) fn descriptor(owner: Type, key: StaticStrings, receiver: Option<Value>, vm: &VM<'_>) -> Value {
        let method = Value::NativeMethod(Self {
            owner,
            name: vm.interns.intern_static(key),
            is_static: false,
        });
        match receiver {
            Some(receiver) => BoundMethod::allocate(receiver, method, vm.heap),
            None => method,
        }
    }

    /// Whether lookup returned a static method's underlying builtin function.
    pub(crate) fn is_static(self) -> bool {
        self.is_static
    }

    /// Whether this value implements `__get__`.
    ///
    /// Looking up a static method such as `str.maketrans` already returns the underlying
    /// builtin function. If a Python class stores it as `make`, reading `instance.make`
    /// must return that same function without binding the instance.
    pub(crate) fn is_descriptor(self) -> bool {
        !self.is_static
    }

    /// The Python type of the callable returned by attribute lookup.
    pub(crate) fn kind(self) -> Type {
        if self.is_static {
            Type::BuiltinFunction
        } else {
            Type::MethodDescriptor
        }
    }

    /// Reuses class-attribute dispatch when calling a saved method descriptor.
    /// A bound method prepends its receiver, so both call forms share argument handling and validation.
    pub(crate) fn call_unbound(self, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        self.owner.call_on_class(&PyStr::Interned(self.name), args, vm)
    }

    /// Implements instance binding for the descriptor's `__get__`.
    /// A compatible receiver is retained by the bound method for `__self__` and later calls.
    pub(crate) fn bind(self, receiver: &Value, vm: &VM<'_>) -> RunResult<Value> {
        let receiver_type = receiver.py_type(vm);
        check_receiver(self.owner, &PyStr::Interned(self.name), receiver_type, receiver, vm)?;
        Ok(BoundMethod::allocate(
            receiver.clone_with_heap(vm),
            Value::NativeMethod(self),
            vm.heap,
        ))
    }

    /// Exposes a bound method's name and qualified name.
    /// The qualified name uses the accessing class, including when it inherited the method.
    pub(crate) fn bound_attr(self, receiver: &Value, name: &str, vm: &VM<'_>) -> Option<Value> {
        match name {
            "__name__" => Some(Value::InternString(self.name)),
            "__qualname__" => {
                let ty = TypeRef::from_value(receiver, vm.heap).unwrap_or_else(|| receiver.py_type(vm));
                let name = ty.name(vm.heap, vm.interns);
                Some(self.qualname(name.rsplit_once('.').map_or(&*name, |(_, bare)| bare), vm))
            }
            _ => None,
        }
    }

    fn qualname(self, owner: &str, vm: &VM<'_>) -> Value {
        Value::from_str(format!("{owner}.{}", vm.interns.get_str(self.name)), vm.heap)
    }

    /// Both forms include the defining class in `__qualname__`, but only descriptors
    /// such as `list.append` expose it separately as `__objclass__`.
    pub(crate) fn attr(self, name: &str, vm: &VM<'_>) -> Option<Value> {
        Some(match name {
            "__name__" => Value::InternString(self.name),
            "__qualname__" => self.qualname(self.owner.dunder_name(), vm),
            "__objclass__" if self.is_descriptor() => Value::from(self.owner),
            // CPython exposes `str.maketrans` and `bytes.maketrans` as functions in
            // `builtins` with no bound receiver. Monty omits their native docstrings.
            "__self__" | "__doc__" if self.is_static => Value::None,
            "__module__" if self.is_static => Value::from_str("builtins", vm.heap),
            _ => return None,
        })
    }
}

#[monty_macros::pyattrs]
impl PyAttrs<'_> for NativeMethod {
    type Receiver = NativeMethod;

    #[pymethod(DunderGet)]
    fn __get__(method: NativeMethod, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
        let pair = args.get_one_two_args("__get__", vm.heap)?;
        defer_drop!(pair, vm);
        match pair {
            (Value::None, None | Some(Value::None)) => Err(ExcType::type_error("__get__(None, None) is invalid")),
            (Value::None, _) => Ok(Value::NativeMethod(method)),
            (instance, _) => method.bind(instance, vm),
        }
    }
}

/// Resolves an attribute read through the native MRO.
/// A class read leaves instance methods unbound. An instance read binds the original receiver.
/// Class methods bind the accessing class even when lookup found the method on a base.
/// Static methods return the same function through the class and its instances.
pub(crate) fn read_member<'h>(ty: Type, attr: &PyStr<'h>, instance: Option<&Value>, vm: &mut VM<'h>) -> Option<Value> {
    let key = attr.static_string(vm)?;
    let (owner, definition) = ty.lookup_static_attr(key)?;
    let receiver = match definition {
        AttrDef::StaticMethod(_) => return Some(NativeMethod::static_method(owner, key, vm)),
        AttrDef::Value(get) => return instance.is_none().then(|| get(vm)),
        AttrDef::ClassMethod(_) => Some(instance.map_or(Value::from(ty), |value| value.py_class(vm).to_value(vm.heap))),
        AttrDef::Method(_) => instance.map(|value| value.clone_with_heap(vm)),
    };
    Some(NativeMethod::descriptor(owner, key, receiver, vm))
}

/// Invokes a native instance descriptor with its first positional argument as the receiver.
///
/// Checks the original receiver's type against the descriptor owner.
pub(crate) fn call_unbound<'h>(
    owner: Type,
    attr: &PyStr<'h>,
    call: MethodCall,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    let (receiver, args) = match take_receiver(args) {
        Ok(parts) => parts,
        Err(args) => {
            args.drop_with(vm);
            return Err(ExcType::type_error(format!(
                "unbound method {}.{}() needs an argument",
                owner.dunder_name(),
                attr.as_str(vm),
            )));
        }
    };
    let mut pending = DropGuard::new((receiver, args), vm);
    let ((receiver, args), vm) = pending.as_parts_mut();
    // The guard owns the receiver until after the view drops.
    let mut view = receiver.py_value(vm);
    let receiver_type = view.py_type(vm);
    check_receiver(owner, attr, receiver_type, &view, vm)?;
    let args = mem::replace(args, ArgValues::Empty);
    if receiver_type == owner {
        // The handler can use the native view already opened for the type check.
        call(&mut view, args, vm)
    } else {
        // A Python subclass needs its backing view. A native subtype may need an adapter.
        call_method(owner, view, attr, call, args, vm)
    }
}

fn check_receiver<'h>(
    owner: Type,
    attr: &PyStr<'h>,
    receiver_type: TypeRef,
    receiver: &impl PyTrait<'h>,
    vm: &VM<'h>,
) -> RunResult<()> {
    if !receiver_type.is_subclass_of(owner.into(), vm.heap) {
        if BuiltinDescriptor::is_wrapper_type(owner) {
            return Err(ExcType::type_error("invalid descriptor receiver"));
        }
        return Err(ExcType::type_error(format!(
            "descriptor '{}' for '{}' objects doesn't apply to a '{}' object",
            attr.as_str(vm),
            owner.name(),
            receiver.py_type_name(vm),
        )));
    }
    Ok(())
}

/// Calls a descriptor found in the receiver's MRO or validated by [`call_unbound`].
/// Opens a Python subclass's backing for this call and reuses existing native views.
pub(crate) fn call_method<'h>(
    owner: Type,
    receiver: PyValue<'h>,
    attr: &PyStr<'h>,
    call: MethodCall,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    call_native_method(owner, &mut receiver.into_native(vm), attr, call, args, vm)
}

/// Calls a descriptor on an open native view.
/// A registered adapter can translate a different native layout, such as `bool` for `int` methods.
pub(crate) fn call_native_method<'h>(
    owner: Type,
    receiver: &mut PyValue<'h>,
    attr: &PyStr<'h>,
    call: MethodCall,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    if let Some(adapt) = owner.def().subtype_call
        && receiver.py_type(vm) != owner
    {
        adapt(receiver, attr, call, args, vm)
    } else {
        call(receiver, args, vm)
    }
}

/// Adapts a base descriptor to a native subtype with a different payload.
pub(crate) type SubtypeCall =
    for<'h> fn(&mut PyValue<'h>, &PyStr<'h>, MethodCall, ArgValues, &mut VM<'h>) -> RunResult<CallResult>;

/// Reports a receiver whose concrete payload could not be projected for this handler.
/// Releases the arguments because the handler never took ownership of them.
pub(crate) fn invalid_receiver(name: StaticStrings, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    args.drop_with(vm);
    let name: &str = name.into();
    Err(ExcType::type_error(format!("unsupported native receiver for '{name}'")))
}

/// Splits off the first positional argument as the descriptor receiver.
/// If it is missing, returns the original arguments so the caller can release them and report the error.
pub(crate) fn take_receiver(args: ArgValues) -> Result<(Value, ArgValues), ArgValues> {
    match args {
        ArgValues::One(receiver) => Ok((receiver, ArgValues::Empty)),
        ArgValues::Two(receiver, arg) => Ok((receiver, ArgValues::One(arg))),
        ArgValues::ArgsKargs { mut args, kwargs } if !args.is_empty() => {
            let receiver = args.remove(0);
            Ok((receiver, ArgValues::from_parts(args, kwargs)))
        }
        args => Err(args),
    }
}
