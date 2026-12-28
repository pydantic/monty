//! Implementation of the type() builtin function.

use std::mem;

use monty_types::ResourceTracker;

use super::object::builtin_object_init_subclass;
use crate::{
    args::{ArgPosIter, ArgValues, FromArgs, KwargsValues},
    builtins::BuiltinsFunctions,
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapReadOutput},
    heap_data::CellValue,
    intern::StaticStrings,
    types::{
        Class, Dict, List, PyTrait, Tuple, Type, TypeRef, bind_method, builtin_descriptor, class::lookup_type_hook,
        descriptor, type_ref::c3_merge,
    },
    value::Value,
};

/// Implementation of the type() builtin function.
///
/// The 1-arg form returns the type of an object; the 3-arg form
/// `type(name, bases, dict)` dynamically creates a new class, mirroring
/// CPython. Any other positional count is a `TypeError`.
///
/// This hand-rolls `args.into_parts()` rather than using `#[derive(FromArgs)]`
/// because the "exactly 1 *or* 3 positionals, same name" overload isn't
/// expressible by any of the binder families — CPython special-cases `type`'s
/// argument parsing in `type_new`/`type_init` for the same reason.
pub fn builtin_type(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let (mut pos, kwargs) = args.into_parts();
    if pos.len() == 1 {
        let value = pos.next().expect("length checked");
        if kwargs.is_empty() {
            Ok(CallResult::Value(type_of(vm, value)))
        } else {
            value.drop_with(vm);
            kwargs.drop_with(vm);
            Err(ExcType::type_error_no_kwargs("type"))
        }
    } else if pos.len() == 3 {
        create_class(Type::Type.into(), pos, kwargs, true, vm)
    } else {
        pos.drop_with(vm);
        kwargs.drop_with(vm);
        Err(ExcType::type_error("type() takes 1 or 3 arguments"))
    }
}

/// Call a Python metaclass, looking up its allocator before interpreting the arguments.
pub(crate) fn call_type(id: HeapId, vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let mut pending = DropGuard::new(args, vm);
    let vm = pending.ctx();
    if lookup_type_hook(id, "__new__", vm)?.is_some() {
        let (args, vm) = pending.into_parts();
        call_custom_new(id, args, Some(TypeRef::Class(id)), vm)
    } else {
        let (args, vm) = pending.into_parts();
        let (pos, kwargs) = args.into_parts();
        create_class(TypeRef::Class(id), pos, kwargs, true, vm)
    }
}

/// A custom allocator receives the original arguments, including a non-dict prepared mapping.
fn call_custom_new(id: HeapId, args: ArgValues, caller: Option<TypeRef>, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let (pos, kwargs) = descriptor::pack_args(args, vm)?;
    vm.call_frozen_exact(
        FrozenFunction::MetaclassNew,
        [
            TypeRef::Class(id).to_value(vm.heap),
            pos,
            kwargs,
            caller.map_or(Value::None, |ty| ty.to_value(vm.heap)),
            Value::from(FrozenFunctions::FinishMetaclassNew),
        ],
    )
}

pub(crate) const METACLASS_NEW_SOURCE: &str = r"
def _new(meta, args, kwargs, caller, finish):
    cls = meta.__new__(meta, *args, **kwargs)
    if caller is not None:
        finish(caller, cls, args, kwargs)
    return cls
";

#[derive(FromArgs)]
#[from_args(name = "type.__call__", style = unpack)]
struct MetaclassInitArgs {
    #[from_args(pos_only)]
    caller: Value,
    #[from_args(pos_only)]
    result: Value,
    #[from_args(pos_only)]
    args: Value,
    #[from_args(pos_only)]
    kwargs: Value,
}

