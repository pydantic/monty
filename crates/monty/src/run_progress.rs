//! This module defines the public types returned by [`MontyRun::start()`](crate::MontyRun::start)
//! and their resume methods. Each variant of [`RunProgress`] wraps a dedicated struct
//! (`FunctionCall`, `OsCall`, `NameLookup`, `ResolveFutures`) that carries only the
//! fields and resume methods relevant to that suspension point.
//!
//! The internal [`Snapshot`] type is `pub(crate)` — callers interact exclusively with
//! the per-variant structs.

use std::{mem, sync::Arc};

use monty_types::{
    CallArgs, ExcType, InvalidInputError, MontyException, MontyObject, MontyUuid, OsFunctionCall, PrintWriter,
    ResourceTracker, SourceRange,
};

#[cfg(feature = "cancellation-test-hooks")]
use crate::cancellation_test_hooks;
use crate::{
    asyncio::CallId,
    bytecode::{ExecutionState, FrameExit, PendingImport, PendingLookupEffect, SuspendedExecution, VM, VMSnapshot},
    defer_drop_mut,
    exception_private::{ExcTypeExt, RunError, RunResult, SimpleException},
    heap::{DropGuard, DropWithContext, TrackedHeap},
    object_bridge::{ExportError, MontyObjectExt},
    os_dispatch::{PendingEffect, PostConversionEffect, SleepDestination, release_pending_effect},
    run::Executor,
    value::Value,
};

// ---------------------------------------------------------------------------
// RunProgress enum
// ---------------------------------------------------------------------------

/// Result of a single step of iterative execution.
///
/// Each variant wraps a dedicated struct that owns the execution state and
/// exposes only the resume methods relevant to that suspension reason.
/// Deserialization requires trusted, unmodified state; see [`crate::Dump::load`].
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum RunProgress {
    /// Execution paused at an external function call, or a method call on a
    /// host object (`object_id` set).
    FunctionCall(FunctionCall),
    /// Execution paused for an OS-level operation (filesystem, network, etc.).
    OsCall(OsCall),
    /// All async tasks are blocked waiting for external futures to resolve.
    ResolveFutures(ResolveFutures),
    /// Execution paused for an unresolved name lookup.
    NameLookup(NameLookup),
    /// Execution completed with a final result.
    Complete(MontyObject),
}

impl RunProgress {
    /// Consumes the progress and returns the [`FunctionCall`] struct if this is a function call.
    #[must_use]
    pub fn into_function_call(self) -> Option<FunctionCall> {
        match self {
            Self::FunctionCall(call) => Some(call),
            _ => None,
        }
    }

    /// Consumes the progress and returns the [`OsCall`] struct if this is an OS call.
    #[must_use]
    pub fn into_os_call(self) -> Option<OsCall> {
        match self {
            Self::OsCall(call) => Some(call),
            _ => None,
        }
    }

    /// Consumes the progress and returns the final value if execution completed.
    #[must_use]
    pub fn into_complete(self) -> Option<MontyObject> {
        match self {
            Self::Complete(value) => Some(value),
            _ => None,
        }
    }

    /// Consumes the progress and returns the [`ResolveFutures`] struct.
    #[must_use]
    pub fn into_resolve_futures(self) -> Option<ResolveFutures> {
        match self {
            Self::ResolveFutures(state) => Some(state),
            _ => None,
        }
    }

    /// Consumes the progress and returns the [`NameLookup`] struct.
    #[must_use]
    pub fn into_name_lookup(self) -> Option<NameLookup> {
        match self {
            Self::NameLookup(lookup) => Some(lookup),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// FunctionCall
// ---------------------------------------------------------------------------

/// Execution paused at an external function call or dataclass method call.
///
/// The host can choose how to handle this:
/// - **Sync resolution**: Call [`resume`](Self::resume) to push the result and continue.
/// - **Async resolution**: Call [`resume_pending`](Self::resume_pending) to push an `ExternalFuture` and continue.
///
/// When using async resolution, the code continues and may `await` the future later.
/// If the future isn't resolved when awaited, execution yields with [`ResolveFutures`].
///
/// When `object_id` is set, this represents a method call on a host-backed
/// object (construction of a host class is a `__call__` method call): route
/// it to the host object with that uuid — the receiver is NOT in `args`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct FunctionCall {
    /// The name of the function or method being called.
    pub function_name: String,
    /// The arguments: one arena holding every positional and keyword value.
    pub args: CallArgs,
    /// Unique identifier for this call (used for async correlation).
    pub call_id: u32,
    /// Uuid of the routed receiver — an instance, or a class type (a
    /// classmethod call, or construction spelled `__call__`); `None` for
    /// plain external function calls.
    pub object_id: Option<MontyUuid>,
    /// The host may await a coroutine and answer with [`Self::resume_eager`].
    pub allow_eager_await: bool,
    /// Where the call expression is in the source.
    pub position: SourceRange,
    /// Internal execution snapshot.
    snapshot: Snapshot,
}

impl FunctionCall {
    /// Returns a mutable reference to the resource tracker.
    ///
    /// This allows modifying resource limits between execution phases,
    /// e.g. setting a time limit before resuming after an external function call.
    pub fn tracker_mut(&mut self) -> &mut ResourceTracker {
        &mut self.snapshot.heap.tracker
    }

    /// Returns the resource tracker while execution is suspended.
    #[must_use]
    pub fn tracker(&self) -> &ResourceTracker {
        &self.snapshot.heap.tracker
    }

    /// Resumes execution with the return value or exception from the external function.
    ///
    /// Consumes self and returns the next execution progress.
    ///
    /// # Arguments
    /// * `result` — The return value, exception, or pending future marker.
    /// * `print` — Writer for `print()` output.
    pub fn resume(
        self,
        result: impl Into<ExtFunctionResult>,
        print: PrintWriter<'_>,
    ) -> Result<RunProgress, MontyException> {
        self.snapshot.run(result.into(), print)
    }

    /// Resumes execution by pushing an `ExternalFuture` instead of a concrete value.
    ///
    /// This is the async resolution pattern: the host continues execution with a
    /// pending future. The code can then `await` this future later. If the code
    /// awaits the future before it's resolved, execution will yield with
    /// [`RunProgress::ResolveFutures`].
    ///
    /// Uses `self.call_id` internally — no need to pass it again.
    ///
    /// # Arguments
    /// * `print` — Writer for print output.
    pub fn resume_pending(self, print: PrintWriter<'_>) -> Result<RunProgress, MontyException> {
        self.snapshot.run(ExtFunctionResult::Future(self.call_id), print)
    }

    /// Resumes with a settled coroutine, preserving its awaitable value and exception timing.
    /// Only use when [`Self::allow_eager_await`] is true; synchronous returns use [`Self::resume`].
    pub fn resume_eager(
        self,
        result: Result<MontyObject, MontyException>,
        print: PrintWriter<'_>,
    ) -> Result<RunProgress, MontyException> {
        self.snapshot.run_inner(
            result.map_or_else(ExtFunctionResult::Error, ExtFunctionResult::Return),
            Some(self.call_id),
            print,
        )
    }

    /// Aborts the feed with an uncatchable exception; see [`OsCall::abort`].
    pub fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<RunProgress, MontyException> {
        self.snapshot.abort(exc, print)
    }
}

// ---------------------------------------------------------------------------
// OsCall
// ---------------------------------------------------------------------------

/// Execution paused for an OS-level operation.
///
/// The host should execute the OS operation (filesystem, network, etc.) and
/// call `resume(return_value, print)` to provide the result and continue.
///
/// This enables sandboxed execution where the interpreter never directly performs I/O.
///
/// `function_call` is a tagged [`OsFunctionCall`] whose variants carry the
/// typed args directly. Host bindings that need a generic
/// `(positional, keyword)` `MontyObject` view can call [`OsFunctionCall::to_args`]
/// (the public projection method).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct OsCall {
    /// Typed OS-call dispatch value (variant + args).
    pub function_call: OsFunctionCall,
    /// Unique identifier for this call (used for async correlation).
    pub call_id: u32,
    /// The host may await its wait and answer with [`Self::resume_eager`].
    /// Only ever true for `asyncio.sleep`, the one call a future may answer.
    pub allow_eager_await: bool,
    /// Where the call expression is in the source.
    pub position: SourceRange,
    /// Internal execution snapshot.
    snapshot: Snapshot,
}

impl OsCall {
    /// Creates a new `OsCall` from its parts.
    fn new(
        function_call: OsFunctionCall,
        call_id: u32,
        allow_eager_await: bool,
        position: SourceRange,
        snapshot: Snapshot,
    ) -> Self {
        Self {
            function_call,
            call_id,
            allow_eager_await,
            position,
            snapshot,
        }
    }

