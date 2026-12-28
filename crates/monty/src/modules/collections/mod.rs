//! Implementation of the `collections` module.
//!
//! The module surface (the factories and their argument handling) lives here;
//! the runtime behaviour of the two dict-backed types lives in the [`counter`]
//! and [`defaultdict`] submodules, keeping it out of `types/dict.rs`.
//!
//! Monty exposes only the subset of CPython's `collections` that it actually
//! implements — currently `deque` (a type) and the factory functions
//! `namedtuple`, `defaultdict`, and `Counter`. `OrderedDict`, `ChainMap` and
//! the `User*` classes are not (see `limitations/collections.md`).
//!
//! `deque` lives entirely in its runtime type (`crate::types::Deque`).
//! `namedtuple` is a factory: [`namedtuple`] validates its arguments and
//! allocates a [`NamedTupleClass`], the callable class object whose instances
//! are ordinary [`NamedTuple`](crate::types::NamedTuple)s. `defaultdict` and
//! `Counter` reuse the `dict` runtime type: [`defaultdict`] and [`counter`]
//! build a `dict` and tag it via `Dict::make_defaultdict` / `make_counter`
//! rather than introducing a new heap type.

pub(crate) mod counter;
pub(crate) mod defaultdict;

use std::{iter::once, mem};

use ruff_python_stdlib::keyword::is_keyword;

use self::counter::counter_update;
use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    builtins::Builtins,
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::FrozenFunction,
    heap::{DropGuard, DropWithContext},
    intern::StaticStrings,
    types::{
        Dict, Module, NamedTupleClass, PyTrait, Type,
        dict::DictInitArgs,
        iter::collect_owned_iterable,
        str::{StringRepr, str_isidentifier},
    },
    value::{EitherStr, Value},
};

/// Creates the `_collections` module. The vendored `collections/__init__.py` re-exports every name it defines.
///
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::UnderCollections, vm.interns);

    module.set_attr(StaticStrings::Deque, Value::from(Type::Deque), vm);
    module.set_attr(
        StaticStrings::Namedtuple,
        Value::ModuleFunction(super::ModuleFunctions::Collections(CollectionsFunctions::Namedtuple)),
        vm,
    );
    // Exposed as the type objects themselves (like `deque`), not as factory
    // functions, so `type(d) is defaultdict` and `isinstance(c, Counter)` hold.
    module.set_attr(StaticStrings::Defaultdict, Value::from(Type::DefaultDict), vm);
    module.set_attr(StaticStrings::Counter, Value::from(Type::Counter), vm);

    module
}

/// The callable functions exposed by the `collections` module.
#[monty_macros::explicit_discriminants(checksum = 0xdcd1_da27_4c85_d54e)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum CollectionsFunctions {
    Namedtuple = 0,
}

/// Dispatches a `collections` module function call.
pub(super) fn call(vm: &mut VM<'_>, function: CollectionsFunctions, args: ArgValues) -> RunResult<Value> {
    match function {
        CollectionsFunctions::Namedtuple => namedtuple(vm, args),
    }
}

/// Counts each item before advancing the source.
pub(crate) const COUNTER_SOURCE: &str = r"
def __monty_counter(object, extras, counter_type):
    result = counter_type()
    for item in object:
        result.update((item,))
    result.update(extras)
    return result
";

/// The `collections.Counter(iterable_or_mapping=None, /, **kwargs)` constructor.
/// Construction is `Counter().update(...)`: a mapping adds its counts, any
/// other iterable counts occurrences, and keyword arguments add counts.
///
/// Reached via [`Type::call`](crate::types::Type::call) — `collections.Counter`
/// is exposed as the type object, so `type(c) is Counter` holds.
pub(crate) fn counter_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let (mut pos, kwargs) = args.into_parts();
    let total = pos.len();

    // Counter accepts at most one positional (the iterable/mapping).
    if total > 1 {
        pos.drop_with(vm);
        kwargs.drop_with(vm);
        return Err(ExcType::type_error_too_many_positional_range(
            "Counter.__init__",
            1,
            2,
            total + 1,
            0,
        ));
    }

    // Counter() or Counter(None), with optional keyword counts
    let source = match pos.next() {
        None | Some(Value::None) => return counter_init_sync(vm, None, kwargs).map(CallResult::Value),
        Some(source) => source,
    };

    let mut inputs = DropGuard::new((source, kwargs), vm);
    let ((source, kwargs), vm) = inputs.as_parts_mut();

    // Synchronous path
    if let Some(value) = try_counter_init_sync(vm, source, kwargs)? {
        return Ok(CallResult::Value(value));
    }

    // Suspendable path
    // Count each item before advancing the iterator again.
    let extras = Dict::init_sync(vm, None, mem::replace(kwargs, KwargsValues::Empty))?;
    // drop-lint: ignore drop args::KwargsValues -- The discarded field was replaced with KwargsValues::Empty.
    let ((source, _), vm) = inputs.into_parts();
    vm.call_frozen_exact(
        FrozenFunction::Counter,
        [source, extras, Value::Builtin(Builtins::Type(Type::Counter))],
    )
    // drop-lint: ignore 2 drop args::ArgPosIter -- After the arity check, pos.next() exhausts the iterator.
}

