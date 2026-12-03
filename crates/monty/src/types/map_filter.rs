//! Lazy builtin adaptors with native fast paths and suspendable per-item frames.

pub(crate) mod reverse;

use std::{fmt::Write, mem};

use serde::{Deserialize, Serialize};
use smallvec::smallvec;

use crate::{
    args::{ArgValues, FromArgs},
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::{CallResult, RunReentryGuard, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    hash::{HashValue, identity_hash},
    heap::{DropGuard, HeapId, HeapItem, HeapObjectRead},
    modules::ModuleFunctions,
    py_value::PyValue,
    types::{Instance, LazyHeapSet, List, PyTrait, TupleVec, Type, TypeRef, allocate_tuple},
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
    Filter {
        function: Value,
        iterator: Value,
    },
    Zip {
        iterators: Value,
        strict: bool,
    },
    Enumerate {
        index: Value,
        iterator: Value,
    },
    Reverse(reverse::Reverse),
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
            let iterators = Value::allocate(List::new(iterators), vm.heap);
            let adaptor = match function {
                Some(function) => Self::Map {
                    function,
                    iterators,
                    strict,
                },
                None => Self::Zip { iterators, strict },
            };
            Ok(CallResult::Value(adaptor.allocate(vm)))
        } else {
            let builder = if function.is_some() {
                FrozenFunctions::BuildMap
            } else {
                FrozenFunctions::BuildZip
            };
            let iterables = Value::allocate(List::new(iterables), vm.heap);
            vm.call_frozen_exact(
                FrozenFunction::MapInit,
                [
                    function.unwrap_or(Value::None),
                    iterables,
                    Value::Bool(strict),
                    Value::Builtin(Builtins::Type(Type::Iterator)),
                    Value::ModuleFunction(ModuleFunctions::Frozen(builder)),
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
                FrozenFunctions::BuildEnumerate => Self::Enumerate { index: state, iterator },
                _ => unreachable!("single-source adaptor builder"),
            };
            Ok(CallResult::Value(adaptor.allocate(vm)))
        } else {
            vm.call_frozen_exact(
                FrozenFunction::FilterInit,
                [
                    state,
                    iterable,
                    Value::Builtin(Builtins::Type(Type::Iterator)),
                    Value::ModuleFunction(ModuleFunctions::Frozen(builder)),
                ],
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
            Self::Zip { .. } => Type::Zip,
            Self::Enumerate { .. } => Type::Enumerate,
            Self::Reverse(reverse) => reverse.py_type(),
        }
    }

    pub(crate) fn advances_natively(&self) -> bool {
        matches!(self, Self::Reverse(reverse) if reverse.is_native())
    }

    /// Enumerates every owned heap reference, including cycles through a callback or source.
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        let (first, source) = match self {
            Self::Map {
                function, iterators, ..
            } => (Some(function), iterators),
            Self::Filter { function, iterator } => (Some(function), iterator),
            Self::Zip { iterators, .. } => (None, iterators),
            Self::Enumerate { index, iterator } => (Some(index), iterator),
            Self::Reverse(reverse) => (None, reverse.source()),
        };
        first
            .into_iter()
            .chain([source])
            .filter_map(Value::ref_id)
            .for_each(&mut on_child);
    }
}