    /// Resumes execution with the OS call result.
    ///
    /// # Arguments
    /// * `result` — The return value or exception from the OS operation.
    /// * `print` — Writer for `print()` output.
    pub fn resume(
        self,
        result: impl Into<ExtFunctionResult>,
        print: PrintWriter<'_>,
    ) -> Result<RunProgress, MontyException> {
        self.snapshot.run(result.into(), print)
    }

    /// Dispatches the call to `handler` and resumes execution with its result.
    ///
    /// `handler` receives the [`OsFunctionCall`] by value, so large
    /// `WriteText` / `WriteBytes` payloads move into the host without
    /// cloning. Prefer this over reading [`Self::function_call`] and calling
    /// [`Self::resume`] separately when the handler consumes the call.
    pub fn resume_with(
        self,
        print: PrintWriter<'_>,
        handler: impl FnOnce(OsFunctionCall) -> ExtFunctionResult,
    ) -> Result<RunProgress, MontyException> {
        let result = handler(self.function_call);
        self.snapshot.run(result, print)
    }

    /// Resumes with the wait already performed, as [`FunctionCall::resume_eager`]
    /// does for a settled coroutine: the `await` that follows finds the sleep
    /// settled without a `ResolveFutures` round trip. Only use when
    /// [`Self::allow_eager_await`] is true.
    pub fn resume_eager(
        self,
        result: Result<MontyObject, MontyException>,
        print: PrintWriter<'_>,
    ) -> Result<RunProgress, MontyException> {
        self.snapshot.run_inner(
            result.map_or_else(ExtFunctionResult::Error, ExtFunctionResult::Return),
            Some(self.call_id),
            print,
        )
    }

    /// Ends the feed by raising `exc` uncatchably at the suspended call.
    ///
    /// The exception builds a traceback but bypasses sandbox handlers. Pending
    /// file effects roll back. Always returns `Err`.
    pub fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<RunProgress, MontyException> {
        self.snapshot.abort(exc, print)
    }

    /// Returns a mutable reference to the resource tracker.
    ///
    /// Exposed only under `test-hooks` for integration tests that adjust limits
    /// while the VM is suspended at an OS call.
    #[cfg(feature = "test-hooks")]
    pub fn tracker_mut(&mut self) -> &mut ResourceTracker {
        &mut self.snapshot.heap.tracker
    }

    /// Returns the resource tracker while execution is suspended.
    #[must_use]
    pub fn tracker(&self) -> &ResourceTracker {
        &self.snapshot.heap.tracker
    }
}

// ---------------------------------------------------------------------------
// NameLookup
// ---------------------------------------------------------------------------

/// Where a resumed name-lookup value lands, and what an `Undefined` answer
/// raises.
///
/// `Namespace` is the classic global/local lookup (the value is cached in the
/// slot, `Undefined` raises `NameError`). `Instance` is a lazy attribute
/// lookup on a host class instance: the value becomes the result of the
/// attribute expression — never cached, so every access re-consults the host —
/// and `Undefined` raises `AttributeError` naming the real class.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum LookupScope {
    /// Plain global/local name — cache into the namespace slot.
    Namespace {
        /// The namespace slot where the resolved value should be cached.
        namespace_slot: u16,
        /// Whether this is a global slot or a local/function slot.
        is_global: bool,
    },
    /// Lazy attribute on a host-backed object (instance or class type).
    Attr {
        /// Host identity of the object whose attribute is read.
        object_id: MontyUuid,
        /// Class name captured at suspension for the AttributeError message.
        class_name: String,
        /// True for a class type receiver — selects CPython's
        /// `type object '...' has no attribute ...` message.
        type_object: bool,
    },
}

