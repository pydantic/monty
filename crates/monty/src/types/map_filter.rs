//! Lazy builtin adaptors with native fast paths and suspendable per-item frames.

use std::{fmt::Write, mem};

use serde::{Deserialize, Serialize};

use crate::{
    args::{ArgValues, FromArgs},
    builtins::BuiltinsFunctions,
    bytecode::{CallResult, RunReentryGuard, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    hash::{HashValue, identity_hash},
    heap::{DropGuard, HeapId, HeapItem, HeapObjectRead},
    py_value::PyValue,
    types::{
        LazyHeapSet, List, PyTrait, Tuple, Type, TypeRef,
        itertools::{Enumerate, ItertoolsIter, Zip},
    },
    value::Value,
};

/// Persistent state between `next()` calls; in-flight work belongs to ordinary VM frames.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum MapFilter {
    /// A map owns its callback and a private list of source iterators.
    Map {
        function: Value,
        iterators: Value,
        strict: bool,
    },
    /// A filter owns its predicate (possibly `None`) and source iterator.
    Filter { function: Value, iterator: Value },
}

impl MapFilter {
    /// Acquires native sources directly; user protocols retain their suspendable construction frame.
    pub(crate) fn new_map(
        function: Value,
        iterables: Vec<Value>,
        strict: bool,
        vm: &mut VM<'_>,
    ) -> RunResult<CallResult> {
        Self::new_multi(Some(function), iterables, strict, vm)
    }

    pub(crate) fn new_zip(iterables: Vec<Value>, strict: bool, vm: &mut VM<'_>) -> RunResult<CallResult> {
        Self::new_multi(None, iterables, strict, vm)
    }

    fn new_multi(
        function: Option<Value>,
        iterables: Vec<Value>,
        strict: bool,
        vm: &mut VM<'_>,
    ) -> RunResult<CallResult> {
        if iterables.iter().all(|source| has_native_iter(source, vm)) {
            let mut inputs = DropGuard::new((function, iterables), vm);
            let ((_, sources), vm) = inputs.as_parts_mut();
            for source in sources {
                *source = mem::replace(source, Value::Undefined)
                    .into_py_iter(vm)?
                    .require_synchronous(vm)?;
            }
            let ((function, iterators), vm) = inputs.into_parts();
            let iterators = List::allocate(iterators, vm.heap);
            let adaptor = match function {
                Some(function) => Self::Map {
                    function,
                    iterators,
                    strict,
                },
                None => return Ok(CallResult::Value(Zip::allocate(iterators, strict, vm))),
            };
            Ok(CallResult::Value(adaptor.allocate(vm)))
        } else {
            let builder = if function.is_some() {
                FrozenFunctions::BuildMap
            } else {
                FrozenFunctions::BuildZip
            };
            let iterables = List::allocate(iterables, vm.heap);
            vm.call_frozen_exact(
                FrozenFunction::MapInit,
                [
                    function.unwrap_or(Value::None),
                    iterables,
                    Value::Bool(strict),
                    Value::from(Type::Iterator),
                    Value::from(builder),
                ],
            )
        }
    }

    /// Acquires a builtin iterable without compiling a constructor continuation.
    pub(crate) fn new_filter(function: Value, iterable: Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
        Self::new_single(function, iterable, FrozenFunctions::BuildFilter, vm)
    }

    pub(crate) fn new_enumerate(index: Value, iterable: Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
        Self::new_single(index, iterable, FrozenFunctions::BuildEnumerate, vm)
    }

    fn new_single(state: Value, iterable: Value, builder: FrozenFunctions, vm: &mut VM<'_>) -> RunResult<CallResult> {
        if has_native_iter(&iterable, vm) {
            let mut state = DropGuard::new(state, vm);
            let iterator = iterable.into_py_iter(state.ctx())?.require_synchronous(state.ctx())?;
            let (state, vm) = state.into_parts();
            let adaptor = match builder {
                FrozenFunctions::BuildFilter => Self::Filter {
                    function: state,
                    iterator,
                },
                FrozenFunctions::BuildEnumerate => {
                    return Ok(CallResult::Value(Enumerate::allocate(iterator, state, vm)));
                }
                _ => unreachable!("single-source adaptor builder"),
            };
            Ok(CallResult::Value(adaptor.allocate(vm)))
        } else {
            vm.call_frozen_exact(
                FrozenFunction::FilterInit,
                [state, iterable, Value::from(Type::Iterator), Value::from(builder)],
            )
        }
    }

    /// Transfers a fully acquired adaptor into the heap.
    fn allocate(self, vm: &VM<'_>) -> Value {
        Value::allocate(self, vm.heap)
    }