/// Runs synchronously in these cases. `Ok(None)` leaves the arguments for the fallback.
///
/// - A dict of counts.
/// - An iterable that needs no Python execution or suspension.
fn try_counter_init_sync(vm: &mut VM<'_>, source: &mut Value, kwargs: &mut KwargsValues) -> RunResult<Option<Value>> {
    if source.py_type(vm).is_sync_iterable() || source.get_as::<Dict>(vm.heap).is_some() {
        let source = mem::replace(source, Value::Undefined);
        let kwargs = mem::replace(kwargs, KwargsValues::Empty);
        return counter_init_sync(vm, Some(source), kwargs).map(Some);
    }
    Ok(None)
}

fn counter_init_sync(vm: &mut VM<'_>, source: Option<Value>, kwargs: KwargsValues) -> RunResult<Value> {
    let mut dict = Dict::new();
    dict.make_counter();
    let mut counter = DropGuard::new(vm.heap.allocate_as(dict), vm);
    let (allocation, vm) = counter.as_parts_mut();
    counter_update(allocation.read(vm.heap), source, kwargs, false, vm)?;
    Ok(counter.into_inner().into_value())
}

/// Preserves the factory while the dict constructor consumes its source.
pub(crate) const DEFAULTDICT_SOURCE: &str = r"
def __monty_defaultdict(object, factory, extras, dict_type, defaultdict_type):
    result = defaultdict_type(factory, dict_type(object))
    if extras:
        result.update(extras)
    return result
";

/// The `collections.defaultdict(default_factory=None, /, *args, **kwargs)`
/// constructor. The first positional argument is the `default_factory` (a
/// callable or `None`); any remaining arguments initialise the dict exactly like
/// `dict(...)`.
///
/// Reached via [`Type::call`](crate::types::Type::call) — `collections.defaultdict`
/// is exposed as the type object, so `type(d) is defaultdict` holds.
pub(crate) fn defaultdict_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let (mut pos, kwargs) = args.into_parts();
    let factory = match pos.next() {
        None | Some(Value::None) => None,
        Some(value) if value.is_callable(vm) => Some(value),
        Some(value) => {
            value.drop_with(vm);
            pos.drop_with(vm);
            kwargs.drop_with(vm);
            return Err(ExcType::defaultdict_factory_not_callable());
        }
    };

    let args = ArgValues::from_parts(pos.collect(), kwargs);
    let mut factory = DropGuard::new(factory, vm);
    let DictInitArgs { source, extras } = DictInitArgs::from_args(args, factory.ctx())?;
    let (factory, vm) = factory.into_parts();

    // defaultdict() with an optional factory and keyword entries
    let Some(source) = source else {
        return defaultdict_init_sync(vm, factory, None, extras).map(CallResult::Value);
    };

    let mut inputs = DropGuard::new(((source, factory), extras), vm);
    let (((source, factory), extras), vm) = inputs.as_parts_mut();

    // Synchronous path
    if let Some(value) = try_defaultdict_init_sync(vm, source, factory, extras)? {
        return Ok(CallResult::Value(value));
    }

    // Suspendable path
    // Build the dict before attaching the factory.
    let extras = Dict::init_sync(vm, None, mem::replace(extras, KwargsValues::Empty))?;
    // drop-lint: ignore drop args::KwargsValues -- The discarded field was replaced with KwargsValues::Empty.
    let (((source, factory), _), vm) = inputs.into_parts();
    vm.call_frozen_exact(
        FrozenFunction::DefaultDict,
        [
            source,
            factory.unwrap_or(Value::None),
            extras,
            Value::Builtin(Builtins::Type(Type::Dict)),
            Value::Builtin(Builtins::Type(Type::DefaultDict)),
        ],
    )
}