impl LookupScope {
    /// The receiver uuid when this is a lazy attribute lookup.
    pub(crate) fn object_id(&self) -> Option<MontyUuid> {
        match self {
            Self::Namespace { .. } => None,
            Self::Attr { object_id, .. } => Some(*object_id),
        }
    }
}

/// Execution paused for an unresolved name lookup, or — when
/// [`object_id`](Self::object_id) is set — a lazy attribute lookup on a
/// host-backed object.
///
/// The host should check if the name corresponds to a known external function,
/// value, or instance attribute. Call [`resume`](Self::resume) with
/// [`NameLookupResult::Value`] to continue, [`NameLookupResult::Undefined`]
/// to raise `NameError` (plain lookups) / `AttributeError` (instance lookups),
/// or [`NameLookupResult::Error`] to raise a host exception in the sandbox.
///
/// The namespace slot and scope are managed internally — the host only needs to
/// provide the name resolution result.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct NameLookup {
    /// The name being looked up.
    pub name: String,
    /// Where the name (or attribute access) is in the source.
    pub position: SourceRange,
    /// Where the resolved value lands (namespace slot or instance attribute).
    scope: LookupScope,
    /// Internal execution snapshot.
    snapshot: Snapshot,
}

impl NameLookup {
    /// Creates a new `NameLookup` from its parts.
    fn new(name: String, position: SourceRange, scope: LookupScope, snapshot: Snapshot) -> Self {
        Self {
            name,
            position,
            scope,
            snapshot,
        }
    }

    /// Host identity of the receiver for a lazy attribute lookup; `None` for
    /// a plain global/local name lookup.
    #[must_use]
    pub fn object_id(&self) -> Option<MontyUuid> {
        self.scope.object_id()
    }

    /// Returns the resource tracker while execution is suspended.
    #[must_use]
    pub fn tracker(&self) -> &ResourceTracker {
        &self.snapshot.heap.tracker
    }

    /// Aborts the feed with an uncatchable exception; see [`OsCall::abort`].
    pub fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<RunProgress, MontyException> {
        self.snapshot.abort(exc, print)
    }

    /// Resumes execution after name resolution.
    ///
    /// For a plain lookup, caches the resolved value in the appropriate slot
    /// (globals or stack) before pushing it, and `Undefined` raises
    /// `NameError`. For an instance attribute lookup, the value is pushed as
    /// the attribute expression's result (never cached), and `Undefined`
    /// raises `AttributeError`. `Error` raises the host's exception in the
    /// sandbox, bypassing any `hasattr()` / `getattr()` default.
    ///
    /// # Arguments
    /// * `result` — The resolved value, [`Undefined`](NameLookupResult::Undefined), or a host exception.
    /// * `print` — Writer for print output.
    pub fn resume(
        self,
        result: impl Into<NameLookupResult>,
        print: PrintWriter<'_>,
    ) -> Result<RunProgress, MontyException> {
        let result = result.into();

        let Snapshot {
            heap,
            executor,
            vm_state: snapshot_vm_state,
        } = self.snapshot;
        let scope = self.scope;
        let name = self.name;

        resume_run(executor, snapshot_vm_state, heap, print, |vm| {
            resume_host_lookup(vm, result, &scope, &name)
        })
    }
}

/// Converts a host lookup result and resumes the suspended lookup.
pub(crate) fn resume_host_lookup(
    vm: &mut VM<'_>,
    result: NameLookupResult,
    scope: &LookupScope,
    name: &str,
) -> RunResult<FrameExit> {
    let answer = LookupAnswer::new(result, vm);
    let effect = vm.pending_lookup_effect.take();
    resume_lookup(vm, answer, effect, scope, name)
}

/// A host's [`NameLookupResult`] in interpreter terms, ready for
/// [`resume_lookup`].
enum LookupAnswer {
    /// The host served this value.
    Value(Value),
    /// The name / attribute does not exist.
    Undefined,
    /// Resolving it failed — a host exception, or a value the heap could not
    /// take — to be raised in the sandbox where the lookup suspended.
    Error(RunError),
}

impl LookupAnswer {
    /// Converts the host's answer while the VM is alive.
    ///
    /// A value the heap cannot take becomes an in-sandbox error with the
    /// mapping [`VM::resume`] applies to external call results: a resource
    /// limit raises `MemoryError`, an unconvertible object `RuntimeError`.
    pub(crate) fn new(result: NameLookupResult, vm: &mut VM<'_>) -> Self {
        match result {
            NameLookupResult::Value(obj) => match obj.to_value(vm) {
                Ok(value) => Self::Value(value),
                Err(InvalidInputError::Resource(err)) => Self::Error(err.into()),
                Err(other @ InvalidInputError::InvalidType(_)) => Self::Error(
                    SimpleException::new(
                        ExcType::RuntimeError,
                        Some(format!("invalid name lookup result: {other}")),
                    )
                    .into(),
                ),
            },
            NameLookupResult::Undefined => Self::Undefined,
            NameLookupResult::Error(exc) => Self::Error(exc.into()),
        }
    }
}

