//! `BaseException.__new__` and `BaseException.__init__`.

use std::mem;

use monty_macros::pyattrs;

use crate::{
    args::{ArgValues, KwargsValues},
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, ExceptionArgs, PyException, RunResult},
    heap::{DropWithContext, HeapData, HeapId, HeapObjectRead, HeapReadOutput},
    py_attrs::PyAttrs,
    types::{OwnedTypeRef, Type, TypeRef},
    value::Value,
};

/// Attributes inherited from BaseException by exception classes.
pub(crate) struct PyBaseExceptionImpl;

#[pyattrs]
impl<'h> PyAttrs<'h> for PyBaseExceptionImpl {
    type Receiver = HeapObjectRead<'h, PyException>;

    #[pyvalue(DunderNew)]
    fn __new__(_vm: &mut VM<'_>) -> Value {
        Value::Builtin(Builtins::Function(BuiltinsFunctions::BaseExceptionNew))
    }

    #[pymethod(DunderInit)]
    fn __init__<'h>(exc: &HeapObjectRead<'h, PyException>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (pos_vec, kwargs) = args.into_vec_parts();
        init_exception_instance(exc.id(), pos_vec, kwargs, vm)?;
        Ok(Value::None)
    }

    #[pymethod(DunderStr)]
    fn __str__<'h>(exc: &HeapObjectRead<'h, PyException>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("__str__", vm.heap)?;
        exc.base_str_value(vm)
    }

    #[pymethod(DunderRepr)]
    fn __repr__<'h>(exc: &HeapObjectRead<'h, PyException>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("__repr__", vm.heap)?;
        exc.base_repr_value(vm)
    }
}

/// Initializes an exception instance with positional and keyword arguments.
///
/// Matches CPython's per-type `__init__` rules:
/// - Subclasses of `AttributeError` accept keyword arguments `name` and `obj`.
/// - Subclasses of `NameError` accept keyword argument `name`.
/// - Subclasses of `ImportError` accept keyword arguments `name` and `path`.
/// - Subclasses of `StopIteration` populate `value = args[0]` (or `None`).
/// - Subclasses of `SystemExit` populate `code = args[0]` for 1 arg, or the `args` tuple for 2+ args.
/// - Other exception types reject keyword arguments.
pub(crate) fn init_exception_instance(
    heap_id: HeapId,
    args: Vec<Value>,
    kwargs: KwargsValues,
    vm: &mut VM<'_>,
) -> RunResult<()> {
    let (class_ref, type_name) = match vm.heap.get(heap_id) {
        HeapData::Exception(e) => {
            let name = match e.class {
                OwnedTypeRef::Native(ty) => ty.name().to_owned(),
                OwnedTypeRef::Class(id) => match vm.heap.get(id) {
                    HeapData::Class(c) => c.name().as_str(vm.heap, vm.interns).to_owned(),
                    _ => "Exception".to_owned(),
                },
            };
            (e.class.borrow(), name)
        }
        _ => unreachable!(),
    };

    let is_attr_err = class_ref.is_subclass_of(TypeRef::Native(Type::AttributeError), vm.heap);
    let is_name_err = class_ref.is_subclass_of(TypeRef::Native(Type::NameError), vm.heap);
    let is_import_err = class_ref.is_subclass_of(TypeRef::Native(Type::ImportError), vm.heap);
    let is_stop_iter = class_ref.is_subclass_of(TypeRef::Native(Type::StopIteration), vm.heap);
    let is_sys_exit = class_ref.is_subclass_of(TypeRef::Native(Type::SystemExit), vm.heap);

    let mut iter = kwargs.into_iter();
    let mut name_val: Option<Value> = None;
    let mut obj_val: Option<Value> = None;
    let mut path_val: Option<Value> = None;

    while let Some((key, val)) = iter.next() {
        let Some(s) = key.clone_either_str(vm.heap) else {
            key.drop_with(vm);
            val.drop_with(vm);
            iter.drop_with(vm);
            args.drop_with(vm);
            if let Some(n) = name_val {
                n.drop_with(vm);
            }
            if let Some(o) = obj_val {
                o.drop_with(vm);
            }
            if let Some(p) = path_val {
                p.drop_with(vm);
            }
            return Err(ExcType::type_error("keywords must be strings"));
        };
        let key_str = s.as_str(vm.heap, vm.interns).to_owned();
        s.drop_with(vm);
        key.drop_with(vm);

        if (is_attr_err || is_name_err || is_import_err) && key_str == "name" {
            name_val.replace(val).drop_with(vm);
        } else if is_attr_err && key_str == "obj" {
            obj_val.replace(val).drop_with(vm);
        } else if is_import_err && key_str == "path" {
            path_val.replace(val).drop_with(vm);
        } else {
            val.drop_with(vm);
            iter.drop_with(vm);
            args.drop_with(vm);
            name_val.drop_with(vm);
            obj_val.drop_with(vm);
            path_val.drop_with(vm);
            if is_attr_err || is_name_err || is_import_err {
                return Err(ExcType::type_error_unexpected_keyword(&type_name, &key_str));
            }
            return Err(ExcType::type_error_no_kwargs(&type_name));
        }
    }
    iter.drop_with(vm);

    let new_args = match ExceptionArgs::from_values(args, vm) {
        Ok(new_args) => new_args,
        Err(err) => {
            name_val.drop_with(vm);
            obj_val.drop_with(vm);
            path_val.drop_with(vm);
            return Err(err);
        }
    };
    let mut attrs_to_set: Vec<(&str, Value)> = Vec::new();
    if is_attr_err {
        attrs_to_set.push(("name", name_val.take().unwrap_or(Value::None)));
        attrs_to_set.push(("obj", obj_val.take().unwrap_or(Value::None)));
    } else if is_name_err {
        attrs_to_set.push(("name", name_val.take().unwrap_or(Value::None)));
    } else if is_import_err {
        attrs_to_set.push(("name", name_val.take().unwrap_or(Value::None)));
        attrs_to_set.push(("path", path_val.take().unwrap_or(Value::None)));
    }
    name_val.drop_with(vm);
    obj_val.drop_with(vm);
    path_val.drop_with(vm);
    if is_stop_iter {
        let first = match &new_args {
            ExceptionArgs::OneValue(v) => Some(v.clone_with_heap(vm.heap)),
            ExceptionArgs::Tuple(id) => match vm.heap.get(*id) {
                HeapData::Tuple(t) => t.as_slice().first().map(|v| v.clone_with_heap(vm.heap)),
                _ => None,
            },
            _ => None,
        };
        attrs_to_set.push(("value", first.unwrap_or(Value::None)));
    } else if is_sys_exit {
        let code = match &new_args {
            ExceptionArgs::Empty => None,
            ExceptionArgs::OneValue(v) => Some(v.clone_with_heap(vm.heap)),
            ExceptionArgs::OneStr(s) => Some(Value::from_str(s.as_str(), vm.heap)),
            ExceptionArgs::Tuple(id) => {
                vm.heap.inc_ref(*id);
                Some(Value::Ref(*id))
            }
        };
        if let Some(v) = code {
            attrs_to_set.push(("code", v));
        } else {
            let has_code = match vm.heap.read(heap_id) {
                HeapReadOutput::Exception(exc) => exc
                    .get(vm.heap)
                    .attrs
                    .as_ref()
                    .is_some_and(|a| a.get_by_str("code", vm.heap, vm.interns).is_some()),
                _ => false,
            };
            if !has_code {
                attrs_to_set.push(("code", Value::None));
            }
        }
    }

    while !attrs_to_set.is_empty() {
        let (attr_name, val) = attrs_to_set.remove(0);
        let key = Value::from_str(attr_name, vm.heap);
        let mut dict = match vm.heap.read(heap_id) {
            HeapReadOutput::Exception(exc) => exc.get_mut(vm.heap).attrs.take().unwrap_or_default(),
            _ => unreachable!(),
        };
        let set_result = dict.set(key, val, vm);
        match vm.heap.read(heap_id) {
            HeapReadOutput::Exception(exc) => {
                let prev = exc.get_mut(vm.heap).attrs.replace(dict);
                prev.drop_with(vm);
            }
            _ => unreachable!(),
        }
        match set_result {
            Ok(Some(old)) => old.drop_with(vm),
            Ok(None) => {}
            Err(err) => {
                for (_, v) in attrs_to_set {
                    v.drop_with(vm);
                }
                new_args.drop_with(vm);
                return Err(err);
            }
        }
    }

    let old_args = match vm.heap.read(heap_id) {
        HeapReadOutput::Exception(exc) => mem::replace(&mut exc.get_mut(vm.heap).args, new_args),
        _ => unreachable!(),
    };
    old_args.drop_with(vm);

    Ok(())
    // drop-lint: ignore 3 drop std::option::Option<value::Value> -- consumed via take() and dropped above
}