/// `type.__call__` initializes a result only when it is an instance of the called metaclass.
pub(crate) fn finish_metaclass_new(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let MetaclassInitArgs {
        caller,
        result,
        args,
        kwargs,
    } = MetaclassInitArgs::from_args(args, vm)?;
    defer_drop!(caller, vm);
    defer_drop!(result, vm);
    defer_drop!(args, vm);
    defer_drop!(kwargs, vm);
    let caller = TypeRef::from_value(caller, vm.heap).ok_or_else(|| RunError::internal("expected metaclass"))?;
    let actual = result.py_class(vm);
    if actual.try_is_subclass_of(caller, vm.heap, || vm.heap.tracker().check_time())? {
        if let TypeRef::Class(id) = actual {
            reject_metaclass_hooks(id, &["__init__"], vm)?;
        }
        let count = args
            .get_as::<Tuple>(vm.heap)
            .ok_or_else(|| RunError::internal("expected positional arguments"))?
            .as_slice()
            .len();
        let kwargs = kwargs
            .get_as::<Dict>(vm.heap)
            .ok_or_else(|| RunError::internal("expected keyword arguments"))?;
        match count {
            1 if !kwargs.is_empty() => return Err(ExcType::type_error_no_kwargs("type.__init__")),
            1 | 3 => {}
            _ => return Err(ExcType::type_error("type.__init__() takes 1 or 3 arguments")),
        }
    }
    Ok(Value::None)
}

/// Explicit `type.__new__` uses the native allocator even when the metaclass overrides it.
pub(crate) fn builtin_type_new(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let (mut args, kwargs) = args.into_parts();
    let cls = args.next();
    defer_drop!(cls, vm);
    let mut pending = DropGuard::new((args, kwargs), vm);
    let vm = pending.ctx();
    let cls = cls
        .as_ref()
        .ok_or_else(|| ExcType::type_error("type.__new__(): not enough arguments"))?;
    let meta = TypeRef::from_value(cls, vm.heap).ok_or_else(|| {
        ExcType::type_error(format!(
            "type.__new__(X): X is not a type object ({})",
            cls.py_type_name(vm)
        ))
    })?;
    if !meta.is_metaclass(vm.heap) {
        let name = meta.dunder_name(vm.heap, vm.interns);
        return Err(ExcType::type_error(format!(
            "type.__new__({name}): {name} is not a subtype of type"
        )));
    }
    let ((args, kwargs), vm) = pending.into_parts();
    create_class(meta, args, kwargs, false, vm)
}

/// The 1-arg `type(obj)` form.
fn type_of(vm: &mut VM<'_>, value: Value) -> Value {
    defer_drop!(value, vm);
    type_of_ref(vm, value)
}

/// The type of a borrowed value.
///
/// For an instance of a class the type *is* the class object, so `type(x) is
/// Foo` holds via reference identity; a host class instance returns the
/// `HostClassType` entry it owns. Borrowing rather than consuming so callers
/// that only need the type of a value they still own (e.g.
/// `functools.lru_cache(typed=True)` keying) don't have to clone it first.
pub(crate) fn type_of_ref(vm: &mut VM<'_>, value: &Value) -> Value {
    value.py_class(vm).to_value(vm.heap)
}