/// Resumes a suspended lookup with the host's answer and runs on.
///
/// `effect` is the `hasattr()` / `getattr()` default armed for the lookup, if
/// any. An error is raised as-is, dropping the effect — CPython only swallows
/// `AttributeError` there, and the host reported something else. A served
/// value or `Undefined` goes through the effect when one is armed; otherwise
/// the value is pushed (a namespace lookup also caches it in its slot), or
/// `Undefined` raises the `NameError` / `AttributeError` an unanswered
/// lookup gets.
fn resume_lookup(
    vm: &mut VM<'_>,
    answer: LookupAnswer,
    effect: Option<PendingLookupEffect>,
    scope: &LookupScope,
    name: &str,
) -> RunResult<FrameExit> {
    let value = match (answer, effect) {
        (LookupAnswer::Error(err), effect) => {
            effect.drop_with(vm);
            let error = import_from_error(err, name, vm);
            return vm.resume_with_exception(error);
        }
        (LookupAnswer::Value(value), Some(effect)) => effect.apply(Some(value), vm),
        (LookupAnswer::Undefined, Some(effect)) => effect.apply(None, vm),
        (LookupAnswer::Value(value), None) => {
            if let LookupScope::Namespace {
                namespace_slot,
                is_global,
            } = scope
            {
                // Cache the resolved value in the appropriate slot
                let slot_idx = *namespace_slot as usize;
                let cloned = value.clone_with_heap(vm);
                let slot = if *is_global {
                    &mut vm.globals[slot_idx]
                } else {
                    let stack_base = vm.current_stack_base();
                    &mut vm.stack[stack_base + slot_idx]
                };
                let old = mem::replace(slot, cloned);
                old.drop_with(vm);
            }
            value
        }
        (LookupAnswer::Undefined, None) => {
            let error = import_from_error(undefined_lookup_error(scope, name), name, vm);
            return vm.resume_with_exception(error);
        }
    };
    vm.push(value);
    vm.run_external()
}

/// Converts missing import attributes to `ImportError` for `from` imports or
/// `ModuleNotFoundError` for dotted modules, matching synchronous loads.
/// Other errors and non-import lookups pass through unchanged.
fn import_from_error(err: RunError, name: &str, vm: &mut VM<'_>) -> RunError {
    let RunError::Exc(exc) = &err else {
        return err;
    };
    if exc.exc.exc_type() != ExcType::AttributeError {
        return err;
    }
    if let Some(module) = vm.suspended_import_from() {
        err.drop_with(vm);
        ExcType::cannot_import_name(name, vm.interns.get_str(module), None)
    } else if let Some(path) = vm.suspended_submodule() {
        err.drop_with(vm);
        ExcType::module_not_found_error(vm.interns.get_str(path), None)
    } else {
        err
    }
}

/// Answers every lookup exit no host will serve — the non-iterative paths —
/// as `Undefined`, running on until execution reaches some other exit.
///
/// An armed `hasattr()` / `getattr()` effect yields `False` / its default; a
/// bare name or attribute read raises `NameError` / `AttributeError` through
/// the VM so the traceback is captured. Any other exit passes through.
pub(crate) fn answer_unserved_lookups(mut result: RunResult<FrameExit>, vm: &mut VM<'_>) -> RunResult<FrameExit> {
    loop {
        let (scope, name, effect) = match result? {
            FrameExit::NameLookup {
                name_id,
                namespace_slot,
                is_global,
            } => {
                let scope = LookupScope::Namespace {
                    namespace_slot,
                    is_global,
                };
                (scope, vm.interns.get_str(name_id).to_owned(), None)
            }
            FrameExit::AttrLookup {
                name,
                class_name,
                object_id,
                type_object,
                effect,
            } => {
                let scope = LookupScope::Attr {
                    object_id,
                    class_name,
                    type_object,
                };
                (scope, name, effect)
            }
            other => return Ok(other),
        };
        result = resume_lookup(vm, LookupAnswer::Undefined, effect, &scope, &name);
    }
}

/// The exception an `Undefined` answer raises: `NameError` for a plain name
/// lookup, `AttributeError` naming the real class for an instance attribute.
fn undefined_lookup_error(scope: &LookupScope, name: &str) -> RunError {
    match scope {
        LookupScope::Namespace { .. } => ExcType::name_error(name).into(),
        LookupScope::Attr {
            class_name,
            type_object: false,
            ..
        } => ExcType::attribute_error(class_name, name),
        LookupScope::Attr {
            class_name,
            type_object: true,
            ..
        } => ExcType::attribute_error_type(class_name, name),
    }
}

// ---------------------------------------------------------------------------
// ResolveFutures
// ---------------------------------------------------------------------------

/// Execution state paused while waiting for external future results.
///
/// Supports incremental resolution — you can provide partial results and Monty
/// will continue running until all tasks are blocked again.
///
/// Use [`pending_call_ids`](Self::pending_call_ids) to see which calls are pending, then call
/// [`resume`](Self::resume) with some or all of the results.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ResolveFutures {
    /// The executor containing compiled code and interns.
    executor: Executor,
    /// Persistent state and suspended VM execution.
    vm_state: SuspendedExecution,
    /// The heap containing all allocated objects.
    #[serde(deserialize_with = "crate::dump_upgrade::names::deserialize_heap")]
    heap: TrackedHeap,
    /// The pending call_ids that this snapshot is waiting on.
    pending_call_ids: Vec<u32>,
    /// Where the main task's blocked `await` is in the source.
    position: SourceRange,
}

impl ResolveFutures {
    /// Creates a new `ResolveFutures` from its parts.
    fn new(
        executor: Executor,
        vm_state: SuspendedExecution,
        heap: TrackedHeap,
        pending_call_ids: Vec<u32>,
        position: SourceRange,
    ) -> Self {
        Self {
            executor,
            vm_state,
            heap,
            pending_call_ids,
            position,
        }
    }

    /// Returns unresolved call IDs for this suspended state.
    #[must_use]
    pub fn pending_call_ids(&self) -> &[u32] {
        &self.pending_call_ids
    }

    /// Returns where the main task's blocked `await` is in the source.
    #[must_use]
    pub fn position(&self) -> &SourceRange {
        &self.position
    }

    /// Returns the resource tracker while execution is suspended.
    #[must_use]
    pub fn tracker(&self) -> &ResourceTracker {
        &self.heap.tracker
    }

    /// Aborts with an uncatchable exception and abandons pending futures.
    pub fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<RunProgress, MontyException> {
        let Self {
            executor,
            vm_state,
            heap,
            ..
        } = self;
        resume_run(executor, vm_state, heap, print, |vm| vm.abort(exc))
    }

