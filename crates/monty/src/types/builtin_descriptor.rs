//! The builtin property, classmethod and staticmethod wrappers.

use std::fmt::{self, Write};

use monty_macros::pyattrs;
use smallvec::smallvec;

use super::{BoundMethod, LazyHeapSet, PyTrait, Type, str::PyStr};
use crate::{
    args::{ArgValues, FromArgs},
    builtins::type_of_ref,
    bytecode::{CallResult, RunReentryGuard, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    function,
    hash::{HashValue, identity_hash},
    heap::{DropGuard, DropWithContext, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReadOutput},
    intern::{FunctionId, StringId},
    py_attrs::{self, Accessor, AttrDef, DescriptorKind, PyAttrs},
    value::Value,
};

/// Builtin descriptor state; each wrapper stores only the values its protocol needs.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum BuiltinDescriptor {
    Property {
        fget: Value,
        fset: Value,
        fdel: Value,
        doc: Value,
        /// __set_name__ accepts any Python value, including a non-string name.
        name: Option<Value>,
    },
    ClassMethod(Value),
    StaticMethod(Value),
    /// A class-level descriptor, never an instance-only field. Dumps retain the Python descriptor kind
    /// and identify the handlers by declaring type and name rather than storing function pointers.
    Accessor {
        owner: Type,
        name: StringId,
        kind: DescriptorKind,
    },
}

impl BuiltinDescriptor {
    /// Even a read-only descriptor takes precedence over an entry in the instance dictionary.
    pub(crate) fn is_data(&self) -> bool {
        matches!(self, Self::Property { .. } | Self::Accessor { .. })
    }

    pub(crate) fn is_wrapper_type(ty: Type) -> bool {
        matches!(ty, Type::Property | Type::ClassMethod | Type::StaticMethod)
    }

    /// Include every owned edge, including names installed by __set_name__, in cycle collection.
    pub(crate) fn visit_children(&self, on_child: &mut impl FnMut(HeapId)) {
        let mut visit = |value: &Value| {
            if let Value::Ref(id) = value {
                on_child(*id);
            }
        };
        match self {
            Self::Property {
                fget,
                fset,
                fdel,
                doc,
                name,
            } => {
                for value in [fget, fset, fdel, doc] {
                    visit(value);
                }
                if let Some(name) = name {
                    visit(name);
                }
            }
            Self::ClassMethod(function) | Self::StaticMethod(function) => visit(function),
            Self::Accessor { .. } => {}
        }
    }

    /// Python type of the wrapper, independent of its wrapped callable.
    pub(crate) fn kind(&self) -> Type {
        match self {
            Self::Property { .. } => Type::Property,
            Self::ClassMethod(_) => Type::ClassMethod,
            Self::StaticMethod(_) => Type::StaticMethod,
            Self::Accessor { kind, .. } => match kind {
                DescriptorKind::Member => Type::MemberDescriptor,
                DescriptorKind::GetSet => Type::GetSetDescriptor,
            },
        }
    }
}

/// Optional property accessors; None leaves the corresponding operation unavailable.
#[derive(FromArgs)]
#[from_args(name = "property")]
struct PropertyArgs {
    #[from_args(default)]
    fget: Option<Value>,
    #[from_args(default)]
    fset: Option<Value>,
    #[from_args(default)]
    fdel: Option<Value>,
    #[from_args(default)]
    doc: Option<Value>,
}

/// The callable to bind to the eventual owner class.
#[derive(FromArgs)]
#[from_args(name = "classmethod")]
struct ClassMethodArgs {
    #[from_args(pos_only)]
    function: Value,
}

/// The callable returned unchanged by staticmethod.__get__.
#[derive(FromArgs)]
#[from_args(name = "staticmethod")]
struct StaticMethodArgs {
    #[from_args(pos_only)]
    function: Value,
}

/// Receiver and replacement callable after the accessor-specific arity check.
#[derive(FromArgs)]
#[from_args(name = "property accessor")]
struct AccessorArgs {
    #[from_args(pos_only)]
    receiver: Value,
    #[from_args(pos_only)]
    function: Value,
}