/// The 3-arg `type(name, bases, dict)` form: dynamically creates a class,
/// and also what a `class` statement calls once its body has run.
///
/// Follows CPython's validation order (name, then bases, then dict) and
/// message wording, except that non-string namespace keys raise a `TypeError`
/// where CPython merely warns. The namespace dict is *copied* into the class,
/// minus the `__classcell__` a body referencing `__class__` passes, which is filled
/// with the new class instead. A `__doc__ = None` entry is synthesized when
/// the dict omits it, `__module__` from the caller's `__name__` global
/// (defaulting to `'__main__'`), and `__hash__ = None` when it defines `__eq__`
/// without `__hash__`, as CPython's `type_new` does. Keyword arguments go to
/// the parent's `__init_subclass__`.
fn create_class(
    initial_metaclass: TypeRef,
    mut args: ArgPosIter,
    kwargs: KwargsValues,
    initialize: bool,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    let count = args.len();
    if count != 3 {
        args.drop_with(vm);
        kwargs.drop_with(vm);
        return Err(ExcType::type_error(format!(
            "type.__new__() takes exactly 3 arguments ({count} given)"
        )));
    }
    let name = args.next().expect("length checked");
    let bases = args.next().expect("length checked");
    let namespace = args.next().expect("length checked");
    defer_drop!(name, vm);
    defer_drop!(bases, vm);
    defer_drop!(namespace, vm);
    defer_drop_mut!(kwargs, vm);

    let Some(class_name) = name.as_str(vm) else {
        let got = name.py_type(vm).cpython_arg_name(vm.heap, vm.interns);
        return Err(ExcType::type_error_bad_arg_pos("type.__new__", 1, "str", got));
    };
    let Some(base_tuple) = bases.get_as::<Tuple>(vm.heap) else {
        let got = bases.py_type(vm).cpython_arg_name(vm.heap, vm.interns);
        return Err(ExcType::type_error_bad_arg_pos("type.__new__", 2, "tuple", got));
    };
    let Some(source) = namespace.get_as::<Dict>(vm.heap) else {
        let got = namespace.py_type(vm).cpython_arg_name(vm.heap, vm.interns);
        return Err(ExcType::type_error_bad_arg_pos(
            "type.__new__",
            3,
            "dict or frozendict",
            got,
        ));
    };
    // A class statement selects its metaclass before the body runs. A direct call like
    // `M(name, bases, namespace)` starts with `M`, and a base can supply a more-derived metaclass.
    let metaclass = select_metaclass(initial_metaclass, base_tuple, vm)?;
    if let TypeRef::Class(id) = metaclass {
        if metaclass != initial_metaclass && lookup_type_hook(id, "__new__", vm)?.is_some() {
            let args = ArgValues::from_parts(
                vec![
                    name.clone_with_heap(vm.heap),
                    bases.clone_with_heap(vm.heap),
                    namespace.clone_with_heap(vm.heap),
                ],
                mem::replace(kwargs, KwargsValues::Empty),
            );
            return call_custom_new(id, args, initialize.then_some(initial_metaclass), vm);
        }
        if initialize {
            reject_metaclass_hooks(id, &["__init__", "mro"], vm)?;
        } else {
            reject_metaclass_hooks(id, &["mro"], vm)?;
        }
    }
    let bases = class_bases(base_tuple, vm)?;
    let mro = linearize(&bases, vm)?;

    // Monty divergence: CPython only emits a `RuntimeWarning` for non-string
    // namespace keys; Monty has no warnings machinery, so silently accepting
    // them would hide the mistake — raise instead. Validated before cloning
    // any pairs so the error path has nothing to clean up.
    if let Some((bad_key, _)) = source.iter().find(|(k, _)| !k.is_str(vm.heap)) {
        let key_type = bad_key.py_type_heap(vm.heap).name(vm.heap, vm.interns);
        return Err(ExcType::type_error(format!(
            "non-string key ({key_type}) in the namespace of class '{class_name}'"
        )));
    }
    let class_cell = match source.get_by_str("__classcell__", vm.heap, vm.interns) {
        Some(Value::Ref(id)) if matches!(vm.heap.get(*id), HeapData::Cell(_)) => Some(*id),
        Some(bad) => {
            let bad_type = bad.py_type_name_heap(vm.heap, vm.interns);
            return Err(ExcType::type_error(format!(
                "__classcell__ must be a nonlocal cell, not <class '{bad_type}'>"
            )));
        }
        None => None,
    };
    if let Some(qualname) = source.get_by_str("__qualname__", vm.heap, vm.interns)
        && !qualname.is_str(vm.heap)
    {
        let bad_type = qualname.py_type_name_heap(vm.heap, vm.interns);
        return Err(ExcType::type_error(format!(
            "type __qualname__ must be a str, not {bad_type}"
        )));
    }

    // Copy the namespace (CPython semantics: the class owns an independent
    // dict). `clone_with_heap` takes `&Heap`, so the pairs can be cloned
    // while `source` still borrows the heap immutably.
    let mut pairs = Vec::with_capacity(source.len() + 3); // Room for __doc__, __module__ and __hash__.
    let mut class_getitem = None;
    for (key, value) in source {
        match key.as_str(vm) {
            Some("__classcell__") => continue,
            Some("__class_getitem__") if builtin_descriptor::def_function(value, vm).is_some() => {
                class_getitem = Some(pairs.len());
            }
            _ => {}
        }
        pairs.push((key.clone_with_heap(vm.heap), value.clone_with_heap(vm.heap)));
    }
    if source.get_by_str("__doc__", vm.heap, vm.interns).is_none() {
        pairs.push((
            Value::InternString(vm.interns.intern_static(StaticStrings::DunderDoc)),
            Value::None,
        ));
    }
    if source.get_by_str("__module__", vm.heap, vm.interns).is_none() {
        pairs.push((
            Value::InternString(vm.interns.intern_static(StaticStrings::DunderModule)),
            vm.caller_module_name(),
        ));
    }
    if source.get_by_str("__eq__", vm.heap, vm.interns).is_some()
        && source.get_by_str("__hash__", vm.heap, vm.interns).is_none()
    {
        pairs.push((
            Value::InternString(vm.interns.intern_static(StaticStrings::DunderHash)),
            Value::None,
        ));
    }
    // Allocate the implicit classmethod once the source namespace borrow ends.
    if let Some(index) = class_getitem {
        let function = mem::replace(&mut pairs[index].1, Value::None);
        let method = builtin_descriptor::classmethod(function, vm);
        mem::replace(&mut pairs[index].1, method).drop_with(vm);
    }
    let namespace_dict = Dict::from_pairs(pairs, vm)?;

    let class_name = name.clone_either_str(vm.heap).expect("class name was validated");
    let owned_bases = bases.iter().map(|base| base.to_owned_ref(vm.heap)).collect();
    let metaclass_id = match metaclass {
        TypeRef::Class(id) => {
            vm.heap.inc_ref(id);
            Some(id)
        }
        // Native `type` is the default and needs no heap reference.
        TypeRef::Native(_) => None,
    };
    let class = Class::with_bases(
        class_name,
        namespace_dict,
        metaclass_id,
        owned_bases,
        mro.into(),
        vm.heap,
    );
    let class_value = Value::allocate(class, vm.heap);

    if let Some(cell_id) = class_cell {
        let HeapReadOutput::Cell(cell) = vm.heap.read(cell_id) else {
            unreachable!("__classcell__ was checked to be a cell")
        };
        let new_value = class_value.clone_with_heap(vm.heap);
        let previous = mem::replace(&mut cell.get_mut(vm.heap).0, new_value);
        previous.drop_with(vm);
    }

    let kwargs = mem::replace(kwargs, KwargsValues::Empty);
    descriptor::finish_class(class_value, kwargs, vm)
}