/// Runs synchronously for a dict source, attaching the factory after copying.
/// `Ok(None)` leaves the arguments for the fallback.
fn try_defaultdict_init_sync(
    vm: &mut VM<'_>,
    source: &mut Value,
    factory: &mut Option<Value>,
    extras: &mut KwargsValues,
) -> RunResult<Option<Value>> {
    if source.get_as::<Dict>(vm.heap).is_some() {
        let source = mem::replace(source, Value::Undefined);
        let extras = mem::replace(extras, KwargsValues::Empty);
        return defaultdict_init_sync(vm, factory.take(), Some(source), extras).map(Some);
    }
    Ok(None)
}

fn defaultdict_init_sync(
    vm: &mut VM<'_>,
    factory: Option<Value>,
    source: Option<Value>,
    extras: KwargsValues,
) -> RunResult<Value> {
    let mut factory = DropGuard::new(factory, vm);
    let mut dict = Dict::build_sync(factory.ctx(), source, extras)?;
    let (factory, vm) = factory.into_parts();
    dict.make_defaultdict(factory);
    Ok(Value::allocate(dict, vm.heap))
}

/// Arguments for `collections.namedtuple`.
///
/// CPython's `namedtuple` is a pure-Python `def`, so fields stay raw `Value`
/// (`def` binding never type-checks) and coercion happens in the body.
#[derive(FromArgs)]
#[from_args(name = "namedtuple", style = def)]
struct NamedtupleArgs {
    #[from_args(static_string = "Typename")]
    typename: Value,
    #[from_args(static_string = "FieldNames")]
    field_names: Value,
    #[from_args(kw_only, default = Value::Bool(false), static_string = "Rename")]
    rename: Value,
    #[from_args(kw_only, default = Value::None, static_string = "Defaults")]
    defaults: Value,
    #[from_args(kw_only, default = Value::None, static_string = "ModuleKwarg")]
    module: Value,
}

/// The `collections.namedtuple(typename, field_names, *, rename, defaults,
/// module)` factory. Validates the type/field names against CPython's rules
/// and allocates a [`NamedTupleClass`].
///
/// Divergence from CPython: non-string `typename`/`field_names` elements are not
/// `str()`-coerced beyond what the checks below require.
fn namedtuple(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let NamedtupleArgs {
        typename,
        field_names,
        rename,
        defaults,
        module,
    } = NamedtupleArgs::from_args(args, vm)?;
    defer_drop!(typename, vm);
    defer_drop!(field_names, vm);
    defer_drop!(rename, vm);
    defer_drop!(defaults, vm);
    defer_drop!(module, vm);

    // CPython applies `str(typename)` before validating, so any object whose
    // `__str__` yields a valid identifier is accepted. `validate_names` below
    // then rejects the non-identifier cases with CPython's own message.
    let type_name = typename.py_str(vm)?;
    defer_drop!(type_name, vm);

    // CPython tests `if rename:`, so any truthy value enables it — not just `True`.
    let rename = rename.py_bool_sync(vm)?;
    let mut names_guard = DropGuard::new(parse_field_names(field_names, vm)?, vm);
    let (names, vm) = names_guard.as_parts_mut();
    if rename {
        apply_rename(names, vm);
    }
    validate_names(
        type_name.as_str(vm).expect("py_str returns a string"),
        names,
        rename,
        vm,
    )?;

    // Collect defaults (rightmost fields), then validate the count.
    let default_values = collect_defaults(defaults, vm)?;
    if default_values.len() > names.len() {
        default_values.drop_with(vm);
        return Err(ExcType::type_error("Got more default values than field names"));
    }

    // CPython substitutes the calling module's `__name__` for a `None` module, and
    // otherwise stores the argument unvalidated (it need not be a string).
    let module = match module {
        Value::None => Value::InternString(vm.interns.intern_static(StaticStrings::DunderMain)),
        other => other.clone_with_heap(vm.heap),
    };

    let type_name = type_name.clone_either_str(vm.heap).expect("py_str returns a string");
    let (field_names, vm) = names_guard.into_parts();
    let class = NamedTupleClass::new(type_name, field_names, default_values, module);
    Ok(Value::allocate(class, vm.heap))
}

