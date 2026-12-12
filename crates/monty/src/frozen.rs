//! Shared compilation and dispatch for internal Python implementations.
//!
//! Internal functions use ordinary VM frames and suspension but are hidden from
//! tracebacks and namespace introspection. Private native helpers arrive as
//! explicit arguments, never through user globals or importable modules.

use monty_types::CompileOptions;
use serde::{Deserialize, Serialize};

use crate::{
    annotations,
    args::ArgValues,
    builtins::{all, any, enumerate, filter, map, min_max, next, reversed, sum, zip},
    bytecode::{CallResult, Compiler, VM, compile_iteration_catcher},
    exception_private::RunResult,
    intern::{CompileInterns, FunctionId, Interns},
    modules::{collections, contextlib, functools, re, typing},
    name_map::NameMap,
    parse::parse_with_interner,
    prepare::prepare_with_existing_names,
    types::{
        bytes, deque, descriptor, dict, forward_ref, generic_alias, io::bytes_io, iter, list, lru_cache, map_filter,
        set, tuple,
    },
};

/// Identifies an internal implementation with one authoritative source definition.
/// Qualified names persist in dumps; the registry uses compact enum keys at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum FrozenFunction {
    /// Call an authored async function and admit it into the existing group.
    #[serde(rename = "anyio.TaskGroup.start_soon")]
    AnyioStartSoon,
    /// Durable host continuation adapted to the ordinary task scheduler.
    #[serde(rename = "asyncio._host_continuation")]
    HostContinuation,
    /// Ordinary lazy coroutine over a Rust queue reservation.
    #[serde(rename = "asyncio.Queue.operation")]
    QueueOperation,
    /// Platform capability; no guest filesystem access.
    #[serde(rename = "sandbox.read_file")]
    SandboxReadFile,
    /// Journal-backed platform capability with a single request object.
    #[serde(rename = "sandbox.capability")]
    SandboxCapability,
    /// Suspendable fold loop behind `functools.reduce`.
    #[serde(rename = "functools.reduce")]
    FunctoolsReduce,
    /// Collect an iterable using suspendable iteration.
    #[serde(rename = "builtins.list")]
    List,
    /// Collect an iterable into a tuple using suspendable iteration.
    #[serde(rename = "builtins.tuple")]
    Tuple,
    /// Build a set from a suspendable iterator.
    #[serde(rename = "builtins.set")]
    Set,
    /// Build a frozenset from a suspendable iterator.
    #[serde(rename = "builtins.frozenset")]
    FrozenSet,
    /// Build a deque from a suspendable iterator.
    #[serde(rename = "collections.deque")]
    Deque,
    /// Build a dict from a suspendable sequence of pairs.
    #[serde(rename = "builtins.dict")]
    Dict,
    /// Build bytes from a suspendable iterator.
    #[serde(rename = "builtins.bytes")]
    Bytes,
    /// Count items from a suspendable iterator.
    #[serde(rename = "collections.Counter")]
    Counter,
    /// Initialise a defaultdict from a suspendable pair iterator.
    #[serde(rename = "collections.defaultdict")]
    DefaultDict,
    /// Validate the result of a suspendable user `__iter__` method.
    #[serde(rename = "builtins.iter")]
    Iter,
    /// Advance a custom iterator for a loop without repeating iterator acquisition.
    #[serde(rename = "builtins.for_iterator")]
    ForIterator,
    /// Store a cached call's result only after it returns successfully.
    #[serde(rename = "functools._lru_cache_miss")]
    LruCacheMiss,
    /// Return a default when a suspendable user `__next__` method is exhausted.
    #[serde(rename = "builtins.next_default")]
    NextDefault,
    /// Acquire a map's sources without consuming them.
    #[serde(rename = "builtins.map_init")]
    MapInit,
    /// Advance a map's sources and call its callback once.
    #[serde(rename = "builtins.map_next")]
    MapNext,
    /// Acquire a filter's source without testing its predicate.
    #[serde(rename = "builtins.filter_init")]
    FilterInit,
    /// Search a filter's source for its next accepted item.
    #[serde(rename = "builtins.filter_next")]
    FilterNext,
    /// Catch exhaustion from deferred loop advancement.
    #[serde(rename = "builtins.for_iter")]
    ForIter,
    /// Retain the three-argument collector captured by older supported snapshots.
    /// New calls use Collect; this entry must not resolve to its four-argument signature.
    #[serde(rename = "builtins.collect_generator")]
    CollectGenerator,
    /// Short-circuit truth folds over suspendable iterators.
    #[serde(rename = "builtins.all")]
    All,
    #[serde(rename = "builtins.any")]
    Any,
    /// Left-to-right addition over a suspendable iterator.
    #[serde(rename = "builtins.sum")]
    Sum,
    /// Extremum over a suspendable iterable.
    #[serde(rename = "builtins.min_max")]
    MinMax,
    /// Materialize through the VM, then invoke a native continuation.
    #[serde(rename = "builtins.collect")]
    Collect,
    /// Native consumers advance within a bounded synchronous VM activation.
    #[serde(rename = "generator.next_synchronous")]
    GeneratorNext,
    /// Adapt an ordinary iterator to generator delegation.
    #[serde(rename = "generator.delegate_iterable")]
    DelegateIterable,
    /// Factory for synchronous generator context managers.
    #[serde(rename = "contextlib.contextmanager")]
    Contextmanager,
    /// Lazy enumeration using suspendable iterator methods.
    #[serde(rename = "builtins.enumerate")]
    Enumerate,
    /// Lazy filter factory.
    #[serde(rename = "builtins.filter")]
    Filter,
    /// Lazy mapping over parallel inputs.
    #[serde(rename = "builtins.map")]
    Map,
    /// Lazy built-in sequence reversal.
    #[serde(rename = "builtins.reversed")]
    Reversed,
    /// Lazy parallel iteration using suspendable iterator methods.
    #[serde(rename = "builtins.zip")]
    Zip,
    /// Resource-closing context manager factory.
    #[serde(rename = "contextlib.closing")]
    Closing,
    /// Factory for async context managers using generator continuations.
    #[serde(rename = "contextlib.asynccontextmanager")]
    Asynccontextmanager,
    /// Evaluate annotations for `annotationlib.get_annotations` and `typing.get_type_hints`.
    #[serde(rename = "annotationlib.get_annotations")]
    GetAnnotations,
    /// `ForwardRef.evaluate()`, applying the format's rules to one evaluation.
    #[serde(rename = "annotationlib.ForwardRef.evaluate")]
    ForwardRefEvaluate,
    /// Evaluate and cache a class's `__annotations__` from its `__annotate__`.
    #[serde(rename = "type.__annotations__")]
    ClassAnnotations,
    /// Resolve an attribute before calling it, preserving arguments across suspension.
    #[serde(rename = "descriptors.call")]
    DescriptorCall,
    /// Bind a selected descriptor and call its result.
    #[serde(rename = "descriptors.bind_call")]
    DescriptorBindCall,
    /// Discard the return value of a suspendable hook.
    #[serde(rename = "descriptors.discard")]
    DescriptorDiscard,
    /// Bind and run a descriptor setter or deleter.
    #[serde(rename = "descriptors.mutation")]
    DescriptorMutation,
    /// Call namespace descriptors' name hooks in definition order.
    #[serde(rename = "descriptors.set_names")]
    DescriptorNames,
    /// Apply a getattr default after a suspendable getter.
    #[serde(rename = "descriptors.getattr")]
    DescriptorGetattr,
    /// Catch AttributeError from a suspendable getter.
    #[serde(rename = "descriptors.hasattr")]
    DescriptorHasattr,
    /// Return an attribute value and its pattern-match flag.
    #[serde(rename = "descriptors.match")]
    DescriptorMatch,
    /// Resolve and validate descriptor-backed class pattern names.
    #[serde(rename = "descriptors.match_class")]
    DescriptorMatchClass,
    /// Call a `re.sub` replacement function on each match.
    #[serde(rename = "re.sub")]
    ReSub,
}

