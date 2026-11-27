//! Static attribute definitions for builtin types.

pub(crate) mod pytrait_adapters;

use std::mem;

use crate::{
    args::ArgValues,
    builtins::BuiltinsFunctions,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{DropGuard, DropWithContext, HeapData},
    intern::{StaticStrings, StringId},
    py_value::PyValue,
    types::{
        BoundMethod, PyTrait, Type, TypeRef,
        builtin_descriptor::{self, BuiltinDescriptor},
        str::PyStr,
    },
    value::Value,
};

/// The receiver is the bound class object, including when called through an instance.
pub(crate) type ClassMethodCall = for<'h> fn(TypeRef, ArgValues, &mut VM<'h>) -> RunResult<CallResult>;
/// A generated handler that borrows the concrete payload from a receiver view.
pub(crate) type MethodCall = for<'h> fn(&mut PyValue<'h>, ArgValues, &mut VM<'h>) -> RunResult<CallResult>;
/// Reads an instance attribute synchronously and returns an owned value.
pub(crate) type Getter = for<'h> fn(&mut PyValue<'h>, &mut VM<'h>) -> RunResult<Value>;
/// Consumes the assigned value on both success and error.
pub(crate) type Setter = for<'h> fn(&mut PyValue<'h>, Value, &mut VM<'h>) -> RunResult<()>;

/// Adapts both infallible and fallible native accessors to the table signature.
pub(crate) trait IntoAttrResult<T> {
    fn into_attr_result(self) -> RunResult<T>;
}

impl<T> IntoAttrResult<T> for T {
    fn into_attr_result(self) -> RunResult<T> {
        Ok(self)
    }
}

impl<T> IntoAttrResult<T> for RunResult<T> {
    fn into_attr_result(self) -> Self {
        self
    }
}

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

/// The Python descriptor type exposed by a class read. Neither kind implies a writable attribute.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) enum DescriptorKind {
    /// `getset_descriptor`, as in `decimal.Context.prec`.
    GetSet,
    /// `member_descriptor`, as in `complex.real`. Read-only writes raise `AttributeError: readonly attribute`.
    Member,
}

/// One entry in a native type's attribute table, shared by class and instance lookup.
#[derive(Clone, Copy)]
pub(crate) enum AttrDef {
    Method(MethodCall),
    ClassMethod(ClassMethodCall),
    /// Receives exactly the arguments supplied by the caller.
    StaticMethod(fn(ArgValues, &mut VM<'_>) -> RunResult<CallResult>),
    Value(fn(&mut VM<'_>) -> Value),
    Accessor(Accessor),
}

/// The getter, optional setter and class visibility for a single instance attribute.
#[derive(Clone, Copy)]
pub(crate) struct Accessor {
    pub get: Getter,
    pub set: Option<Setter>,
    /// `None` keeps the getter and setter available on instances without exposing a class descriptor.
    pub descriptor: Option<DescriptorKind>,
}

impl Accessor {
    /// Class lookup creates a descriptor without running the getter.
    pub(crate) fn class_descriptor(self, owner: Type, key: StaticStrings, vm: &VM<'_>) -> Option<Value> {
        let kind = self.descriptor?;
        Some(builtin_descriptor::accessor(
            owner,
            vm.interns.intern_static(key),
            kind,
            vm,
        ))
    }

    /// `None` requests deletion, which no native accessor supports. `Some(Value::None)` assigns Python `None`.
    pub(crate) fn write<'h>(
        self,
        owner: Type,
        attr: &PyStr<'h>,
        instance: &Value,
        value: Option<Value>,
        vm: &mut VM<'h>,
    ) -> RunResult<()> {
        match (self.set, value) {
            // drop-lint: ignore call value::Value — TODO: triage refcount finding.
            (Some(set), Some(value)) => set(&mut instance.py_value(vm), value, vm),
            (_, value) => {
                value.drop_with(vm);
                Err(if matches!(self.descriptor, Some(DescriptorKind::Member)) {
                    ExcType::attribute_error_readonly()
                } else {
                    ExcType::attribute_error_not_writable(attr.as_str(vm), owner.name())
                })
            }
        }
        // drop-lint: ignore drop (std::option::Option<for<'a, 'b, 'c> fn(&'a mut py_value::PyValue<'b>, value::Value, &'c mut bytecode::vm::VM<'b>) -> std::result::Result<(), exception_private::RunError>>, std::option::Option<value::Value>) —
        // TODO: triage refcount finding.
    }
}

/// A native callable identified by its defining type and Python name.
///
/// Reading `list.append` returns this descriptor. Reading `items.append` wraps it in
/// a [`BoundMethod`] that holds `items`. Class methods such as `dict.fromkeys`
/// use the same representation with the class bound.
/// Static methods keep the defining owner for lookup and never bind a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct NativeMethod {
    pub owner: Type,
    pub name: StringId,
    /// Type queries and descriptor checks can run without access to the intern table.
    /// Older dumps omit this flag and only contain descriptors in this representation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    is_static: bool,
    /// Raw classmethod descriptors obtained from a native class namespace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    class_method: bool,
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
                class_method: false,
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
            class_method: false,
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
        } else if self.class_method {
            Type::ClassMethodDescriptor
        } else {
            Type::MethodDescriptor
        }
    }