impl HeapItem for MapFilter {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        let (first, source) = match self {
            Self::Map {
                function, iterators, ..
            } => (Some(function), iterators),
            Self::Filter { function, iterator } => (Some(function), iterator),
            Self::Zip { iterators, .. } => (None, iterators),
            Self::Enumerate { index, iterator } => (Some(index), iterator),
            Self::Reverse(reverse) => return reverse.py_dec_ref_ids(stack),
        };
        if let Some(value) = first {
            value.py_dec_ref_ids(stack);
        }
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
                    Value::Builtin(Builtins::Function(BuiltinsFunctions::Next)),
                    Value::Builtin(Builtins::Type(Type::StopIteration)),
                    Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::MapLengthError)),
                ];
                let next = if vm.interns.legacy_iterator_mode.is_some() {
                    FrozenFunction::MapNext
                } else {
                    FrozenFunction::ParallelNext
                };
                vm.call_frozen_exact(next, args).map(Some)
            }
            MapFilter::Filter { function, iterator } => {
                let legacy = vm.interns.legacy_iterator_mode.is_some();
                if matches!(function, Value::None)
                    && let Some(mut source) = PyValue::native_iterator(iterator, vm)
                {
                    let iterator = if legacy {
                        Value::None
                    } else {
                        iterator.clone_with_heap(vm.heap)
                    };
                    return filter_truthy(&mut source, iterator, vm);
                }
                let function = function.clone_with_heap(vm);
                let iterator = iterator.clone_with_heap(vm);
                if legacy {
                    let next = Value::Builtin(Builtins::Function(BuiltinsFunctions::Next));
                    return vm
                        .call_frozen_exact(FrozenFunction::FilterNext, [function, iterator, next])
                        .map(Some);
                }
                filter_with_truth(function, iterator, Value::None, vm).map(Some)
            }
            MapFilter::Zip { iterators, strict } => {
                let Some(sources) = iterators.read_as::<List>(vm.heap) else {
                    unreachable!("zip owns a private list of source iterators")
                };
                let len = sources.get(vm.heap).len();
                if len == 0 {
                    return Ok(None);
                }
                let strict = *strict;
                if sources
                    .get(vm.heap)
                    .items()
                    .map(|source| PyValue::native_iterator(source, vm).is_some())
                    .all(|native| native)
                {
                    return zip_next_native(&sources, len, strict, vm).map(|item| item.map(CallResult::Value));
                }
                let args = [
                    Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::PackZip)),
                    iterators.clone_with_heap(vm),
                    Value::Bool(strict),
                    Value::Builtin(Builtins::Function(BuiltinsFunctions::Next)),
                    Value::Builtin(Builtins::Type(Type::StopIteration)),
                    Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::ZipLengthError)),
                ];
                vm.call_frozen_exact(FrozenFunction::ParallelNext, args).map(Some)
            }
            MapFilter::Enumerate { iterator, .. } => {
                if let Some(mut source) = PyValue::native_iterator(iterator, vm) {
                    return match source.next_sync(vm)? {
                        Some(item) => self
                            .enumerate_item(item, vm)
                            .map(|value| Some(CallResult::Value(value))),
                        None => Ok(None),
                    };
                }
                let args = [
                    self.clone_value(vm.heap),
                    iterator.clone_with_heap(vm),
                    Value::Builtin(Builtins::Function(BuiltinsFunctions::Next)),
                    Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::EnumerateItem)),
                ];
                vm.call_frozen_exact(FrozenFunction::EnumerateNext, args).map(Some)
            }
            MapFilter::Reverse(_) => reverse::next(self, vm),
        }
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        self.py_default_repr_fmt(f, vm)
    }
}

/// Acquiring an existing native iterator cannot run its callbacks.
fn has_native_iter(source: &Value, vm: &VM<'_>) -> bool {
    let ty = source.py_type(vm);
    ty.is_sync_iterable() || ty.native().is_some_and(Type::is_iterator)
}

/// Requires sources whose advancement cannot re-enter Python.
fn zip_next_native<'h>(
    sources: &HeapObjectRead<'h, List>,
    len: usize,
    strict: bool,
    vm: &mut VM<'h>,
) -> RunResult<Option<Value>> {
    let next = |index, vm: &mut VM<'h>| {
        let mut source = sources
            .get(vm.heap)
            .items()
            .map_item(index, |source| PyValue::native_iterator(source, vm))
            .expect("zip's native path checks every source");
        source.next_sync(vm)
    };
    let mut items = DropGuard::new(TupleVec::with_capacity(len), vm);
    let (row, vm) = items.as_parts_mut();
    for index in 0..len {
        if let Some(value) = next(index, vm)? {
            row.push(value);
        } else {
            if strict {
                if index > 0 {
                    return Err(length_error("zip", index, false));
                }
                for index in 1..len {
                    if let Some(value) = next(index, vm)? {
                        value.drop_with(vm);
                        return Err(length_error("zip", index, true));
                    }
                }
            }
            return Ok(None);
        }
    }
    let (items, vm) = items.into_parts();
    Ok(Some(allocate_tuple(items, vm.heap)))
}

