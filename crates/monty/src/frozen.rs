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
    builtins::{all, enumerate, min_max, next, sorted, sum, truth},
    bytecode::{CallResult, Compiler, VM, compile_iteration_catcher},
    exception_private::RunResult,
    intern::{CompileInterns, FunctionId, Interns},
    modules::{collections, functools, itertools, re, typing},
    name_map::NameMap,
    parse::parse_with_interner,
    prepare::prepare_with_existing_names,
    types::{
        bytes, callable_iterator, deque, descriptor, dict, forward_ref, generic_alias,
        io::bytes_io,
        iter,
        itertools::{groupby, suspended, tee},
        list, lru_cache, map_filter, set, tuple,
    },
};

/// Identifies an internal implementation with one authoritative source definition.
/// Qualified names persist in dumps; the registry uses compact enum keys at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum FrozenFunction {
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
    /// Store a cached call's result only after it returns successfully.
    #[serde(rename = "functools._lru_cache_miss")]
    LruCacheMiss,
    /// Acquire the sources for `map()` or `zip()`.
    #[serde(rename = "builtins.map")]
    MapInit,
    /// Legacy name retained for saved map frames.
    #[serde(rename = "builtins.map_next")]
    MapNext,
    #[serde(rename = "builtins.parallel_next")]
    ParallelNext,
    /// Acquire the source for `filter()` or `enumerate()`.
    #[serde(rename = "builtins.filter")]
    FilterInit,
    /// Search a filter's source for its next accepted item.
    #[serde(rename = "builtins.filter_next")]
    FilterNext,
    #[serde(rename = "builtins.enumerate_next")]
    EnumerateNext,
    #[serde(rename = "builtins.enumerate")]
    EnumerateInit,
    #[serde(rename = "builtins.callable_iter_next")]
    CallableIterNext,
    #[serde(rename = "builtins.reversed")]
    ReverseInit,
    #[serde(rename = "builtins.reversed_next")]
    ReverseNext,
    #[serde(rename = "builtins.quantify")]
    Quantify,
    #[serde(rename = "builtins.extremum")]
    Extremum,
    #[serde(rename = "builtins.sum")]
    Sum,
    #[serde(rename = "builtins.sorted")]
    Sorted,
    #[serde(rename = "builtins.sorted_keys")]
    SortedKeys,
    #[serde(rename = "builtins.truth_test")]
    TruthTest,
    #[serde(rename = "builtins.filter_truth")]
    FilterTruth,
    #[serde(rename = "itertools.setup")]
    ItertoolsSetup,
    #[serde(rename = "itertools.pairwise")]
    ItertoolsPairwise,
    #[serde(rename = "itertools.compress")]
    ItertoolsCompress,
    #[serde(rename = "itertools.islice")]
    ItertoolsIslice,
    #[serde(rename = "itertools.chain")]
    ItertoolsChain,
    #[serde(rename = "itertools.cycle")]
    ItertoolsCycle,
    #[serde(rename = "itertools.predicate")]
    ItertoolsPredicate,
    #[serde(rename = "itertools.starmap")]
    ItertoolsStarMap,
    #[serde(rename = "itertools.accumulate")]
    ItertoolsAccumulate,
    #[serde(rename = "itertools.batched")]
    ItertoolsBatched,
    #[serde(rename = "itertools.zip_longest")]
    ItertoolsZipLongest,
    #[serde(rename = "itertools.tee")]
    ItertoolsTee,
    #[serde(rename = "itertools.groupby")]
    ItertoolsGroupBy,
    /// Return a default when a suspendable iterator is exhausted.
    #[serde(rename = "builtins.next_default")]
    NextDefault,
    /// Forward a deferred loop item or exit the waiting loop on exhaustion.
    #[serde(rename = "builtins.for_iter")]
    ForIter,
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
            let (id, overlay) = self.compile(interns)?;
            overlay.commit();
            interns.set_frozen_function(self, id);
            Ok(id)
        }
    }

    /// Prepares an unpublished implementation using this session's intern IDs.
    /// The caller publishes the overlay before installing its frame.
    fn compile(self, interns: &Interns) -> RunResult<(FunctionId, CompileInterns<'_>)> {
        let mut overlay = CompileInterns::new(interns);
        let index = overlay.functions_len();
        let source = match self {
            Self::ForIter => {
                let id = compile_iteration_catcher(&mut overlay)?;
                return Ok((id, overlay));
            }
            Self::FunctoolsReduce => functools::REDUCE_SOURCE,
            Self::Iter => iter::ITER_SOURCE,
            Self::List => list::LIST_SOURCE,
            Self::Tuple => tuple::TUPLE_SOURCE,
            Self::Set => set::SET_SOURCE,
            Self::Deque => deque::DEQUE_SOURCE,
            Self::Dict => dict::DICT_SOURCE,
            Self::Bytes => bytes::BYTES_SOURCE,
            Self::Counter => collections::COUNTER_SOURCE,
            Self::DefaultDict => collections::DEFAULTDICT_SOURCE,
            Self::FrozenSet => set::FROZENSET_SOURCE,
            Self::LruCacheMiss => lru_cache::CACHE_MISS_SOURCE,
            Self::NextDefault => next::NEXT_DEFAULT_SOURCE,
            Self::GetAnnotations => typing::GET_ANNOTATIONS_SOURCE,
            Self::ForwardRefEvaluate => forward_ref::EVALUATE_SOURCE,
            Self::ClassAnnotations => annotations::CLASS_ANNOTATIONS_SOURCE,
            Self::DescriptorBindCall => descriptor::BIND_CALL_SOURCE,
            Self::DescriptorCall => descriptor::CALL_SOURCE,
            Self::DescriptorMutation => descriptor::MUTATION_SOURCE,
            Self::DescriptorDiscard => descriptor::DISCARD_SOURCE,
            Self::DescriptorNames => descriptor::NAMES_SOURCE,
            Self::DescriptorGetattr => descriptor::GETATTR_SOURCE,
            Self::DescriptorMatch => descriptor::MATCH_SOURCE,
            Self::DescriptorMatchClass => descriptor::MATCH_CLASS_SOURCE,
            Self::DescriptorHasattr => descriptor::HASATTR_SOURCE,
            Self::MapInit => map_filter::MAP_INIT_SOURCE,
            Self::MapNext => map_filter::LEGACY_MAP_NEXT_SOURCE,
            Self::ParallelNext => map_filter::PARALLEL_NEXT_SOURCE,
            Self::FilterInit => map_filter::FILTER_INIT_SOURCE,
            Self::FilterNext => map_filter::FILTER_NEXT_SOURCE,
            Self::ReSub => re::SUB_SOURCE,
            Self::EnumerateNext => map_filter::ENUMERATE_NEXT_SOURCE,
            Self::EnumerateInit => enumerate::ENUMERATE_INIT_SOURCE,
            Self::CallableIterNext => callable_iterator::CALLABLE_ITER_NEXT_SOURCE,
            Self::ReverseInit => map_filter::reverse::REVERSE_INIT_SOURCE,
            Self::ReverseNext => map_filter::reverse::REVERSE_NEXT_SOURCE,
            Self::Quantify => all::SOURCE,
            Self::Extremum => min_max::SOURCE,
            Self::Sum => sum::SOURCE,
            Self::Sorted => sorted::SOURCE,
            Self::SortedKeys => sorted::KEYS_SOURCE,
            Self::TruthTest => truth::SOURCE,
            Self::FilterTruth => map_filter::FILTER_TRUTH_SOURCE,
            Self::ItertoolsSetup => itertools::SETUP_SOURCE,
            Self::ItertoolsPairwise => suspended::PAIRWISE,
            Self::ItertoolsCompress => suspended::COMPRESS,
            Self::ItertoolsIslice => suspended::ISLICE,
            Self::ItertoolsChain => suspended::CHAIN,
            Self::ItertoolsCycle => suspended::CYCLE,
            Self::ItertoolsPredicate => suspended::PREDICATE,
            Self::ItertoolsStarMap => suspended::STARMAP,
            Self::ItertoolsAccumulate => suspended::ACCUMULATE,
            Self::ItertoolsBatched => suspended::BATCHED,
            Self::ItertoolsZipLongest => suspended::ZIP_LONGEST,
            Self::ItertoolsTee => tee::SOURCE,
            Self::ItertoolsGroupBy => groupby::SOURCE,
        };
        let mut globals = NameMap::new();
        let parsed =
            parse_with_interner(source, "<monty-frozen>", &mut overlay, false).map_err(|e| e.into_run_error(source))?;
        let nodes =
            prepare_with_existing_names(parsed.nodes, &overlay, &mut globals).map_err(|e| e.into_run_error(source))?;
        Compiler::compile_module(&nodes, &mut overlay, &globals, CompileOptions::default(), false)
            .map_err(|e| e.into_run_error(source))?;
        assert_eq!(
            overlay.functions_len(),
            index + 1,
            "frozen source must define one function"
        );
        assert_eq!(
            globals.len(),
            1,
            "frozen source must take its dependencies as arguments"
        );
        // Successful compilation checked the bytecode's function-ID limit.
        let id = FunctionId::from_index(u16::try_from(index).expect("compiled function ID fits u16"));
        Ok((id, overlay))
    }
}