    /// Reuses class-attribute dispatch when calling a saved method descriptor.
    /// A bound method prepends its receiver, so both call forms share argument handling and validation.
    pub(crate) fn call_unbound(self, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let attr = PyStr::Interned(self.name);
        if self.class_method {
            let (receiver, args) = take_receiver(args).map_err(|args| {
                args.drop_with(vm);
                ExcType::type_error(format!(
                    "descriptor '{}' of '{}' object needs an argument",
                    attr.as_str(vm),
                    self.owner.dunder_name()
                ))
            })?;
            defer_drop!(receiver, vm);
            let class = match self.descriptor_class(receiver, vm) {
                Ok(class) => class,
                Err(error) => {
                    args.drop_with(vm);
                    return Err(error);
                }
            };
            let Some((_, AttrDef::ClassMethod(call))) = self.owner.lookup_attr(&attr, vm) else {
                args.drop_with(vm);
                return Err(self.owner.attribute_error(&attr, vm));
            };
            return call(class, args, vm);
        }
        self.owner.call_on_class(&attr, args, vm)
    }

    fn validate_class(self, class: TypeRef, vm: &VM<'_>) -> RunResult<TypeRef> {
        if class.is_subclass_of(self.owner.into(), vm.heap)
            || (self.owner == Type::NamedTuple
                && matches!(class, TypeRef::Class(id) if matches!(vm.heap.get(id), HeapData::NamedTupleClass(_))))
        {
            Ok(class)
        } else {
            Err(ExcType::type_error(format!(
                "descriptor '{}' requires a subtype of '{}' but received '{}'",
                vm.interns.get_str(self.name),
                self.owner.dunder_name(),
                class.name(vm.heap, vm.interns)
            )))
        }
    }

    fn descriptor_class(self, value: &Value, vm: &VM<'_>) -> RunResult<TypeRef> {
        let class = TypeRef::from_value(value, vm.heap).ok_or_else(|| {
            ExcType::type_error(format!(
                "descriptor '{}' for type '{}' needs a type, not a '{}' as arg 2",
                vm.interns.get_str(self.name),
                self.owner.dunder_name(),
                value.py_type_name(vm)
            ))
        })?;
        self.validate_class(class, vm)
    }