/// Selects a metaclass by nominal subtyping. Duplicate bases and C3 conflicts belong to allocation, after the body.
///
/// [Python's metaclass selection rules](https://docs.python.org/3.14/reference/datamodel.html#determining-the-appropriate-metaclass)
fn select_metaclass(mut metaclass: TypeRef, bases: &Tuple, vm: &VM<'_>) -> RunResult<TypeRef> {
    let tracker = vm.heap.tracker();
    let mut ancestors_visited = 0usize;
    // Share the polling count across both MROs and all bases so short MRO scans accumulate.
    let mut poll_mro = || {
        let index = ancestors_visited;
        ancestors_visited = ancestors_visited.wrapping_add(1);
        tracker.check_time_every(index)
    };
    for (index, base) in bases.as_slice().iter().enumerate() {
        tracker.check_time_every(index)?;
        let base_metaclass = base.py_class(vm);
        if metaclass.try_is_subclass_of(base_metaclass, vm.heap, &mut poll_mro)? {
            continue;
        }
        if base_metaclass.try_is_subclass_of(metaclass, vm.heap, &mut poll_mro)? {
            metaclass = base_metaclass;
        } else {
            return Err(metaclass_conflict());
        }
    }
    Ok(metaclass)
}

fn metaclass_conflict() -> RunError {
    ExcType::type_error(
        "metaclass conflict: the metaclass of a derived class must be a (non-strict) subclass of the metaclasses of all its bases",
    )
}