/// Construct a property; an unset `__name__` or `__doc__` is read from the current getter.
pub(crate) fn property_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let PropertyArgs { fget, fset, fdel, doc } = PropertyArgs::from_args(args, vm)?;
    Ok(Value::allocate(
        BuiltinDescriptor::Property {
            fget: fget.unwrap_or(Value::None),
            fset: fset.unwrap_or(Value::None),
            fdel: fdel.unwrap_or(Value::None),
            doc: doc.unwrap_or(Value::None),
            name: None,
        },
        vm.heap,
    ))
}

/// Construct a descriptor that binds its callable to the owner class.
pub(crate) fn classmethod_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ClassMethodArgs { function } = ClassMethodArgs::from_args(args, vm)?;
    Ok(classmethod(function, vm))
}

/// Wrap a callable in a classmethod, including implicit wrappers installed by type.__new__.
pub(crate) fn classmethod(function: Value, vm: &mut VM<'_>) -> Value {
    Value::allocate(BuiltinDescriptor::ClassMethod(function), vm.heap)
}

/// Construct a descriptor that returns its callable without binding.
pub(crate) fn staticmethod_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let StaticMethodArgs { function } = StaticMethodArgs::from_args(args, vm)?;
    Ok(Value::allocate(BuiltinDescriptor::StaticMethod(function), vm.heap))
}

/// A class read exposes the descriptor without evaluating the getter.
pub(crate) fn accessor(owner: Type, name: StringId, kind: DescriptorKind, vm: &VM<'_>) -> Value {
    Value::allocate(BuiltinDescriptor::Accessor { owner, name, kind }, vm.heap)
}

/// Resolve the saved name against its declaring type, not an override on the receiver.
fn native_access<'h>(owner: Type, name: StringId, instance: &Value, vm: &VM<'h>) -> RunResult<(PyStr<'h>, Accessor)> {
    let attr = PyStr::Interned(name);
    py_attrs::check_receiver(owner, &attr, instance.py_type(vm), instance, vm)?;
    match owner.lookup_attr(&attr, vm) {
        Some((declaring, AttrDef::Accessor(accessor))) if declaring == owner => Ok((attr, accessor)),
        _ => Err(owner.attribute_error(&attr, vm)),
    }
}

/// Bind an implicit attribute read using its instance and owning sandbox class.
pub(crate) fn get(id: HeapId, instance: Option<HeapId>, owner: HeapId, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let instance = instance.map_or(Value::None, |id| {
        vm.heap.inc_ref(id);
        Value::Ref(id)
    });
    defer_drop!(instance, vm);
    vm.heap.inc_ref(owner);
    let owner = Value::Ref(owner);
    defer_drop!(owner, vm);
    protocol_get(id, instance, Some(owner), vm)
}

/// Bind explicit __get__ calls too, including builtin receivers such as property(len).__get__([]).
fn protocol_get(id: HeapId, instance: &Value, owner: Option<&Value>, vm: &mut VM<'_>) -> RunResult<CallResult> {
    if matches!(instance, Value::None) && owner.is_none_or(|v| matches!(v, Value::None)) {
        return Err(ExcType::type_error("__get__(None, None) is invalid"));
    }
    let HeapData::BuiltinDescriptor(descriptor) = vm.heap.get(id) else {
        return Err(ExcType::type_error("invalid descriptor receiver"));
    };
    match &**descriptor {
        BuiltinDescriptor::StaticMethod(function) => Ok(CallResult::Value(function.clone_with_heap(vm))),
        BuiltinDescriptor::ClassMethod(function) => {
            let func = function.clone_with_heap(vm.heap);
            let instance = match owner {
                Some(owner) if !matches!(owner, Value::None) => owner.clone_with_heap(vm.heap),
                _ => type_of_ref(vm, instance),
            };
            Ok(CallResult::Value(BoundMethod::allocate(instance, func, vm.heap)))
        }
        BuiltinDescriptor::Property { .. } | BuiltinDescriptor::Accessor { .. } if matches!(instance, Value::None) => {
            vm.heap.inc_ref(id);
            Ok(CallResult::Value(Value::Ref(id)))
        }
        BuiltinDescriptor::Accessor { owner, name, .. } => {
            let (_, accessor) = native_access(*owner, *name, instance, vm)?;
            py_attrs::get_accessor(*owner, accessor, &mut instance.py_value(vm), vm).map(CallResult::Value)
        }
        BuiltinDescriptor::Property { fget, .. } => {
            let function = fget.clone_with_heap(vm);
            defer_drop!(function, vm);
            if matches!(function, Value::None) {
                Err(missing_accessor(id, instance, "getter", vm)?)
            } else {
                // Native getter chains can recurse without installing a Python frame.
                vm.enter_run_reentry()?;
                let mut reentry = RunReentryGuard::new(vm);
                let vm = &mut *reentry;
                vm.call_function(function, ArgValues::One(instance.clone_with_heap(vm.heap)))
            }
        }
    }
}