/// Parses field names, retaining existing string identities where possible.
///
/// A single string is split on commas and whitespace (`'x y'`, `'x,y'`,
/// `'x, y'` all yield `['x', 'y']`); any other value is iterated and each
/// element is `str()`-converted, matching CPython's `list(map(str, ...))`.
fn parse_field_names(field_names: &Value, vm: &mut VM<'_>) -> RunResult<Vec<EitherStr>> {
    if let Some(text) = field_names.as_str(vm) {
        Ok(text
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|name| !name.is_empty())
            .map(|name| EitherStr::new(name, vm.heap))
            .collect())
    } else {
        let items = collect_owned_iterable::<Vec<Value>>(field_names.clone_with_heap(vm.heap), vm)?;
        let mut names_guard = DropGuard::new(Vec::with_capacity(items.len()), vm);
        let (names, vm) = names_guard.as_parts_mut();
        // A failing `str()` (a field's `__str__` raising) must release the
        // current item *and* the un-iterated remainder; the guards cover both.
        {
            let iter = items.into_iter();
            defer_drop_mut!(iter, vm);
            for item in iter.by_ref() {
                defer_drop!(item, vm);
                let as_str = item.py_str(vm)?;
                defer_drop!(as_str, vm);
                names.push(as_str.clone_either_str(vm.heap).expect("py_str returns a string"));
            }
        }
        Ok(names_guard.into_inner())
    }
}

/// Collects the `defaults` argument (an iterable, or `None`) into values.
fn collect_defaults(defaults: &Value, vm: &mut VM<'_>) -> RunResult<Vec<Value>> {
    if matches!(defaults, Value::None) {
        Ok(Vec::new())
    } else {
        collect_owned_iterable::<Vec<Value>>(defaults.clone_with_heap(vm.heap), vm)
    }
}

/// Rewrites invalid field names to positional placeholders (`_0`, `_1`, ...),
/// matching CPython's `rename=True` behaviour.
///
/// A name is replaced when it is not a valid identifier, is a keyword, starts
/// with an underscore, or duplicates an earlier name. Duplicate detection uses
/// the original names, so `['x', 'x']` becomes `['x', '_1']`.
fn apply_rename(names: &mut [EitherStr], vm: &mut VM<'_>) {
    let original: Vec<EitherStr> = names.iter().map(|name| name.clone_with_heap(vm.heap)).collect();
    defer_drop!(original, vm);
    for (index, name) in names.iter_mut().enumerate() {
        let text = name.as_str(vm.heap, vm.interns);
        let invalid = !str_isidentifier(text)
            || is_keyword(text)
            || text.starts_with('_')
            || original[..index].iter().any(|s| s.as_str(vm.heap, vm.interns) == text);
        if invalid {
            let replacement = EitherStr::new(format!("_{index}"), vm.heap);
            mem::replace(name, replacement).drop_with(vm);
        }
    }
}

/// Validates the type name and field names against CPython's namedtuple rules,
/// in CPython's order: identifier/keyword checks over `[typename] + fields`
/// first, then the underscore/duplicate checks over the fields.
///
/// When `rename` is true the underscore check is skipped, matching CPython —
/// `rename=True` deliberately produces `_0`, `_1`, ... placeholders.
fn validate_names(type_name: &str, field_names: &[EitherStr], rename: bool, vm: &VM<'_>) -> RunResult<()> {
    for name in once(type_name).chain(field_names.iter().map(|name| name.as_str(vm.heap, vm.interns))) {
        if !str_isidentifier(name) {
            return Err(ExcType::value_error(format!(
                "Type names and field names must be valid identifiers: {}",
                repr_name(name)
            )));
        }
        if is_keyword(name) {
            return Err(ExcType::value_error(format!(
                "Type names and field names cannot be a keyword: {}",
                repr_name(name)
            )));
        }
    }

    let mut seen: Vec<&str> = Vec::with_capacity(field_names.len());
    for name in field_names {
        let name = name.as_str(vm.heap, vm.interns);
        if name.starts_with('_') && !rename {
            return Err(ExcType::value_error(format!(
                "Field names cannot start with an underscore: {}",
                repr_name(name)
            )));
        }
        if seen.contains(&name) {
            return Err(ExcType::value_error(format!(
                "Encountered duplicate field name: {}",
                repr_name(name)
            )));
        }
        seen.push(name);
    }
    Ok(())
}

/// Renders a name as a Python string repr for the `%r` in CPython's namedtuple
/// error messages. Uses the runtime's [`StringRepr`], so a name containing a
/// quote or escape is quoted and escaped like CPython (`a'b` → `"a'b"`) rather
/// than wrapped in bare single quotes (`'a'b'`).
fn repr_name(name: &str) -> StringRepr<'_> {
    StringRepr(name)
}