/// The names used inside this function are parameters so user globals cannot replace them.
pub(crate) const BUILD_CLASS_SOURCE: &str = r"
def _build(meta, name, bases, kwargs, body, check, get, finish):
    missing = []
    prepare = get(meta, '__prepare__', missing)
    namespace = {} if prepare is missing else check(meta, prepare(name, bases, **kwargs))
    cell = body(namespace)
    cls = meta(name, bases, namespace, **kwargs)
    if cell is not None:
        finish(cell, cls, name)
    return cls
";

#[derive(FromArgs)]
#[from_args(name = "__build_class__")]
struct BuildClassArgs {
    #[from_args(pos_only)]
    body: Value,
    #[from_args(pos_only)]
    name: Value,
    #[from_args(pos_only)]
    bases: Value,
    #[from_args(pos_only)]
    candidate: Value,
    #[from_args(varkwargs)]
    kwargs: KwargsValues,
}

pub(crate) fn build_class(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let BuildClassArgs {
        body,
        name,
        bases,
        candidate,
        kwargs,
    } = BuildClassArgs::from_args(args, vm)?;
    defer_drop!(candidate, vm);
    let mut pending = DropGuard::new([body, name, bases], vm);
    let ([_, _, bases], vm) = pending.as_parts_mut();
    let kwargs = Dict::allocate_from_pairs(kwargs.into_iter().collect(), vm)?;
    let mut guarded = DropGuard::new(kwargs, vm);
    let (_, vm) = guarded.as_parts();
    let meta = selected_metaclass(candidate, bases, vm)?.to_value(vm.heap);
    let (kwargs, _) = guarded.into_parts();
    let ([body, name, bases], vm) = pending.into_parts();
    vm.call_frozen_exact(
        FrozenFunction::BuildClass,
        [
            meta,
            name,
            bases,
            kwargs,
            body,
            Value::from(FrozenFunctions::ClassNamespace),
            Value::from(BuiltinsFunctions::Getattr),
            Value::from(FrozenFunctions::CheckClassCell),
        ],
    )
}

pub(crate) fn class_namespace(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (meta, namespace) = args.get_two_args("__prepare__", vm.heap)?;
    defer_drop!(meta, vm);
    let mut guard = DropGuard::new(namespace, vm);
    let (namespace, vm) = guard.as_parts();
    let mapping = match namespace.py_type(vm) {
        TypeRef::Class(id) => {
            let HeapData::Class(class) = vm.heap.get(id) else {
                unreachable!("class type refers to a Class")
            };
            class
                .try_lookup("__getitem__", vm.heap, vm.interns, |i| {
                    vm.heap.tracker().check_time_every(i)
                })?
                .is_some()
        }
        TypeRef::Native(ty) => matches!(
            ty,
            Type::Dict
                | Type::List
                | Type::Tuple
                | Type::Str
                | Type::Bytes
                | Type::Range
                | Type::NamedTuple
                | Type::DefaultDict
                | Type::Counter
                | Type::DecimalSignalDict
                | Type::GenericAlias
                | Type::Union
                | Type::ReMatch
        ),
    };
    if mapping {
        Ok(guard.into_parts().0)
    } else {
        let name = TypeRef::from_value(meta, vm.heap).map(|ty| ty.dunder_name(vm.heap, vm.interns));
        let got = namespace.py_type_name(vm);
        Err(ExcType::type_error(format!(
            "{}.__prepare__() must return a mapping, not {got}",
            name.as_deref().unwrap_or("<metaclass>")
        )))
    }
}