    /// Forces a GC cycle against the exact root walk used by the live VM.
    ///
    /// This is test-only support for reproducing GC bugs while execution is
    /// suspended in a `ResolveFutures` snapshot. The method round-trips through
    /// `VM::restore()` and `VM::snapshot()` so the production scheduler/stack root
    /// logic is exercised rather than duplicated in the test.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    #[must_use]
    pub fn __force_gc_for_tests(self) -> Self {
        let Self {
            mut executor,
            vm_state,
            mut heap,
            pending_call_ids,
            position,
        } = self;

        let SuspendedExecution { state, snapshot } = vm_state;
        let mut state_guard = DropGuard::new(state, &mut heap);
        let (state, heap_ref) = state_guard.as_parts_mut();
        let snapshot = heap_ref.with(&mut (&mut executor, state), |reader, (executor, state)| {
            let mut vm = VM::restore(
                snapshot,
                state,
                &mut executor.tables,
                &executor.program,
                reader,
                PrintWriter::Stdout,
            );
            vm.__force_gc_for_tests();
            vm.snapshot()
        });

        Self::new(
            executor,
            SuspendedExecution {
                state: state_guard.into_inner(),
                snapshot,
            },
            heap,
            pending_call_ids,
            position,
        )
    }

    /// Number of tasks still live while this snapshot is suspended.
    ///
    /// Test-only: lets a test assert that a gather child whose external call
    /// failed was dropped rather than left parked forever on a future that
    /// can no longer be resolved.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    #[must_use]
    pub fn __live_task_count_for_tests(&self) -> usize {
        self.vm_state.snapshot.live_task_count()
    }

    /// Resumes execution with results for some or all pending futures.
    ///
    /// **Incremental resolution**: You don't need to provide all results at once.
    /// If you provide a partial list, Monty will:
    /// 1. Mark those futures as resolved
    /// 2. Unblock any tasks waiting on those futures
    /// 3. Continue running until all tasks are blocked again
    /// 4. Return [`ResolveFutures`] with the remaining pending calls
    ///
    /// # Arguments
    /// * `results` — List of `(call_id, result)` pairs. Can be a subset of pending calls.
    /// * `print` — Writer for print output.
    ///
    /// # Errors
    /// Returns [`MontyException`] for unknown IDs. Known settled/revoked IDs are ignored.
    pub fn resume(
        self,
        results: Vec<(u32, ExtFunctionResult)>,
        print: PrintWriter<'_>,
    ) -> Result<RunProgress, MontyException> {
        let Self {
            executor,
            vm_state,
            mut heap,
            pending_call_ids,
            ..
        } = self;

        // Validate the complete batch against live registrations and issued host IDs before mutation.
        let invalid_call_id = results
            .iter()
            .find(|(call_id, _)| !vm_state.snapshot.knows_host_call(*call_id))
            .map(|(call_id, _)| *call_id);

        if let Some(call_id) = invalid_call_id {
            heap.tracker.on_turn_start();
            let SuspendedExecution { state, snapshot } = vm_state;
            let heap = &mut heap;
            defer_drop_mut!(state, heap);
            snapshot.abandon(state, heap);
            return Err(MontyException::runtime_error(format!(
                "unknown call_id {call_id}, expected one of: {pending_call_ids:?}"
            )));
        }
        resume_run(executor, vm_state, heap, print, |vm| {
            vm.resume_with_resolved_futures(results)
        })
    }
}

// ---------------------------------------------------------------------------
// Snapshot (pub(crate))
// ---------------------------------------------------------------------------

/// Internal execution state that can be resumed after suspension.
///
/// This is a `pub(crate)` implementation detail wrapped by the per-variant
/// structs (`FunctionCall`, `OsCall`, `NameLookup`). It is not exposed in the
/// public API.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Snapshot {
    /// The executor containing compiled code and interns.
    pub(crate) executor: Executor,
    /// Persistent state and suspended VM execution.
    pub(crate) vm_state: SuspendedExecution,
    /// The heap containing all allocated objects.
    #[serde(deserialize_with = "crate::dump_upgrade::names::deserialize_heap")]
    pub(crate) heap: TrackedHeap,
}

impl Snapshot {
    /// Continues execution with the return value or exception from the external call.
    pub(crate) fn run(
        self,
        result: impl Into<ExtFunctionResult>,
        print: PrintWriter<'_>,
    ) -> Result<RunProgress, MontyException> {
        self.run_inner(result.into(), None, print)
    }

    /// Shared body of [`Self::run`] and [`FunctionCall::resume_eager`];
    /// `eager_call_id` is set only for the latter.
    fn run_inner(
        self,
        ext_result: ExtFunctionResult,
        eager_call_id: Option<u32>,
        print: PrintWriter<'_>,
    ) -> Result<RunProgress, MontyException> {
        let Self {
            executor,
            vm_state,
            heap,
        } = self;

        resume_run(executor, vm_state, heap, print, |vm| {
            resume_with_result(vm, ext_result, eager_call_id)
        })
    }

    /// Raises `exc` uncatchably at the suspension point.
    pub(crate) fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<RunProgress, MontyException> {
        let Self {
            executor,
            vm_state,
            heap,
        } = self;
        resume_run(executor, vm_state, heap, print, |vm| vm.abort(exc))
    }
}

