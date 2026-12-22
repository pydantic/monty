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
    builtins::next,
    bytecode::{CallResult, Compiler, VM, compile_iteration_catcher},
    exception_private::RunResult,
    intern::{CompileInterns, FunctionId, Interns},
    modules::{collections, functools, itertools, re, typing},
    name_map::NameMap,
    parse::parse_with_interner,
    prepare::prepare_with_existing_names,
    truthiness,
    types::{
        bytes, deque, descriptor, dict, forward_ref, generic_alias,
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
    /// Acquire a map's sources without consuming them.
    #[serde(rename = "builtins.map")]
    MapInit,
    /// Advance a map's sources and call its callback once.
    #[serde(rename = "builtins.map_next")]
    MapNext,
    /// Acquire a filter's source without testing its predicate.
    #[serde(rename = "builtins.filter")]
    FilterInit,
    /// Search a filter's source for its next accepted item.
    #[serde(rename = "builtins.filter_next")]
    FilterNext,
    ItertoolsSetup,
    ItertoolsPairwise,
    ItertoolsCompress,
    ItertoolsIslice,
    ItertoolsChain,
    ItertoolsCycle,
    ItertoolsPredicate,
    ItertoolsStarMap,
    ItertoolsAccumulate,
    ItertoolsBatched,
    ItertoolsZipLongest,
    ItertoolsTee,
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
    /// Validate a user length after both length and index hooks return.
    #[serde(rename = "builtins.len")]
    Len,
    /// Resolve and run a user truth hook with length fallback.
    #[serde(rename = "builtins.bool")]
    Bool,
    /// Test the result of the length slot when there is no boolean slot.
    #[serde(rename = "builtins.len_truth")]
    LenTruth,
    /// Negate a suspendable truth test.
    #[serde(rename = "builtins.not")]
    Not,
    /// Validate the result of a user index hook.
    #[serde(rename = "builtins.index")]
    Index,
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
            Self::Len => truthiness::LEN_SOURCE,
            Self::Bool => truthiness::BOOL_SOURCE,
            Self::LenTruth => truthiness::LEN_TRUTH_SOURCE,
            Self::Index => truthiness::INDEX_SOURCE,
            Self::Not => truthiness::NOT_SOURCE,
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
            Self::MapNext => map_filter::MAP_NEXT_SOURCE,
            Self::FilterInit => map_filter::FILTER_INIT_SOURCE,
            Self::FilterNext => map_filter::FILTER_NEXT_SOURCE,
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
            Self::ReSub => re::SUB_SOURCE,
        };
        let mut globals = NameMap::new();
        let parsed =
            parse_with_interner(source, "<monty-frozen>", &mut overlay, false).map_err(|e| e.into_run_error(source))?;
        let nodes =
            prepare_with_existing_names(parsed.nodes, &overlay, &mut globals).map_err(|e| e.into_run_error(source))?;
        Compiler::compile_module(&nodes, &mut overlay, &globals, CompileOptions::default(), false)
            // drop-lint: ignore drop bytecode::code::Code — TODO: triage refcount finding.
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
        // drop-lint: ignore drop intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
    }
}

/// Native primitives passed directly to internal Python functions.
/// These identities and their signatures are part of the captured bytecode's ABI.
#[monty_macros::explicit_discriminants(checksum = 0xbe9a_c427_5682_48b5)]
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
    /// Complete and validate an index conversion without narrowing its magnitude.
    Index = 19,
    /// Check a coerced length's sign and range.
    ValidateLength = 23,
    /// Require a boolean result from `__bool__`.
    ValidateBool = 24,
    /// Require an integer result from `__index__`.
    ValidateIndex = 25,
    /// Resolve and bind a class-only truth, length, or index hook.
    BindTruthHook = 26,
    /// Invoke a bound truth hook, treating `None` as an opt-out.
    InvokeBoolHook = 27,
    ItertoolsSetup = 45,
    ItertoolsIncompleteBatch = 46,
    ItertoolsTeeStore = 47,
    ItertoolsGroupByCheck = 48,
    ItertoolsGroupByStore = 49,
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
        FrozenFunctions::BindTruthHook
        | FrozenFunctions::InvokeBoolHook
        | FrozenFunctions::Index
        | FrozenFunctions::ValidateLength
        | FrozenFunctions::ValidateBool
        | FrozenFunctions::ValidateIndex => truthiness::call_helper(function, args, vm),
        FrozenFunctions::BuildMap => map_filter::build_map(args, vm).map(CallResult::Value),
        FrozenFunctions::BuildFilter => map_filter::build_filter(args, vm).map(CallResult::Value),
        FrozenFunctions::ItertoolsSetup => itertools::finish_setup(args, vm).map(CallResult::Value),
        FrozenFunctions::ItertoolsIncompleteBatch => suspended::incomplete_batch(args, vm),
        FrozenFunctions::ItertoolsTeeStore => tee::store(args, vm).map(CallResult::Value),
        FrozenFunctions::ItertoolsGroupByCheck => groupby::check(args, vm).map(CallResult::Value),
        FrozenFunctions::ItertoolsGroupByStore => groupby::store(args, vm).map(CallResult::Value),
        FrozenFunctions::EndForIter => vm.end_for_iter(args),
        FrozenFunctions::MapLengthError => map_filter::map_length_error(args, vm).map(CallResult::Value),
    }
}