#[derive(FromArgs)]
#[from_args(name = "__build_class__", style = unpack)]
struct ClassCellArgs {
    #[from_args(pos_only)]
    cell: Value,
    #[from_args(pos_only)]
    cls: Value,
    #[from_args(pos_only)]
    name: Value,
}

/// The metaclass may have discarded the original cell or passed it to a second allocator.
pub(crate) fn check_class_cell(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let ClassCellArgs { cell, cls, name } = ClassCellArgs::from_args(args, vm)?;
    defer_drop!(cell, vm);
    defer_drop!(cls, vm);
    defer_drop!(name, vm);
    let Some(actual) = TypeRef::from_value(cls, vm.heap) else {
        return Ok(Value::None);
    };
    let Some(cell) = cell.get_as::<CellValue>(vm.heap) else {
        return Err(RunError::internal("class body returned an invalid cell"));
    };
    if TypeRef::from_value(&cell.0, vm.heap) == Some(actual) {
        return Ok(Value::None);
    }
    let stored = cell.0.clone_with_heap(vm.heap);
    defer_drop!(stored, vm);
    let cls = cls.py_repr_string(vm)?;
    let name = name.py_repr_string(vm)?;
    if matches!(stored, Value::Undefined) {
        Err(SimpleException::new_msg(
            ExcType::RuntimeError,
            format!("__class__ not set defining {name} as {cls}. Was __classcell__ propagated to type.__new__?"),
        )
        .into())
    } else {
        let stored = stored.py_repr_string(vm)?;
        Err(ExcType::type_error(format!(
            "__class__ set to {stored} defining {name} as {cls}"
        )))
    }
}

/// Older class-body bytecode builds its own dict after selection.
pub(crate) fn prepare_metaclass(initial_metaclass: &Value, bases: &Value, vm: &VM<'_>) -> RunResult<Value> {
    let metaclass = selected_metaclass(initial_metaclass, bases, vm)?;
    if let TypeRef::Class(metaclass_id) = metaclass {
        // Ordinary attribute lookup for `M.__prepare__` can find the hook on `M` or `type(M)`.
        reject_metaclass_hooks(metaclass_id, &["__prepare__"], vm)?;
        if let HeapData::Class(metaclass) = vm.heap.get(metaclass_id)
            && let TypeRef::Class(metaclass_type_id) = metaclass.metaclass()
        {
            reject_metaclass_hooks(metaclass_type_id, &["__prepare__"], vm)?;
        }
    }
    Ok(metaclass.to_value(vm.heap))
}

fn selected_metaclass(initial_metaclass: &Value, bases: &Value, vm: &VM<'_>) -> RunResult<TypeRef> {
    let Some(initial_metaclass) = TypeRef::from_value(initial_metaclass, vm.heap).filter(|ty| ty.is_metaclass(vm.heap))
    else {
        return Err(ExcType::not_implemented("Monty requires a metaclass derived from type").into());
    };
    let bases = bases
        .get_as::<Tuple>(vm.heap)
        .ok_or_else(|| ExcType::type_error("class bases must be a tuple"))?;
    select_metaclass(initial_metaclass, bases, vm)
}

/// Rejects unsupported overrides in the given metaclass's Python MRO.
fn reject_metaclass_hooks(metaclass_id: HeapId, names: &[&str], vm: &VM<'_>) -> RunResult<()> {
    for name in names {
        if lookup_type_hook(metaclass_id, name, vm)?.is_some() {
            return Err(ExcType::not_implemented(format!("custom metaclass {name} is not supported")).into());
        }
    }
    Ok(())
}