impl FrozenFunction {
    /// Publishes the implementation on first use; callers can install its frame without further binding.
    pub(crate) fn resolve(self, interns: &Interns) -> RunResult<FunctionId> {
        if let Some(id) = interns.frozen_function(self) {
            Ok(id)
        } else {
            let (id, overlay, nested) = self.compile(interns)?;
            overlay.commit();
            interns.set_frozen_function(self, id, nested);
            Ok(id)
        }
    }

    /// Prepares an unpublished implementation using this session's intern IDs.
    /// The caller publishes the overlay before installing its frame.
    pub(crate) fn compile(self, interns: &Interns) -> RunResult<(FunctionId, CompileInterns<'_>, Vec<FunctionId>)> {
        if self == Self::ForIter {
            let mut overlay = CompileInterns::new(interns);
            let id = compile_iteration_catcher(&mut overlay)?;
            return Ok((id, overlay, Vec::new()));
        }
        let source = self.source();
        let mut overlay = CompileInterns::new(interns);
        let start = overlay.functions_len();

        let mut globals = NameMap::new();
        let parsed =
            parse_with_interner(source, "<monty-frozen>", &mut overlay, false).map_err(|e| e.into_run_error(source))?;
        let nodes =
            prepare_with_existing_names(parsed.nodes, &overlay, &mut globals).map_err(|e| e.into_run_error(source))?;
        Compiler::compile_module(&nodes, &mut overlay, &globals, CompileOptions::default(), false)
            .map_err(|e| e.into_run_error(source))?;
        assert_eq!(
            globals.len(),
            1,
            "frozen source must take its dependencies as arguments"
        );
        // Nested definitions compile before their enclosing function, so the
        // single top-level entry is last. Compilation checked the ID limit.
        let id =
            FunctionId::from_index(u16::try_from(overlay.functions_len() - 1).expect("compiled function ID fits u16"));
        let nested = (start..overlay.functions_len() - 1)
            .map(|index| FunctionId::from_index(u16::try_from(index).expect("compiled function ID fits u16")))
            .collect();
        Ok((id, overlay, nested))
    }