/// Native primitives passed directly to internal Python functions.
/// These identities and their signatures are part of the captured bytecode's ABI.
#[monty_macros::explicit_discriminants(checksum = 0x172f_c820_7258_be46)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::Display)]
#[strum(serialize_all = "snake_case")]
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
    /// Build a map from already-acquired source iterators.
    BuildMap = 8,
    /// Build a filter from an already-acquired source iterator.
    BuildFilter = 9,
    /// Raise a strict map's length-mismatch error.
    MapLengthError = 10,
    /// Exit the loop beneath a deferred advancement's catcher, without pushing an item.
    EndForIter = 11,
    /// Resolve an attribute for a frozen continuation.
    GetAttribute = 12,
    /// Bind a descriptor to a checked instance and owner.
    BindDescriptor = 13,
    /// Resolve the next __set_name__ hook.
    SetNameLookup = 14,
    /// Validate descriptor-provided pattern metadata.
    MatchClassNames = 15,
    /// Run __init_subclass__ after descriptor name hooks.
    InitSubclass = 16,
    /// Append an integer to the buffer used by the bytes constructor.
    AppendByte = 17,
    BuildZip = 18,
    PackZip = 19,
    ZipLengthError = 20,
    BuildEnumerate = 21,
    EnumerateItem = 22,
    ReverseLen = 23,
    BuildReverse = 24,
    ReverseGetItem = 25,
    ReverseAdvance = 26,
    CallableIterFinish = 27,
    CallableIterCheck = 28,
    EnumerateIndex = 29,
    EnumerateValidateIndex = 30,
    ExtremumWins = 31,
    ExtremumEmpty = 32,
    SumStart = 33,
    SumPush = 34,
    SumFinish = 35,
    SortedPrepare = 36,
    SortedFinish = 37,
    ItertoolsSetup = 38,
    ItertoolsIncompleteBatch = 39,
    ItertoolsTeeStore = 40,
    ItertoolsGroupByCheck = 41,
    ItertoolsGroupByStore = 42,
    TruthTest = 43,
    TruthCall = 44,
    TruthValidate = 45,
}