/// Validates the `bases` tuple of a new class, returning the bases it names.
///
/// Monty classes can derive from Python classes, native exception types, `object`, and `type`.
/// Other native types CPython lets a class subclass are rejected (see `limitations/classes.md`).
fn class_bases(bases: &Tuple, vm: &VM<'_>) -> RunResult<Vec<TypeRef>> {
    let mut out: Vec<TypeRef> = Vec::with_capacity(bases.as_slice().len());
    let mut seen_family: Option<Type> = None;
    let mut seen_layout_group: Option<Type> = None;
    for (index, base) in bases.as_slice().iter().enumerate() {
        vm.heap.tracker().check_time_every(index)?;
        let Some(base) = TypeRef::from_value(base, vm.heap) else {
            return Err(metaclass_conflict());
        };
        let name = base.dunder_name(vm.heap, vm.interns);
        match base {
            TypeRef::Native(Type::Type) => {}
            TypeRef::Native(ty) if !ty.def().basetype => {
                return Err(ExcType::type_error(format!(
                    "type '{}' is not an acceptable base type",
                    ty.name()
                )));
            }
            TypeRef::Native(ty) if ty.has_subclass_allocator() => {}
            TypeRef::Class(id) if matches!(vm.heap.get(id), HeapData::Class(_)) => {}
            _ => {
                return Err(ExcType::type_error(format!(
                    "Monty does not support subclassing '{name}'"
                )));
            }
        }
        if out.contains(&base) {
            return Err(ExcType::type_error(format!("duplicate base class {name}")));
        }
        let native = base.native_base(vm.heap);
        if native != Type::Object {
            let family = if native.exc_type().is_some() {
                Type::BaseException
            } else {
                native
            };
            if let Some(prev) = seen_family {
                if prev != family {
                    return Err(ExcType::type_error("multiple bases have instance lay-out conflict"));
                }
            } else {
                seen_family = Some(family);
            }
            if family == Type::BaseException
                && let Some(group) = base_layout_group(base, vm.heap, vm.heap.tracker())?
            {
                if let Some(existing) = seen_layout_group {
                    if existing != group {
                        return Err(ExcType::type_error("multiple bases have instance lay-out conflict"));
                    }
                } else {
                    seen_layout_group = Some(group);
                }
            }
        }
        out.push(base);
    }
    Ok(out)
}

/// The layout group a base brings, found from its MRO so indirect bases count
/// (`class A(OSError)`, `class B(SyntaxError)`, `class X(A, B)` conflicts).
fn base_layout_group(base: TypeRef, heap: &Heap, tracker: &ResourceTracker) -> RunResult<Option<Type>> {
    for (index, ty) in base.mro(heap).enumerate() {
        tracker.check_time_every(index)?;
        if let Some(group) = ty.native().and_then(exception_layout_group) {
            return Ok(Some(group));
        }
    }
    Ok(None)
}

/// The CPython instance layout an exception type adds beyond `BaseException`'s,
/// or `None` if it adds none. Two bases with different `Some` groups cannot be combined.
fn exception_layout_group(ty: Type) -> Option<Type> {
    match ty {
        Type::OSError
        | Type::BlockingIOError
        | Type::FileExistsError
        | Type::FileNotFoundError
        | Type::IsADirectoryError
        | Type::NotADirectoryError
        | Type::PermissionError
        | Type::TimeoutError
        | Type::UnsupportedOperation => Some(Type::OSError),
        Type::AttributeError | Type::FrozenInstanceError => Some(Type::AttributeError),
        Type::ImportError | Type::ModuleNotFoundError => Some(Type::ImportError),
        Type::NameError | Type::UnboundLocalError => Some(Type::NameError),
        Type::StopIteration
        | Type::SyntaxError
        | Type::SystemExit
        | Type::UnicodeDecodeError
        | Type::UnicodeEncodeError => Some(ty),
        _ => None,
    }
}