/// `BaseException.__new__(cls, /, *args, **kwargs)`
pub(crate) fn builtin_base_exception_new(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (mut pos_vec, kwargs) = args.into_vec_parts();
    kwargs.drop_with(vm);

    if pos_vec.is_empty() {
        return Err(ExcType::type_error_base_exception_new_not_enough_args());
    }
    let cls = pos_vec.remove(0);
    defer_drop!(cls, vm);

    let Some(type_ref) = TypeRef::from_value(cls, vm.heap) else {
        let actual = cls.py_type_name(vm).into_owned();
        pos_vec.drop_with(vm);
        return Err(ExcType::type_error_base_exception_new_not_type(&actual));
    };

    let is_subclass = type_ref
        .mro(vm.heap)
        .any(|base| matches!(base, TypeRef::Native(Type::BaseException)));

    if !is_subclass {
        let name = type_ref.name(vm.heap, vm.interns).into_owned();
        pos_vec.drop_with(vm);
        return Err(ExcType::type_error_base_exception_new_not_subtype(&name));
    }

    let exc_type = type_ref
        .mro(vm.heap)
        .find_map(|t| match t {
            TypeRef::Native(ty) => ty.exc_type(),
            TypeRef::Class(_) => None,
        })
        .unwrap_or(ExcType::BaseException);

    let exc_args = ExceptionArgs::from_values(pos_vec, vm)?;
    let exc = PyException::from_parts(type_ref.to_owned_ref(vm.heap), exc_type, exc_args);
    let heap_id = vm.heap.allocate(HeapData::Exception(Box::new(exc)));
    Ok(Value::Ref(heap_id))
}

/// `BaseException.__init__(self, /, *args, **kwargs)`
pub(crate) fn builtin_base_exception_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (mut pos_vec, kwargs) = args.into_vec_parts();

    if pos_vec.is_empty() {
        kwargs.drop_with(vm);
        return Err(ExcType::type_error_descriptor_needs_arg("__init__", "BaseException"));
    }
    let instance = pos_vec.remove(0);
    defer_drop!(instance, vm);

    let heap_id = match *instance {
        Value::Ref(id) if matches!(vm.heap.get(id), HeapData::Exception(_)) => id,
        _ => {
            pos_vec.drop_with(vm);
            kwargs.drop_with(vm);
            let actual = instance.py_type_name(vm).into_owned();
            return Err(ExcType::type_error_descriptor_requires(
                "__init__",
                "BaseException",
                &actual,
            ));
        }
    };

    init_exception_instance(heap_id, pos_vec, kwargs, vm)?;
    Ok(Value::None)
}