    /// Selects one self-contained function; dependencies arrive as arguments, not globals.
    fn source(self) -> &'static str {
        match self {
            Self::List => list::LIST_SOURCE,
            Self::Tuple => tuple::TUPLE_SOURCE,
            Self::Set => set::SET_SOURCE,
            Self::Deque => deque::DEQUE_SOURCE,
            Self::Dict => dict::DICT_SOURCE,
            Self::Bytes => bytes::BYTES_SOURCE,
            Self::Counter => collections::COUNTER_SOURCE,
            Self::DefaultDict => collections::DEFAULTDICT_SOURCE,
            Self::FrozenSet => set::FROZENSET_SOURCE,
            Self::DescriptorBindCall => descriptor::BIND_CALL_SOURCE,
            Self::DescriptorCall => descriptor::CALL_SOURCE,
            Self::DescriptorMutation => descriptor::MUTATION_SOURCE,
            Self::DescriptorDiscard => descriptor::DISCARD_SOURCE,
            Self::DescriptorNames => descriptor::NAMES_SOURCE,
            Self::DescriptorGetattr => descriptor::GETATTR_SOURCE,
            Self::DescriptorMatch => descriptor::MATCH_SOURCE,
            Self::DescriptorMatchClass => descriptor::MATCH_CLASS_SOURCE,
            Self::DescriptorHasattr => descriptor::HASATTR_SOURCE,
            Self::AnyioStartSoon => {
                "def start_soon(group, func, args, check, create):\n    check(group)\n    create(group, func(*args))\n    return None\n"
            }
            Self::SandboxReadFile => {
                "async def read_file(path, exchange):\n    return await exchange({\"capability\": \"sandbox.read_file\", \"arguments\": {\"path\": path}})\n"
            }
            Self::SandboxCapability => {
                "async def capability(name, request, exchange):\n    return await exchange({\"capability\": \"sandbox.\" + name, \"arguments\": request})\n"
            }
            Self::QueueOperation => "async def _queue_operation(operation):\n    return await operation\n",
            Self::HostContinuation => "async def _bridge(continuation):\n    return continuation._native1()\n",
            Self::FunctoolsReduce => functools::REDUCE_SOURCE,
            Self::Iter => iter::ITER_SOURCE,
            Self::ForIterator => iter::FOR_ITERATOR_SOURCE,
            Self::LruCacheMiss => lru_cache::CACHE_MISS_SOURCE,
            Self::NextDefault => next::NEXT_DEFAULT_SOURCE,
            Self::GeneratorNext => iter::GENERATOR_NEXT_SOURCE,
            Self::All => all::ALL_SOURCE,
            Self::Any => any::ANY_SOURCE,
            Self::Sum => sum::SUM_SOURCE,
            Self::Collect => iter::COLLECT_SOURCE,
            Self::CollectGenerator => iter::COLLECT_GENERATOR_SOURCE,
            Self::MinMax => min_max::MIN_MAX_SOURCE,
            Self::DelegateIterable => iter::DELEGATE_ITERABLE_SOURCE,
            Self::Contextmanager => contextlib::CONTEXTMANAGER_SOURCE,
            Self::Enumerate => enumerate::ENUMERATE_SOURCE,
            Self::Filter => filter::FILTER_SOURCE,
            Self::MapInit => map_filter::MAP_INIT_SOURCE,
            Self::MapNext => map_filter::MAP_NEXT_SOURCE,
            Self::FilterInit => map_filter::FILTER_INIT_SOURCE,
            Self::FilterNext => map_filter::FILTER_NEXT_SOURCE,
            Self::ReSub => re::SUB_SOURCE,
            Self::ForIter => unreachable!("compiled directly"),
            Self::Map => map::MAP_SOURCE,
            Self::Reversed => reversed::REVERSED_SOURCE,
            Self::Zip => zip::ZIP_SOURCE,
            Self::Closing => contextlib::CLOSING_SOURCE,
            Self::Asynccontextmanager => contextlib::ASYNCCONTEXTMANAGER_SOURCE,
            Self::GetAnnotations => typing::GET_ANNOTATIONS_SOURCE,
            Self::ForwardRefEvaluate => forward_ref::EVALUATE_SOURCE,
            Self::ClassAnnotations => annotations::CLASS_ANNOTATIONS_SOURCE,
        }
    }
}