/// Run a native setter or a property's mutation hook, discarding any return value.
pub(crate) fn mutate(id: HeapId, object: &Value, value: Option<Value>, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let mut pending = DropGuard::new(value, vm);
    let (value, vm) = pending.as_parts();
    let HeapData::BuiltinDescriptor(descriptor) = vm.heap.get(id) else {
        return Err(ExcType::type_error("invalid descriptor receiver"));
    };
    if let BuiltinDescriptor::Accessor { owner, name, .. } = **descriptor {
        let (attr, accessor) = native_access(owner, name, object, vm)?;
        let (value, vm) = pending.into_parts();
        accessor.write(owner, &attr, object, value, vm)?;
        return Ok(CallResult::Value(Value::None));
    }
    let BuiltinDescriptor::Property { fset, fdel, .. } = &**descriptor else {
        return Err(ExcType::type_error("descriptor does not support mutation"));
    };
    let (function, accessor) = if value.is_some() {
        (fset, "setter")
    } else {
        (fdel, "deleter")
    };
    let function = function.clone_with_heap(vm.heap);
    defer_drop!(function, vm);
    if matches!(function, Value::None) {
        Err(missing_accessor(id, object, accessor, vm)?)
    } else {
        let mut args = smallvec![object.clone_with_heap(vm.heap)];
        // drop-lint: ignore call std::option::Option<value::Value> — TODO: triage refcount finding.
        args.extend(value.as_ref().map(|v| v.clone_with_heap(vm.heap)));
        super::descriptor::discard_call(function.clone_with_heap(vm.heap), args, vm)
    }
}

/// Include the property's current name and the receiver's class in missing-accessor errors.
fn missing_accessor(id: HeapId, object: &Value, accessor: &str, vm: &mut VM<'_>) -> RunResult<RunError> {
    let name = match vm.heap.get(id) {
        HeapData::BuiltinDescriptor(descriptor) => match &**descriptor {
            BuiltinDescriptor::Property { name, fget, .. } => property_name(name.as_ref(), fget, vm),
            _ => None,
        },
        _ => None,
    };
    defer_drop!(name, vm);
    let name = name
        .as_ref()
        .map(|name| {
            let repr = name.py_repr(vm)?;
            defer_drop!(repr, vm);
            Ok::<_, RunError>(repr.as_str(vm).expect("repr is a string").to_owned())
        })
        .transpose()?;
    Ok(ExcType::attribute_error_property(
        name.as_deref(),
        &object.py_type_name(vm),
        accessor,
    ))
}

/// Builtin property accessors and descriptor protocol methods exposed as bound callables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[monty_macros::explicit_discriminants(checksum = 0xebda_e8ae_e713_97a7)]
pub(crate) enum DescriptorMethod {
    Getter = 0,
    Setter = 1,
    Deleter = 2,
    Get = 3,
    Set = 4,
    Delete = 5,
    SetName = 6,
}

impl fmt::Display for DescriptorMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Getter => "property.getter",
            Self::Setter => "property.setter",
            Self::Deleter => "property.deleter",
            Self::Get => "descriptor.__get__",
            Self::Set => "descriptor.__set__",
            Self::Delete => "descriptor.__delete__",
            Self::SetName => "property.__set_name__",
        })
    }
}