/// The C3 linearisation of a new class's ancestors, after the class itself.
fn linearize(bases: &[TypeRef], vm: &VM<'_>) -> RunResult<Vec<TypeRef>> {
    if bases.is_empty() {
        return Ok(vec![TypeRef::Native(Type::Object)]);
    }
    let mut sequences: Vec<Vec<TypeRef>> = bases.iter().map(|base| base.mro(vm.heap).collect()).collect();
    sequences.push(bases.to_vec());
    c3_merge(sequences, vm.heap.tracker())?.map_err(|pending| {
        let names: Vec<String> = pending
            .iter()
            .map(|ty| ty.dunder_name(vm.heap, vm.interns).into_owned())
            .collect();
        ExcType::type_error(format!(
            "Cannot create a consistent method resolution order (MRO) for bases {}",
            names.join(", ")
        ))
    })
}

/// Runs the first `__init_subclass__` among the new class's ancestors, as
/// CPython's `super(cls, cls).__init_subclass__(**kwargs)`: a user hook
/// receives the class first, `object`'s rejects any keyword argument.
pub(crate) fn run_init_subclass(class_id: HeapId, kwargs: KwargsValues, vm: &mut VM<'_>) -> RunResult<()> {
    let HeapData::Class(class) = vm.heap.get(class_id) else {
        unreachable!("run_init_subclass takes a class")
    };
    let hook = class.ancestors().iter().find_map(|ancestor| match ancestor {
        TypeRef::Class(id) => match vm.heap.get(*id) {
            HeapData::Class(base) => base.namespace().get_by_str("__init_subclass__", vm.heap, vm.interns),
            _ => None,
        },
        TypeRef::Native(_) => None,
    });
    let Some(hook) = hook.map(|v| v.clone_with_heap(vm.heap)) else {
        vm.heap.inc_ref(class_id);
        let args = ArgValues::from_parts(vec![Value::Ref(class_id)], kwargs);
        // drop-lint: ignore drop value::Value — The builtin only returns Value::None on success.
        return builtin_object_init_subclass(vm, args).map(|_| ());
    };
    defer_drop!(hook, vm);
    let mut guard = DropGuard::new(kwargs, vm);
    let (_, vm) = guard.as_parts_mut();
    let callable = if descriptor::has_get(hook, vm) {
        descriptor::get(hook, None, class_id, vm)?.require_synchronous(vm)?
    } else {
        bind_method(hook, class_id, vm)
    };
    let (kwargs, vm) = guard.into_parts();
    defer_drop!(callable, vm);
    let result = vm.evaluate_function(callable, ArgValues::from_parts(Vec::new(), kwargs))?;
    result.drop_with(vm);
    Ok(())
}

/// Arguments of `type.mro(cls, /)`.
#[derive(FromArgs)]
#[from_args(name = "type.mro")]
struct TypeMroArgs {
    #[from_args(pos_only, default)]
    cls: Option<Value>,
    #[from_args(varargs)]
    extra: Vec<Value>,
}

/// `type.mro(cls)`: the class's method resolution order, as a fresh list.
pub(crate) fn builtin_type_mro(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    // CPython's `METH_NOARGS` wording comes before any arity check.
    let args = args.reject_kwargs("type.mro", vm.heap)?;
    let TypeMroArgs { cls, extra } = TypeMroArgs::from_args(args, vm)?;
    let given = extra.len();
    extra.drop_with(vm);
    let Some(cls) = cls else {
        return Err(ExcType::type_error("unbound method type.mro() needs an argument"));
    };
    defer_drop!(cls, vm);
    let Some(ty) = TypeRef::from_value(cls, vm.heap) else {
        let got = cls.py_type_name(vm);
        return Err(ExcType::type_error(format!(
            "descriptor 'mro' for 'type' objects doesn't apply to a '{got}' object"
        )));
    };
    if given > 0 {
        let name = ty.dunder_name(vm.heap, vm.interns);
        return Err(ExcType::type_error(format!(
            "{name}.mro() takes no arguments ({given} given)"
        )));
    }
    let items: Vec<Value> = ty.mro(vm.heap).map(|ty| ty.to_value(vm.heap)).collect();
    Ok(List::allocate(items, vm.heap))
}