    /// Returns the public builtin type, independent of the shared storage representation.
    pub(crate) fn py_type(&self) -> Type {
        match self {
            Self::Map { .. } => Type::Map,
            Self::Filter { .. } => Type::Filter,
        }
    }

    /// Enumerates every owned heap reference, including cycles through a callback or source.
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        let (function, source) = match self {
            Self::Map {
                function, iterators, ..
            } => (function, iterators),
            Self::Filter { function, iterator } => (function, iterator),
        };
        for value in [function, source] {
            if let Value::Ref(id) = value {
                on_child(*id);
            }
        }
    }
}

impl HeapItem for MapFilter {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        let (function, source) = match self {
            Self::Map {
                function, iterators, ..
            } => (function, iterators),
            Self::Filter { function, iterator } => (function, iterator),
        };
        function.py_dec_ref_ids(stack);
        source.py_dec_ref_ids(stack);
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, MapFilter> {
    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).py_type().into()
    }

    fn py_hash(&self, _: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(identity_hash(self.id())))
    }

    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_is_iterator(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        // Copy owned inputs before calling Python: callbacks may re-enter this same iterator.
        match self.get(vm.heap) {
            MapFilter::Map {
                function,
                iterators,
                strict,
            } => {
                let Some(sources) = iterators.read_as::<List>(vm.heap) else {
                    unreachable!("map owns a private list of source iterators")
                };
                let sources = sources.get(vm.heap).items();
                if sources.len() == 1
                    && let Some(mut iterator) = sources.map_item(0, |source| PyValue::native_iterator(source, vm))
                {
                    let function = function.clone_with_heap(vm);
                    defer_drop!(function, vm);
                    let Some(item) = iterator.next_sync(vm)? else {
                        return Ok(None);
                    };
                    // A builtin callback can re-enter map without pushing a frame. Charge dispatch only:
                    // a pushed frame or host call will resume after the native stack has unwound.
                    let mut item = DropGuard::new(item, vm);
                    item.ctx().enter_run_reentry()?;
                    let (item, vm) = item.into_parts();
                    return RunReentryGuard::new(vm)
                        .call_function(function, ArgValues::One(item))
                        .map(Some);
                }
                let args = [
                    function.clone_with_heap(vm),
                    iterators.clone_with_heap(vm),
                    Value::Bool(*strict),
                    Value::from(BuiltinsFunctions::Next),
                    Value::from(Type::StopIteration),
                    Value::from(FrozenFunctions::MapLengthError),
                ];
                vm.call_frozen_exact(FrozenFunction::MapNext, args).map(Some)
            }
            MapFilter::Filter { function, iterator } => {
                if matches!(function, Value::None)
                    && let Some(mut source) = PyValue::native_iterator(iterator, vm)
                {
                    return filter_truthy(&mut source, vm).map(|item| item.map(CallResult::Value));
                }
                let args = [
                    function.clone_with_heap(vm),
                    iterator.clone_with_heap(vm),
                    Value::from(BuiltinsFunctions::Next),
                ];
                vm.call_frozen_exact(FrozenFunction::FilterNext, args).map(Some)
            }
        }
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        self.py_default_repr_fmt(f, vm)
    }
}

/// Builtin containers and iterator identities acquire without calling user protocols.
fn has_native_iter(value: &Value, vm: &VM<'_>) -> bool {
    let Some(ty) = value.py_type(vm).native() else {
        return false;
    };
    ty.is_iterator()
        || matches!(
            ty,
            Type::List
                | Type::Tuple
                | Type::NamedTuple
                | Type::Range
                | Type::Str
                | Type::Bytes
                | Type::Dict
                | Type::Set
                | Type::FrozenSet
                | Type::Deque
        )
}

/// Advances a non-recursive native source until it yields a truthy item.
/// Poll limits even when an endlessly rejecting native source executes no bytecode.
fn filter_truthy<'h>(iterator: &mut PyValue<'h>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
    let mut seen = 0;
    while let Some(item) = iterator.next_sync(vm)? {
        let mut item = DropGuard::new(item, vm);
        let (value, vm) = item.as_parts_mut();
        seen += 1;
        vm.heap.tracker().check_memory_time_every(seen)?;
        if value.py_bool_sync(vm)? {
            return Ok(Some(item.into_inner()));
        }
    }
    Ok(None)
}

/// Acquires each source in order without consuming items or calling the mapped function.
pub(crate) const MAP_INIT_SOURCE: &str = r"
def __monty_map_init(function, iterables, strict, iter_, build):
    iterators = []
    for iterable in iterables:
        iterators.append(iter_(iterable))
    return build(function, iterators, strict)
";

/// Acquires a filter's source without evaluating its predicate.
pub(crate) const FILTER_INIT_SOURCE: &str = r"
def __monty_filter_init(function, iterable, iter_, build):
    return build(function, iter_(iterable))
";