impl<'h> HeapObjectRead<'h, MapFilter> {
    fn enumerate_item(&self, item: Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let MapFilter::Enumerate { index, .. } = self.get(vm.heap) else {
            unreachable!("enumerate continuation requires a live enumerate object")
        };
        let position = index.clone_with_heap(vm);
        let mut item = DropGuard::new(item, vm);
        let next = {
            let vm = item.ctx();
            defer_drop!(position, vm);
            position.py_add(&Value::Int(1), vm)?
        };
        let (item, vm) = item.into_parts();
        let MapFilter::Enumerate { index, .. } = self.get_mut(vm.heap) else {
            unreachable!("enumerate's storage kind is fixed")
        };
        let position = mem::replace(index, next);
        Ok(allocate_tuple(smallvec![position, item], vm.heap))
    }
}

/// Advances a non-recursive native source until it yields a truthy item.
/// Poll limits even when an endlessly rejecting native source executes no bytecode.
fn filter_truthy<'h>(source: &mut PyValue<'h>, iterator: Value, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
    defer_drop!(iterator, vm);
    let mut seen = 0;
    while let Some(item) = source.next_sync(vm)? {
        let mut item = DropGuard::new(item, vm);
        let (value, vm) = item.as_parts_mut();
        seen += 1;
        vm.heap.tracker.check_memory_time_every(seen)?;
        if !matches!(iterator, Value::None) && value.get_as::<Instance>(vm.heap).is_some() {
            let iterator = iterator.clone_with_heap(vm.heap);
            let (item, vm) = item.into_parts();
            return filter_with_truth(Value::None, iterator, item, vm).map(Some);
        }
        if value.py_bool(vm)? {
            return Ok(Some(CallResult::Value(item.into_inner())));
        }
    }
    Ok(None)
}

fn filter_with_truth(function: Value, iterator: Value, first: Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
    vm.call_frozen_exact(
        FrozenFunction::FilterTruth,
        [
            function,
            iterator,
            first,
            Value::Builtin(Builtins::Function(BuiltinsFunctions::Next)),
            Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::TruthTest)),
        ],
    )
}

/// Acquires sources in order for `map()` and `zip()` without advancing them.
pub(crate) const MAP_INIT_SOURCE: &str = r"
def __monty_map_init(function, iterables, strict, iter_, build):
    iterators = []
    for iterable in iterables:
        iterators.append(iter_(iterable))
    return build(function, iterators, strict)
";

/// Acquires the source for `filter()` or `enumerate()` without advancing it.
pub(crate) const FILTER_INIT_SOURCE: &str = r"
def __monty_filter_init(function, iterable, iter_, build):
    return build(function, iter_(iterable))
";

pub(crate) const LEGACY_MAP_NEXT_SOURCE: &str = r"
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

pub(crate) const FILTER_TRUTH_SOURCE: &str = r"
def __monty_filter_truth(function, iterator, first, next_, truth):
    if first is not None and truth(first):
        return first
    while True:
        item = next_(iterator)
        tested = item if function is None else function(item)
        if truth(tested):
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
    Ok(MapFilter::Enumerate { index, iterator }.allocate(vm))
}

pub(crate) fn enumerate_item(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (adaptor, item) = args.get_two_args("enumerate_item", vm.heap)?;
    defer_drop!(adaptor, vm);
    let Some(adaptor) = adaptor.read_as::<MapFilter>(vm.heap) else {
        unreachable!("enumerate continuation retains its adaptor")
    };
    adaptor.enumerate_item(item, vm)
}

pub(crate) fn build_zip(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let BuildMapArgs {
        function,
        iterators,
        strict,
    } = BuildMapArgs::from_args(args, vm)?;
    debug_assert!(matches!(function, Value::None));
    Ok(MapFilter::Zip { iterators, strict }.allocate(vm))
}

pub(crate) fn pack_zip(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    Ok(allocate_tuple(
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