impl DescriptorMethod {
    /// Parse the bound receiver and Python-visible arguments before dispatching a wrapper method.
    pub(crate) fn call(self, vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
        if matches!(self, Self::Get | Self::Set | Self::Delete | Self::SetName) {
            self.protocol_call(vm, args)
        } else {
            let method = self.to_string();
            let args = args.reject_kwargs(&method, vm.heap)?;
            let given = args.count().saturating_sub(1);
            let guard = DropGuard::new(args, vm);
            if given != 1 {
                return Err(ExcType::type_error_arg_count(&method, 1, given));
            }
            let (args, vm) = guard.into_parts();
            let AccessorArgs { receiver, function } = AccessorArgs::from_args(args, vm)?;
            defer_drop!(receiver, vm);
            defer_drop!(function, vm);
            if let Value::Ref(id) = receiver
                && let HeapData::BuiltinDescriptor(descriptor) = vm.heap.get(*id)
                && let BuiltinDescriptor::Property {
                    fget,
                    fset,
                    fdel,
                    doc,
                    name,
                } = &**descriptor
            {
                let property = BuiltinDescriptor::Property {
                    fget: if self == Self::Getter { function } else { fget }.clone_with_heap(vm.heap),
                    fset: if self == Self::Setter { function } else { fset }.clone_with_heap(vm.heap),
                    fdel: if self == Self::Deleter { function } else { fdel }.clone_with_heap(vm.heap),
                    doc: doc.clone_with_heap(vm.heap),
                    name: name.as_ref().map(|name| name.clone_with_heap(vm.heap)),
                };
                Ok(CallResult::Value(Value::allocate(property, vm.heap)))
            } else {
                Err(ExcType::type_error("invalid property receiver"))
            }
        }
    }

    /// Check the overloaded slot-wrapper signatures, counting arguments after the bound receiver.
    fn protocol_call(self, vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
        let keyword_name = if self == Self::Get {
            "wrapper __get__"
        } else {
            "descriptor"
        };
        let args = args.into_pos_only(keyword_name, vm.heap)?;
        defer_drop!(args, vm);
        let Some(Value::Ref(id)) = args.as_slice().first() else {
            return Err(ExcType::type_error("invalid descriptor receiver"));
        };
        if !matches!(vm.heap.get(*id), HeapData::BuiltinDescriptor(_)) {
            return Err(ExcType::type_error("invalid descriptor receiver"));
        }
        let given = args.len() - 1;
        match (self, args.as_slice()) {
            (Self::Get, [_, instance, owner]) => protocol_get(*id, instance, Some(owner), vm),
            (Self::Get, [_, instance]) => protocol_get(*id, instance, None, vm),
            (Self::Set, [_, object, value]) => mutate(*id, object, Some(value.clone_with_heap(vm.heap)), vm),
            (Self::Delete, [_, object]) => mutate(*id, object, None, vm),
            (Self::SetName, [_, _, name]) => {
                set_name(*id, name, vm)?;
                Ok(CallResult::Value(Value::None))
            }
            _ => Err(match self {
                Self::Get if given < 1 => ExcType::type_error_at_least("__get__", 1, given),
                Self::Get => ExcType::type_error_at_most("__get__", 2, given),
                Self::Set => ExcType::type_error_arg_count("__set__", 2, given),
                Self::Delete => ExcType::type_error(format!("expected 1 argument, got {given}")),
                Self::SetName => ExcType::type_error_too_many_positional_range("__set_name__", 2, 2, given, 0),
                _ => ExcType::type_error("invalid descriptor method"),
            }),
        }
    }
}

pub(crate) struct PyPropertyImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyPropertyImpl {
    type Receiver = HeapObjectRead<'heap, BuiltinDescriptor>;

    #[pymethod(Getter)]
    fn getter<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Getter.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }

    #[pymethod(Setter)]
    fn setter<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Setter.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }

    #[pymethod(Deleter)]
    fn deleter<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Deleter.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }

    #[pymethod(DunderGet)]
    fn __get__<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Get.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }

    #[pymethod(DunderSet)]
    fn __set__<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Set.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }

    #[pymethod(DunderDelete)]
    fn __delete__<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Delete.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }

    #[pymethod(DunderSetName)]
    fn __set_name__<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::SetName.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }
}