    pub(crate) fn bind(self, instance: Option<&Value>, owner: Option<&Value>, vm: &VM<'_>) -> RunResult<Value> {
        let receiver = match (instance, owner) {
            (None, None) => return Err(ExcType::type_error("__get__(None, None) is invalid")),
            (_, Some(owner)) if self.class_method => self.descriptor_class(owner, vm)?.to_value(vm.heap),
            (Some(instance), None) if self.class_method => {
                self.validate_class(instance.py_type(vm), vm)?.to_value(vm.heap)
            }
            (None, Some(_)) => return Ok(Value::NativeMethod(self)),
            (Some(instance), _) => {
                check_receiver(
                    self.owner,
                    &PyStr::Interned(self.name),
                    instance.py_type(vm),
                    instance,
                    vm,
                )?;
                instance.clone_with_heap(vm)
            }
        };
        Ok(BoundMethod::allocate(receiver, Value::NativeMethod(self), vm.heap))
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
        let is_new = self.is_static && vm.interns.static_string(self.name) == Some(StaticStrings::DunderNew);
        Some(match name {
            "__name__" => Value::InternString(self.name),
            "__qualname__" => self.qualname(self.owner.dunder_name(), vm),
            "__objclass__" if self.is_descriptor() => Value::from(self.owner),
            "__self__" if is_new => Value::from(self.owner),
            "__module__" if is_new => Value::None,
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
        let (instance, owner) = pair;
        method.bind(
            (!matches!(instance, Value::None)).then_some(instance),
            owner.as_ref().filter(|v| !matches!(v, Value::None)),
            vm,
        )
    }
}

impl AttrDef {
    /// Return the unbound namespace entry without invoking instance getters.
    pub(crate) fn namespace_value(self, owner: Type, key: StaticStrings, vm: &mut VM<'_>) -> Option<Value> {
        Some(match self {
            Self::StaticMethod(_) => NativeMethod::static_method(owner, key, vm),
            Self::Value(get) => get(vm),
            Self::Accessor(accessor) => return accessor.class_descriptor(owner, key, vm),
            Self::Method(_) | Self::ClassMethod(_) => Value::NativeMethod(NativeMethod {
                owner,
                name: vm.interns.intern_static(key),
                is_static: false,
                class_method: matches!(self, Self::ClassMethod(_)),
            }),
        })
    }
}

/// Class reads expose descriptors without running their getters.
pub(crate) fn read_class_member<'h>(ty: Type, attr: &PyStr<'h>, vm: &mut VM<'h>) -> Option<Value> {
    let key = attr.static_string(vm)?;
    let (owner, definition) = ty.lookup_static_attr(key)?;
    let receiver = match definition {
        AttrDef::StaticMethod(_) => return Some(NativeMethod::static_method(owner, key, vm)),
        AttrDef::Value(get) => return Some(get(vm)),
        AttrDef::Accessor(accessor) => return accessor.class_descriptor(owner, key, vm),
        AttrDef::ClassMethod(_) => Some(Value::from(ty)),
        AttrDef::Method(_) => None,
    };
    Some(NativeMethod::descriptor(owner, key, receiver, vm))
}

/// Bind methods to the original receiver and run accessors on its native payload.
pub(crate) fn read_member<'h>(
    ty: Type,
    attr: &PyStr<'h>,
    instance: &Value,
    vm: &mut VM<'h>,
) -> Option<RunResult<Value>> {
    let key = attr.static_string(vm)?;
    let (owner, definition) = ty.lookup_static_attr(key)?;
    let receiver = match definition {
        AttrDef::StaticMethod(_) => return Some(Ok(NativeMethod::static_method(owner, key, vm))),
        AttrDef::Value(_) => return None,
        AttrDef::Accessor(accessor) => return Some((accessor.get)(&mut instance.py_value(vm), vm)),
        AttrDef::ClassMethod(_) => instance.py_class(vm).to_value(vm.heap),
        AttrDef::Method(_) => instance.clone_with_heap(vm),
    };
    Some(Ok(NativeMethod::descriptor(owner, key, Some(receiver), vm)))
}

/// Invokes a native instance descriptor with its first positional argument as the receiver.
///
/// The caller supplies the handler found during lookup. Validation opens the receiver view once
/// so invocation can reuse it. Inherited methods can adapt that view when the subtype has a
/// different native layout.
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
        // Inherited native methods may need an adapter for the receiver layout.
        call_method(owner, &mut view, attr, call, args, vm)
    }
}

/// Explicit descriptor calls require an instance of the defining type or a subclass.
pub(crate) fn check_receiver<'h>(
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

/// Invokes a resolved descriptor on a receiver compatible with its defining type.
///
/// The caller establishes compatibility through MRO lookup or explicit receiver validation.
/// A registered adapter can translate a different native layout, such as `bool` for `int` methods.
pub(crate) fn call_method<'h>(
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
    Err(invalid_receiver_error(name))
}

pub(crate) fn invalid_receiver_error(name: StaticStrings) -> RunError {
    let name: &str = name.into();
    ExcType::type_error(format!("unsupported native receiver for '{name}'"))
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