/// Feeds the host's answer to a paused external or OS call into the restored
/// VM and runs on. Shared by the one-shot and REPL resume paths so both treat
/// every [`ExtFunctionResult`] the same way.
///
/// `eager_call_id` marks a coroutine the host already settled at an eligible
/// `await` (see [`FunctionCall::resume_eager`]): the call's future is
/// registered and resolved in one step, so the `Await` that follows finds it
/// settled without a `ResolveFutures` round trip.
///
/// Calls whose result must be postprocessed before execution continues
/// (`os.chdir`, `Path.iterdir`, `open`) refuse a future: the effect runs in
/// `VM::resume`, which a future bypasses. The future is not registered, so
/// nothing waits on a call id no task will ever await.
pub(crate) fn resume_with_result(
    vm: &mut VM<'_>,
    result: ExtFunctionResult,
    eager_call_id: Option<u32>,
) -> Result<FrameExit, RunError> {
    // An `import` call: armed as the pending effect, or, in a dump written
    // before file imports, named by the suspended `LoadModule`.
    if let Some(pending) = vm.take_pending_import() {
        return vm.resume_import(pending, result, eager_call_id);
    }
    if let Some(module_id) = vm.suspended_import() {
        let pending = PendingImport::top_level(vm.interns.get_str(module_id).to_owned());
        return vm.resume_import(pending, result, eager_call_id);
    }
    // An eager answer and a future both register the call's future; the
    // eager one settles it in the same step.
    let future_call_id = match (&result, eager_call_id) {
        (_, Some(call_id)) => Some(call_id),
        (ExtFunctionResult::Future(call_id), None) => Some(*call_id),
        _ => None,
    };
    match (result, future_call_id) {
        (result, Some(call_id)) => {
            if let Some(name) = vm
                .pending_effect
                .as_ref()
                .and_then(PendingEffect::immediate_result_name)
            {
                return vm.resume_with_exception(
                    SimpleException::new_msg(
                        ExcType::RuntimeError,
                        format!("{name} cannot be answered with a future"),
                    )
                    .into(),
                );
            }
            // The sleeps hand their host answer to the awaitable; no other
            // effect survives a future answer.
            match vm.pending_effect.take() {
                Some(PendingEffect::Post(PostConversionEffect::SleepResult {
                    result,
                    destination: SleepDestination::Value,
                })) => {
                    vm.add_pending_sleep(CallId::new(call_id), result);
                }
                Some(PendingEffect::Post(PostConversionEffect::SleepResult {
                    result,
                    destination: SleepDestination::Wait(wait),
                })) => {
                    result.drop_with(vm);
                    let timer = vm.allocate_pending_future(CallId::new(call_id), None);
                    let wait = vm.install_wait_timer(wait, timer);
                    vm.push(wait);
                }
                effect => {
                    release_pending_effect(effect, vm.heap);
                    vm.add_pending_call(CallId::new(call_id));
                }
            }
            if eager_call_id.is_some() {
                vm.apply_future_results(vec![(call_id, result)])?;
            }
            vm.run_external()
        }
        (ExtFunctionResult::Return(obj), None) => vm.resume(obj),
        (ExtFunctionResult::Error(exc), None) => {
            // A rejected timer counts as a fired timer, not an exception: the
            // wait's timer answer is a wake-up signal on either outcome.
            match vm.pending_effect.take() {
                Some(PendingEffect::Post(PostConversionEffect::SleepResult {
                    result,
                    destination: SleepDestination::Wait(wait),
                })) => {
                    result.drop_with(vm);

                    let timer = vm.settled_awaitable(Value::None);
                    let wait = vm.install_wait_timer(wait, timer);

                    vm.push(wait);
                    vm.run_external()
                }
                effect => {
                    // Other effects have rollback in `resume_with_exception`.
                    vm.pending_effect = effect;
                    vm.resume_with_exception(exc.into())
                }
            }
        }
        (ExtFunctionResult::NotFound(function_name), None) => {
            vm.resume_with_exception(ExtFunctionResult::not_found_exc(&function_name))
        }
        (ExtFunctionResult::ModuleFile(_), None) => vm.resume_with_exception(ExcType::module_file_for_non_import()),
        (ExtFunctionResult::Future(_), None) => unreachable!("a future answer always carries its call id"),
    }
}