/// Native primitives passed directly to internal Python functions.
/// These identities and their signatures are part of the captured bytecode's ABI.
#[monty_macros::explicit_discriminants(checksum = 0x10fc_fa29_88ea_f336)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::Display)]
#[strum(serialize_all = "snake_case")]
#[repr(u8)]
#[derive(strum::EnumDiscriminants)]
pub(crate) enum FrozenFunctions {
    /// Rebuild a generic alias around resolved arguments (see `generic_alias::call_alias_with`).
    AliasWith = 0,
    /// Cache a class's evaluated `__annotations__` under `__annotations_cache__`.
    CacheClassAnnotations = 1,
    /// Call an `__annotate__` function in an `annotationlib.Format` (see `annotations::call_annotate_helper`).
    CallAnnotate = 2,
    /// Evaluate one annotation string in explicit namespaces and name-resolution mode.
    EvalHint = 3,
    /// Call a user `__iter__` without validating its result yet.
    GetIter = 4,
    /// Insert a successful result into a cache wrapper.
    Store = 5,
    /// `annotationlib.type_repr`: a type by name, anything else by repr.
    TypeRepr = 6,
    /// Check the result returned by a user `__iter__` method.
    ValidateIterator = 7,
    /// Finish an operation after suspendable collection.
    FinishCollection(iter::CollectionResult) = 8,
    /// Validate sum start after iterator acquisition.
    ValidateSumStart = 9,
    /// Build a map from already-acquired source iterators.
    BuildMap = 10,
    /// Build a filter from an already-acquired source iterator.
    BuildFilter = 11,
    /// Raise a strict map's length-mismatch error.
    MapLengthError = 12,
    /// Exit the loop beneath a deferred advancement's catcher, without pushing an item.
    EndForIter = 13,
    /// Resolve an attribute for a frozen continuation.
    GetAttribute = 14,
    /// Bind a descriptor to a checked instance and owner.
    BindDescriptor = 15,
    /// Resolve the next __set_name__ hook.
    SetNameLookup = 16,
    /// Validate descriptor-provided pattern metadata.
    MatchClassNames = 17,
    /// Run __init_subclass__ after descriptor name hooks.
    InitSubclass = 18,
    /// Append an integer to the buffer used by the bytes constructor.
    AppendByte = 19,
}

/// Dispatches private helpers using the same argument ownership rules as public natives.
pub(crate) fn call_helper(function: FrozenFunctions, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    match function {
        FrozenFunctions::BuildMap => map_filter::build_map(args, vm).map(CallResult::Value),
        FrozenFunctions::BuildFilter => map_filter::build_filter(args, vm).map(CallResult::Value),
        FrozenFunctions::EndForIter => vm.end_for_iter(args),
        FrozenFunctions::MapLengthError => map_filter::map_length_error(args, vm).map(CallResult::Value),
        FrozenFunctions::AppendByte => bytes_io::append_byte(args, vm).map(CallResult::Value),
        FrozenFunctions::AliasWith => generic_alias::call_alias_with(args, vm).map(CallResult::Value),
        FrozenFunctions::CacheClassAnnotations => {
            annotations::cache_class_annotations_helper(args, vm).map(CallResult::Value)
        }
        FrozenFunctions::CallAnnotate => annotations::call_annotate_helper(args, vm),
        FrozenFunctions::EvalHint => typing::call_eval_hint(args, vm),
        FrozenFunctions::InitSubclass => descriptor::init_subclass(args, vm),
        FrozenFunctions::MatchClassNames => vm.match_class_names(args),
        FrozenFunctions::SetNameLookup => descriptor::lookup_set_name(args, vm),
        FrozenFunctions::BindDescriptor => descriptor::bind_descriptor(args, vm),
        FrozenFunctions::GetAttribute => descriptor::get_attribute(args, vm),
        FrozenFunctions::GetIter => iter::call_get_iter(args, vm),
        FrozenFunctions::Store => lru_cache::call_store(args, vm).map(CallResult::Value),
        FrozenFunctions::TypeRepr => typing::call_type_repr(args, vm).map(CallResult::Value),
        FrozenFunctions::FinishCollection(result) => iter::finish_collection(result, args, vm).map(CallResult::Value),
        FrozenFunctions::ValidateSumStart => sum::validate_start(args, vm).map(CallResult::Value),
        FrozenFunctions::ValidateIterator => iter::call_validate_iterator(args, vm).map(CallResult::Value),
    }
}