/// Dispatches private helpers using the same argument ownership rules as public natives.
pub(crate) fn call_helper(function: FrozenFunctions, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    match function {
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
        FrozenFunctions::ValidateIterator => iter::call_validate_iterator(args, vm).map(CallResult::Value),
        FrozenFunctions::BuildMap => map_filter::build_map(args, vm).map(CallResult::Value),
        FrozenFunctions::BuildFilter => map_filter::build_filter(args, vm).map(CallResult::Value),
        FrozenFunctions::EndForIter => vm.end_for_iter(args),
        FrozenFunctions::MapLengthError => map_filter::adaptor_length_error("map", args, vm).map(CallResult::Value),
        FrozenFunctions::ZipLengthError => map_filter::adaptor_length_error("zip", args, vm).map(CallResult::Value),
        FrozenFunctions::BuildZip => map_filter::build_zip(args, vm).map(CallResult::Value),
        FrozenFunctions::PackZip => map_filter::pack_zip(args, vm).map(CallResult::Value),
        FrozenFunctions::BuildEnumerate => map_filter::build_enumerate(args, vm).map(CallResult::Value),
        FrozenFunctions::EnumerateItem => map_filter::enumerate_item(args, vm).map(CallResult::Value),
        FrozenFunctions::ReverseLen => map_filter::reverse::call_len(args, vm),
        FrozenFunctions::BuildReverse => map_filter::reverse::build(args, vm).map(CallResult::Value),
        FrozenFunctions::ReverseGetItem => map_filter::reverse::call_getitem(args, vm),
        FrozenFunctions::ReverseAdvance => map_filter::reverse::advance(args, vm).map(CallResult::Value),
        FrozenFunctions::CallableIterFinish => callable_iterator::finish(args, vm).map(CallResult::Value),
        FrozenFunctions::CallableIterCheck => callable_iterator::check(args, vm).map(CallResult::Value),
        FrozenFunctions::EnumerateIndex => enumerate::call_index(args, vm),
        FrozenFunctions::EnumerateValidateIndex => enumerate::validate_index(args, vm).map(CallResult::Value),
        FrozenFunctions::ExtremumWins => min_max::wins(args, vm).map(CallResult::Value),
        FrozenFunctions::ExtremumEmpty => min_max::empty(args, vm).map(CallResult::Value),
        FrozenFunctions::SumStart => sum::start(args, vm).map(CallResult::Value),
        FrozenFunctions::SumPush => sum::push(args, vm).map(CallResult::Value),
        FrozenFunctions::SumFinish => sum::finish(args, vm).map(CallResult::Value),
        FrozenFunctions::SortedPrepare => sorted::prepare(args, vm),
        FrozenFunctions::SortedFinish => sorted::finish(args, vm).map(CallResult::Value),
        FrozenFunctions::ItertoolsSetup => itertools::finish_setup(args, vm).map(CallResult::Value),
        FrozenFunctions::ItertoolsIncompleteBatch => suspended::incomplete_batch(args, vm),
        FrozenFunctions::ItertoolsTeeStore => tee::store(args, vm).map(CallResult::Value),
        FrozenFunctions::ItertoolsGroupByCheck => groupby::check(args, vm).map(CallResult::Value),
        FrozenFunctions::ItertoolsGroupByStore => groupby::store(args, vm).map(CallResult::Value),
        FrozenFunctions::TruthTest => truth::test(args, vm),
        FrozenFunctions::TruthCall => truth::call(args, vm),
        FrozenFunctions::TruthValidate => truth::validate(args, vm).map(CallResult::Value),
    }
}