/// Resumes a one-shot run, releasing its state unless it suspends again.
fn resume_run(
    mut executor: Executor,
    suspended: SuspendedExecution,
    mut heap: TrackedHeap,
    print: PrintWriter<'_>,
    execute: impl FnOnce(&mut VM<'_>) -> RunResult<FrameExit>,
) -> Result<RunProgress, MontyException> {
    heap.tracker.on_turn_start();
    let SuspendedExecution { state, snapshot } = suspended;
    let mut state_guard = DropGuard::new(state, &mut heap);
    let (state, heap_ref) = state_guard.as_parts_mut();
    let (converted, vm_state) = resume_vm(snapshot, &mut executor, state, heap_ref, print, None, execute);
    let vm_state = vm_state.map(|snapshot| SuspendedExecution {
        state: state_guard.into_inner(),
        snapshot,
    });
    build_run_progress(converted, vm_state, executor, heap)
}

/// Restores a suspended turn and converts its exit before releasing the VM.
/// The caller starts a new turn when needed and owns progress assembly.
pub(crate) fn resume_vm(
    snapshot: VMSnapshot,
    executor: &mut Executor,
    state: &mut ExecutionState,
    heap: &mut TrackedHeap,
    print: PrintWriter<'_>,
    sources: Option<&ahash::AHashMap<String, Arc<str>>>,
    execute: impl FnOnce(&mut VM<'_>) -> Result<FrameExit, RunError>,
) -> (ConvertedExit, Option<VMSnapshot>) {
    heap.with(&mut (executor, state, print), |reader, (executor, state, print)| {
        let mut vm = VM::restore(
            snapshot,
            state,
            &mut executor.tables,
            &executor.program,
            reader,
            print.reborrow(),
        );
        let result = execute(&mut vm);
        let converted = convert_frame_exit(result, &mut vm, |name| match sources {
            Some(sources) => sources.get(name).map(AsRef::as_ref),
            None => Some(&*executor.program.code),
        });
        let vm_state = check_snapshot_from_converted(&converted, vm);
        (converted, vm_state)
    })
}

pub use monty_types::{ExtFunctionResult, NameLookupResult};

/// Crate-internal extension for [`ExtFunctionResult`] (which lives in
/// `monty-types`): builds the interpreter-side `RunError` for a missing
/// external function.
pub(crate) trait ExtFunctionResultExt {
    /// The `NameError` raised when the host reports the function isn't defined.
    fn not_found_exc(function_name: &str) -> RunError {
        ExtFunctionResult::not_found_exception(function_name).into()
    }
}

impl ExtFunctionResultExt for ExtFunctionResult {}

// ---------------------------------------------------------------------------
// handle_vm_result
// ---------------------------------------------------------------------------

/// Pre-converted frame exit data, produced while the VM is still alive.
///
/// This intermediate enum holds `MontyObject`s and `String`s instead of `Value`s
/// and `StringId`s. It exists to separate the conversion phase (needs `&mut VM`)
/// from the snapshot/progress construction phase (needs owned `Heap`).
pub(crate) enum ConvertedExit {
    /// Execution completed with a final result.
    Complete(MontyObject),
    /// External function call, or a host-routed method call (`object_id`
    /// set; construction of a host class is a `__call__` method call).
    FunctionCall {
        function_name: String,
        args: CallArgs,
        call_id: u32,
        object_id: Option<MontyUuid>,
        allow_eager_await: bool,
        /// See [`ReplFunctionCall::is_async`](crate::ReplFunctionCall::is_async).
        is_async: bool,
        /// The call expression.
        position: SourceRange,
    },
    /// OS-level operation.
    OsCall {
        function_call: OsFunctionCall,
        call_id: u32,
        /// See [`OsCall::allow_eager_await`].
        allow_eager_await: bool,
        position: SourceRange,
    },
    /// All async tasks are blocked waiting for external futures.
    ResolveFutures {
        pending_call_ids: Vec<u32>,
        /// The main task's blocked `await`.
        position: SourceRange,
    },
    /// Unresolved name lookup or lazy instance attribute lookup.
    NameLookup {
        name: String,
        scope: LookupScope,
        position: SourceRange,
    },
    /// Runtime error.
    Error(MontyException),
}

impl ConvertedExit {
    /// Returns true if this exit requires a VM snapshot for later resumption.
    pub(crate) fn needs_snapshot(&self) -> bool {
        !matches!(self, Self::Complete(_) | Self::Error(_))
    }
}

/// Converts a `FrameExit` into a `ConvertedExit` while the VM is still alive.
///
/// All `Value` → `MontyObject` and `StringId` → `String` conversions happen here,
/// while the VM (and its heap/interns) are still accessible.
pub(crate) fn convert_frame_exit<'s>(
    result: RunResult<FrameExit>,
    vm: &mut VM<'_>,
    source_for: impl Fn(&str) -> Option<&'s str>,
) -> ConvertedExit {
    // An effect still armed on arrival belongs to an OS call that was answered
    // without consuming it — an eager `resume_with_resolved_futures` never
    // takes it. It can never apply to whatever suspends next, so release it
    // here rather than let it reshape an unrelated result (or leak what it
    // holds when the next OS call overwrites the slot).
    // Arming for *this* exit happens below, after the slot is clear.
    release_pending_effect(vm.pending_effect.take(), vm.heap);
    vm.pending_lookup_effect.take().drop_with(vm.heap);
    // `instruction_ip` still names the opcode that suspended, so the current
    // position is the suspending expression for every exit but `ResolveFutures`.
    #[cfg(feature = "cancellation-test-hooks")]
    let result = if vm.native_cancel_reason().is_some() && matches!(result, Ok(FrameExit::Return(_))) {
        if let Some(fatal) = cancellation_test_hooks::projection_error() {
            if let Ok(FrameExit::Return(value)) = result {
                value.drop_with(vm);
            }
            Err(fatal)
        } else {
            cancellation_test_hooks::prepare_export(vm);
            result
        }
    } else {
        result
    };
    let cancelled = vm.native_cancel_reason().map(str::to_owned);
    if let Some(reason) = cancelled {
        let diagnostic = vm.native_interrupted_error().map_or_else(MontyObject::none, |d| {
            MontyObject::dict([
                (MontyObject::string("type"), MontyObject::string(d.exc_type.to_string())),
                (
                    MontyObject::string("message"),
                    d.message.map_or_else(MontyObject::none, MontyObject::string),
                ),
                (
                    MontyObject::string("message_truncated"),
                    MontyObject::bool(d.message_truncated),
                ),
                (
                    MontyObject::string("representation"),
                    MontyObject::string("metadata-only"),
                ),
            ])
        });
        match result {
            Ok(FrameExit::Return(value)) => {
                return match vm.export_on_clock(|vm| MontyObject::export(value, vm)) {
                    Ok(value) => ConvertedExit::Complete(native_cancel_outcome(
                        reason,
                        value,
                        MontyObject::none(),
                        diagnostic,
                        MontyObject::none(),
                    )),
                    Err(error @ (ExportError::UnsupportedExceptionArgs | ExportError::DepthLimit)) => {
                        let code = match error {
                            ExportError::DepthLimit => "export-depth-limit",
                            _ => "unsupported-value",
                        };
                        ConvertedExit::Complete(native_cancel_outcome(
                            reason,
                            MontyObject::none(),
                            MontyObject::none(),
                            diagnostic,
                            MontyObject::string(code),
                        ))
                    }
                    Err(error) => ConvertedExit::Error(
                        error
                            .into_run_error(vm)
                            .into_python_exception(vm.interns, source_for, vm.heap),
                    ),
                };
            }
            Err(error @ (RunError::UncatchableExc(_) | RunError::Internal(_))) => {
                return ConvertedExit::Error(error.into_python_exception(vm.interns, source_for, vm.heap));
            }
            Err(error) => {
                let error = error.into_python_exception(vm.interns, source_for, vm.heap);
                return ConvertedExit::Complete(native_cancel_outcome(
                    reason,
                    MontyObject::none(),
                    MontyObject::string(error.to_string()),
                    diagnostic,
                    MontyObject::none(),
                ));
            }
            _ => {}
        }
    }
    match result {
        Ok(FrameExit::Return(value)) => match vm.export_on_clock(|vm| MontyObject::export(value, vm)) {
            Ok(value) => ConvertedExit::Complete(value),
            Err(error) => ConvertedExit::Error(
                error
                    .into_run_error(vm)
                    .into_python_exception(vm.interns, source_for, vm.heap),
            ),
        },
        Ok(FrameExit::ExternalCall {
            function_name,
            args,
            call_id,
            is_async,
            ..
        }) => {
            let position = vm.suspension_position();
            let name = function_name;
            let args = match vm.export_on_clock(|vm| args.into_call_args(vm)) {
                Ok(args) => args,
                Err(error) => {
                    return ConvertedExit::Error(
                        error
                            .into_run_error(vm)
                            .into_python_exception(vm.interns, source_for, vm.heap),
                    );
                }
            };
            ConvertedExit::FunctionCall {
                function_name: name,
                args,
                call_id: call_id.raw(),
                object_id: None,
                allow_eager_await: vm.allow_eager_await(),
                is_async,
                position,
            }
        }
        Ok(FrameExit::OsCall {
            function_call,
            call_id,
            effect,
        }) => {
            let position = vm.suspension_position();
            // The point of no return: the call is the host's, so a matching
            // `resume` is guaranteed. Every other destination drops it.
            vm.pending_effect = effect;
            // Only a call a future may answer can be answered eagerly.
            let allow_eager_await = OsFunctionCall::accepts_future(function_call.name()) && vm.allow_eager_await();
            ConvertedExit::OsCall {
                function_call,
                call_id: call_id.raw(),
                allow_eager_await,
                position,
            }
        }
        Ok(FrameExit::MethodCall {
            method_name,
            args,
            call_id,
            object_id,
        }) => {
            let position = vm.suspension_position();
            let name = method_name;
            let args = match vm.export_on_clock(|vm| args.into_call_args(vm)) {
                Ok(args) => args,
                Err(error) => {
                    return ConvertedExit::Error(
                        error
                            .into_run_error(vm)
                            .into_python_exception(vm.interns, source_for, vm.heap),
                    );
                }
            };
            ConvertedExit::FunctionCall {
                function_name: name,
                args,
                call_id: call_id.raw(),
                object_id: Some(object_id),
                allow_eager_await: vm.allow_eager_await(),
                is_async: false,
                position,
            }
        }
        Ok(FrameExit::ResolveFutures(pending_call_ids)) => ConvertedExit::ResolveFutures {
            pending_call_ids: pending_call_ids.iter().map(|id| id.raw()).collect(),
            position: vm.main_task_position(),
        },
        Ok(FrameExit::NameLookup {
            name_id,
            namespace_slot,
            is_global,
        }) => {
            let position = vm.suspension_position();
            let name = vm.interns.get_str(name_id).to_owned();
            ConvertedExit::NameLookup {
                name,
                scope: LookupScope::Namespace {
                    namespace_slot,
                    is_global,
                },
                position,
            }
        }
        Ok(FrameExit::AttrLookup {
            name,
            class_name,
            object_id,
            type_object,
            effect,
        }) => {
            let position = vm.suspension_position();
            // The lookup is the host's now, so a `resume` is guaranteed to
            // consume the effect (or the next `convert_frame_exit` releases it).
            vm.pending_lookup_effect = effect;
            ConvertedExit::NameLookup {
                name,
                scope: LookupScope::Attr {
                    object_id,
                    class_name,
                    type_object,
                },
                position,
            }
        }
        Err(err) => ConvertedExit::Error(err.into_python_exception(vm.interns, source_for, vm.heap)),
    }
}

/// Experimental terminal envelope; ordinary guest failures remain separate from cause.
fn native_cancel_outcome(
    reason: String,
    value: MontyObject,
    error: MontyObject,
    diagnostic: MontyObject,
    export_error: MontyObject,
) -> MontyObject {
    MontyObject::dict([
        (MontyObject::string("status"), MontyObject::string("cancelled")),
        (MontyObject::string("reason"), MontyObject::string(reason)),
        (MontyObject::string("value"), value),
        (MontyObject::string("error"), error),
        (MontyObject::string("interrupted_error"), diagnostic),
        (MontyObject::string("value_export_error"), export_error),
    ])
}

/// Decides whether to snapshot or clean up the VM based on the converted exit.
///
/// Consumes the VM. Returns `Some(VMSnapshot)` for suspendable exits, `None` for
/// completion/error (in which case the VM's `Drop` impl handles cleanup).
pub(crate) fn check_snapshot_from_converted(converted: &ConvertedExit, vm: VM<'_>) -> Option<VMSnapshot> {
    if converted.needs_snapshot() {
        Some(vm.snapshot())
    } else {
        None
    }
}

/// Assembles a `RunProgress` from already-converted data and owned heap.
///
/// This runs after the VM has been dropped (releasing the heap borrow),
/// so the heap can be moved into `Snapshot` structs.
pub(crate) fn build_run_progress(
    converted: ConvertedExit,
    vm_state: Option<SuspendedExecution>,
    executor: Executor,
    heap: TrackedHeap,
) -> Result<RunProgress, MontyException> {
    let Some(vm_state) = vm_state else {
        return match converted {
            ConvertedExit::Complete(obj) => Ok(RunProgress::Complete(obj)),
            ConvertedExit::Error(err) => Err(err),
            _ => unreachable!("suspension requires a snapshot"),
        };
    };

    macro_rules! new_snapshot {
        () => {
            Snapshot {
                executor,
                vm_state,
                heap,
            }
        };
    }

    match converted {
        ConvertedExit::FunctionCall {
            function_name,
            args,
            call_id,
            object_id,
            allow_eager_await,
            // only REPL hosts start calls without waiting (`ReplFunctionCall::is_async`)
            is_async: _,
            position,
        } => Ok(RunProgress::FunctionCall(FunctionCall {
            function_name,
            args,
            call_id,
            object_id,
            allow_eager_await,
            position,
            snapshot: new_snapshot!(),
        })),
        ConvertedExit::OsCall {
            function_call,
            call_id,
            allow_eager_await,
            position,
        } => Ok(RunProgress::OsCall(OsCall::new(
            function_call,
            call_id,
            allow_eager_await,
            position,
            new_snapshot!(),
        ))),
        ConvertedExit::ResolveFutures {
            pending_call_ids,
            position,
        } => Ok(RunProgress::ResolveFutures(ResolveFutures::new(
            executor,
            vm_state,
            heap,
            pending_call_ids,
            position,
        ))),
        ConvertedExit::NameLookup { name, scope, position } => Ok(RunProgress::NameLookup(NameLookup::new(
            name,
            position,
            scope,
            new_snapshot!(),
        ))),
        _ => unreachable!("only suspensions have snapshots"),
    }
}