/// One mapped item; strict exhaustion probes happen in source order, never around the callback.
pub(crate) const MAP_NEXT_SOURCE: &str = r"
def __monty_map_next(function, iterators, strict, next_, stop_iteration, length_error):
    items = []
    index = 0
    for iterator in iterators:
        try:
            item = next_(iterator)
        except stop_iteration:
            if strict:
                if index:
                    length_error(index, False)
                probe_index = 0
                for other in iterators:
                    if probe_index:
                        try:
                            next_(other)
                        except stop_iteration:
                            pass
                        else:
                            length_error(probe_index, True)
                    probe_index = probe_index + 1
            raise
        items.append(item)
        index = index + 1
    return function(*items)
";

/// A strict length mismatch discards the original StopIteration before reporting an error.
pub(crate) const PARALLEL_NEXT_SOURCE: &str = r"
def __monty_parallel_next(function, iterators, strict, next_, stop_iteration, length_error):
    items = []
    index = 0
    for iterator in iterators:
        try:
            item = next_(iterator)
        except stop_iteration:
            if not strict:
                raise
            break
        items.append(item)
        index = index + 1
    else:
        return function(*items)

    if index:
        return length_error(index, False)
    probe_index = 0
    for other in iterators:
        if probe_index:
            try:
                next_(other)
            except stop_iteration:
                pass
            else:
                return length_error(probe_index, True)
        probe_index = probe_index + 1
    raise stop_iteration
";

/// Returns one accepted item; no frame is retained between successful `next()` calls.
pub(crate) const FILTER_NEXT_SOURCE: &str = r"
def __monty_filter_next(function, iterator, next_):
    while True:
        item = next_(iterator)
        if function is None:
            if item:
                return item
        elif function(item):
            return item
";

/// Private map builder arguments, after the frozen constructor has acquired every iterator.
#[derive(FromArgs)]
#[from_args(name = "build_map")]
struct BuildMapArgs {
    #[from_args(pos_only)]
    function: Value,
    #[from_args(pos_only)]
    iterators: Value,
    #[from_args(pos_only)]
    strict: bool,
}

/// Transfers already-acquired sources into a new map object.
pub(crate) fn build_map(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let BuildMapArgs {
        function,
        iterators,
        strict,
    } = BuildMapArgs::from_args(args, vm)?;
    Ok(MapFilter::Map {
        function,
        iterators,
        strict,
    }
    .allocate(vm))
}

/// Transfers an acquired source into a new filter object.
pub(crate) fn build_filter(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (function, iterator) = args.get_two_args("build_filter", vm.heap)?;
    Ok(MapFilter::Filter { function, iterator }.allocate(vm))
}

pub(crate) const ENUMERATE_NEXT_SOURCE: &str = r"
def __monty_enumerate_next(adaptor, iterator, next_, pair):
    return pair(adaptor, next_(iterator))
";

pub(crate) fn build_enumerate(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (index, iterator) = args.get_two_args("build_enumerate", vm.heap)?;
    Ok(Enumerate::allocate(iterator, index, vm))
}

pub(crate) fn enumerate_item(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (adaptor, item) = args.get_two_args("enumerate_item", vm.heap)?;
    defer_drop!(adaptor, vm);
    let Some(adaptor) = adaptor.read_as::<ItertoolsIter>(vm.heap) else {
        unreachable!("enumerate continuation retains its adaptor")
    };
    Enumerate::pair(&adaptor, item, vm)
}

pub(crate) fn build_zip(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let BuildMapArgs {
        function,
        iterators,
        strict,
    } = BuildMapArgs::from_args(args, vm)?;
    debug_assert!(matches!(function, Value::None));
    Ok(Zip::allocate(iterators, strict, vm))
}

pub(crate) fn pack_zip(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    Ok(Tuple::allocate(
        args.into_pos_only("pack_zip", vm.heap)?.collect(),
        vm.heap,
    ))
}

/// Reports a strict-length mismatch using a zero-based source index.
pub(crate) fn adaptor_length_error(name: &str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (index, longer) = args.get_two_args(name, vm.heap)?;
    defer_drop!(index, vm);
    defer_drop!(longer, vm);
    let Value::Int(index) = index else {
        unreachable!("frozen adaptors count sources with integers")
    };
    Err(length_error(
        name,
        usize::try_from(*index).expect("non-negative source index"),
        matches!(longer, Value::Bool(true)),
    ))
}

pub(crate) fn length_error(name: &str, index: usize, longer: bool) -> RunError {
    let relation = if longer { "longer" } else { "shorter" };
    let others = if index == 1 {
        "argument 1".to_owned()
    } else {
        format!("arguments 1-{index}")
    };
    ExcType::value_error(format!("{name}() argument {} is {relation} than {others}", index + 1))
}