pub(crate) struct PyFunctionDescriptorImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyFunctionDescriptorImpl {
    type Receiver = HeapObjectRead<'heap, BuiltinDescriptor>;

    #[pymethod(DunderGet)]
    fn __get__<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Get.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }
}

/// The protocol methods of `member_descriptor` and `getset_descriptor`.
pub(crate) struct PyAccessorDescriptorImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyAccessorDescriptorImpl {
    type Receiver = HeapObjectRead<'heap, BuiltinDescriptor>;

    #[pymethod(DunderGet)]
    fn __get__<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Get.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }

    #[pymethod(DunderSet)]
    fn __set__<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Set.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }

    #[pymethod(DunderDelete)]
    fn __delete__<'h>(
        descriptor: &HeapObjectRead<'h, BuiltinDescriptor>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        DescriptorMethod::Delete.call(vm, args.prepend(descriptor.clone_value(vm.heap)))
    }
}

impl HeapItem for BuiltinDescriptor {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        match self {
            Self::Property {
                fget,
                fset,
                fdel,
                doc,
                name,
            } => {
                for value in [fget, fset, fdel, doc] {
                    value.py_dec_ref_ids(stack);
                }
                if let Some(name) = name {
                    name.py_dec_ref_ids(stack);
                }
            }
            Self::ClassMethod(function) | Self::StaticMethod(function) => function.py_dec_ref_ids(stack),
            Self::Accessor { .. } => {}
        }
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, BuiltinDescriptor> {
    fn py_type(&self, vm: &VM<'h>) -> super::TypeRef {
        self.get(vm.heap).kind().into()
    }

    fn py_hash(&self, _: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(identity_hash(self.id())))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        match self.get(vm.heap) {
            BuiltinDescriptor::Accessor { owner, name, kind } => {
                let kind = match kind {
                    DescriptorKind::Member => "member",
                    DescriptorKind::GetSet => "attribute",
                };
                Ok(write!(
                    f,
                    "<{kind} '{}' of '{}' objects>",
                    vm.interns.get_str(*name),
                    owner.name()
                )?)
            }
            descriptor => Ok(write!(f, "<{} object>", descriptor.kind())?),
        }
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let descriptor = self.get(vm.heap);
        let name = attr.as_str(vm);
        Ok(match descriptor {
            BuiltinDescriptor::Property {
                fget,
                fset,
                fdel,
                doc,
                name: set_name,
            } => {
                let value = match name {
                    "fget" => Some(fget.clone_with_heap(vm.heap)),
                    "fset" => Some(fset.clone_with_heap(vm.heap)),
                    "fdel" => Some(fdel.clone_with_heap(vm.heap)),
                    "__doc__" if !matches!(doc, Value::None) => Some(doc.clone_with_heap(vm.heap)),
                    // Like CPython, an unset docstring comes from the current getter, so a
                    // `getter()` copy reports the new getter's.
                    "__doc__" => Some(getter_attr(fget, "__doc__", vm).unwrap_or(Value::None)),
                    "__name__" => property_name(set_name.as_ref(), fget, vm),
                    _ => None,
                };
                value.map(CallResult::Value)
            }
            BuiltinDescriptor::Accessor { owner, name: key, .. } => match name {
                "__name__" => Some(CallResult::Value(Value::InternString(*key))),
                "__objclass__" => Some(CallResult::Value(Value::from(*owner))),
                "__qualname__" => {
                    let qualname = format!("{}.{}", owner.dunder_name(), vm.interns.get_str(*key));
                    Some(CallResult::Value(Value::from_str(qualname, vm.heap)))
                }
                "__doc__" => {
                    let doc = match (*owner, vm.interns.get_str(*key)) {
                        (Type::Complex | Type::Int | Type::Float, "real") => {
                            Value::from_str("the real part of a complex number", vm.heap)
                        }
                        (Type::Complex | Type::Int | Type::Float, "imag") => {
                            Value::from_str("the imaginary part of a complex number", vm.heap)
                        }
                        (Type::Int, "numerator") => {
                            Value::from_str("the numerator of a rational number in lowest terms", vm.heap)
                        }
                        (Type::Int, "denominator") => {
                            Value::from_str("the denominator of a rational number in lowest terms", vm.heap)
                        }
                        _ => Value::None,
                    };
                    Some(CallResult::Value(doc))
                }
                _ => None,
            },
            BuiltinDescriptor::ClassMethod(function) | BuiltinDescriptor::StaticMethod(function) => match name {
                "__func__" | "__wrapped__" => Some(CallResult::Value(function.clone_with_heap(vm.heap))),
                // CPython copies these from the wrapped function when the descriptor is made.
                "__name__" | "__qualname__" | "__doc__" | "__module__" => def_function(function, vm)
                    .and_then(|(func_id, globals)| function::metadata_attr(func_id, globals, name, vm))
                    .map(CallResult::Value),
                _ => None,
            },
        })
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        let mut guard = DropGuard::new(args, vm);
        let (_, vm) = guard.as_parts_mut();
        let Some(CallResult::Value(callable)) = self.py_getattr(attr, vm)? else {
            return Err(ExcType::attribute_error(self.get(vm.heap).kind(), attr.as_str(vm)));
            // drop-lint: ignore drop bytecode::vm::call::CallResult — The getter only returns None or a Value result.
        };
        let (args, vm) = guard.into_parts();
        defer_drop!(callable, vm);
        vm.call_function(callable, args)
    }

    fn py_call(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        if let BuiltinDescriptor::StaticMethod(function) = self.get(vm.heap) {
            let function = function.clone_with_heap(vm);
            let mut guard = DropGuard::new((function, args), vm);
            let (_, vm) = guard.as_parts_mut();
            vm.enter_run_reentry()?;
            let ((function, args), vm) = guard.into_parts();
            let mut reentry = RunReentryGuard::new(vm);
            let vm = &mut *reentry;
            defer_drop!(function, vm);
            vm.call_function(function, args)
        } else {
            args.drop_with(vm);
            Err(ExcType::type_error_not_callable_object(&self.py_type_name(vm)))
        }
    }
}

/// The `def` or `lambda` behind `function` and the globals dict it was made under, read
/// without executing an arbitrary callable's attribute hooks.
pub(crate) fn def_function(function: &Value, vm: &VM<'_>) -> Option<(FunctionId, Option<HeapId>)> {
    match function {
        Value::DefFunction(id) => Some((*id, None)),
        Value::Ref(id) => match vm.heap.get(*id) {
            HeapData::Closure(f) => Some((f.func_id, f.globals)),
            HeapData::FunctionDefaults(f) => Some((f.func_id, f.globals)),
            _ => None,
        },
        _ => None,
    }
}

/// A property's `__name__`: the one `__set_name__` stored, else its current getter's, as in CPython.
fn property_name(name: Option<&Value>, fget: &Value, vm: &VM<'_>) -> Option<Value> {
    // drop-lint: ignore call std::option::Option<value::Value> — TODO: triage refcount finding.
    name.map(|name| name.clone_with_heap(vm.heap))
        .or_else(|| getter_attr(fget, "__name__", vm))
}

/// Function metadata attribute `attr` of a property's getter, when the getter is a `def` or `lambda`.
fn getter_attr(fget: &Value, attr: &str, vm: &VM<'_>) -> Option<Value> {
    def_function(fget, vm).and_then(|(func_id, globals)| function::metadata_attr(func_id, globals, attr, vm))
}

/// Store the name passed to property.__set_name__; CPython permits non-string values too.
pub(crate) fn set_name(id: HeapId, name: &Value, vm: &mut VM<'_>) -> RunResult<()> {
    let HeapReadOutput::BuiltinDescriptor(descriptor) = vm.heap.read(id) else {
        return Err(ExcType::type_error("invalid property receiver"));
    };
    let name = name.clone_with_heap(vm.heap);
    let old = if let BuiltinDescriptor::Property { name: current, .. } = descriptor.get_mut(vm.heap) {
        current.replace(name)
    } else {
        name.drop_with(vm);
        return Err(ExcType::type_error("invalid property receiver"));
    };
    old.drop_with(vm);
    Ok(())
}
