//! Suspendable `feed_start` execution surface for the subprocess pool.
//!
//! `feed_run` drives a snippet to completion, answering every external call
//! from host callbacks before it returns. `feed_start` instead hands control
//! back to the caller at each suspension as a *snapshot* object — a
//! [`PyFunctionSnapshot`] for an external/OS call, a [`PyNameLookupSnapshot`]
//! for an undefined name, or a [`PyFutureSnapshot`] when every sandbox task is
//! blocked on external futures — so the caller can inspect the call, snapshot
//! the worker with [`PyFunctionSnapshot::dump`] (etc.), and resume when ready.
//! Completion yields a [`MontyComplete`].
//!
//! This reinstates the pre-subprocess `feed_start` API shape, mapped onto the
//! `monty-pool` [`Checkout`] turn primitives. The execution state lives in the
//! worker, so a snapshot is a *cursor* on a live suspended session rather than
//! owned, freely-copyable state: only one suspension is live per session, each
//! snapshot can be resumed or aborted once.
//!
//! Every suspension surfaces, OS calls included — `feed_start` never answers
//! one for you, so a mounted file read comes back as a `FunctionSnapshot` with
//! `is_os_function` set. The captured `external_lookup=` / `os=`, the
//! session's `external_modules=` and the feed's mounts are consulted only by
//! `resume_auto`, which answers a host module's OS call (`import`,
//! `import_stubs`) from `external_modules=` and offers any other to the mounts
//! first, falling back to `os=`. Mounts are fixed for the whole feed
//! (passed to `feed_start`), so `resume` takes no `mount=`. Restoring a
//! suspended feed with `load_snapshot` re-establishes those mounts — the caller
//! re-supplies them, as they are never part of the dump.

use std::{convert::Infallible, sync::Arc};

use monty_pool::{Checkout, OnPrint, PoolError, ResumeValue, TurnEvent};
use monty_proto::python::{InstanceStore, exc_py_to_monty, py_to_monty_value, uuid_to_py};
use monty_types::{MontyException, MontyObject, MontyUuid, SourceRange};
use pyo3::{
    Borrowed,
    exceptions::{PyBaseException, PyRuntimeError, PyTypeError},
    intern,
    prelude::*,
    sync::PyOnceLock,
    types::{PyBytes, PyDict, PyTuple},
};
use tokio::sync::{Mutex, MutexGuard, TryLockError};

#[cfg(test)]
mod tests;

use crate::{
    async_dispatch::PendingCalls,
    async_driver::future_into_py,
    callback_context,
    exceptions::{MontyError, PySourceRange},
    external::{CallResult, ExternalLookup, HostNames, sync_module_coroutines_error, wire_call_arguments},
    import_files::{find_import_file_sync, import_search},
    pool::{
        FeedArgs, FunctionCallData, OsDispatch, SharedCheckout, SharedCheckoutExt, TurnAnswer, TurnFuture, answer_call,
        answer_name, block_on_sync, decode_result, discard_checkout_sync, discard_on_answer_error, dispatch_os_parts,
        ext_to_resume, pool_err_to_py, run_turn_async, run_turn_sync, turn_fn,
    },
    print_target::PrintTarget,
    telemetry::{capture_otel_context, capture_turn_options, snapshot_trace_context},
};

/// Shared context threaded across a `feed_start` drive so each `resume` can
/// keep dispatching against the same worker, instance store, and print
/// sink. Cloning bumps the shared handles (the checkout `Arc`, the instance
/// store dict, the print collector buffer) — every clone drives the **same**
/// underlying session.
///
/// It also carries the `external_lookup=` / `os=` captured at
/// `feed_start` / `load_snapshot` and a session-persistent pool of pending
/// coroutine externals: these back [`resume_auto`](PyFunctionSnapshot::resume_auto),
/// which answers each suspension automatically instead of surfacing it to the
/// caller. Plain `resume(...)` takes an explicit answer, so these fields only
/// matter to `resume_auto`.
pub(crate) struct DriveContext {
    checkout: SharedCheckout,
    instances: InstanceStore,
    print_target: PrintTarget,
    script_name: String,
    /// Host OTel context captured at feed/load entry; never serialized with the worker.
    trace_context: Option<Py<PyAny>>,
    /// `external_lookup=` captured at `feed_start` / `load_snapshot` and the
    /// session's `external_modules=`; consulted only by `resume_auto` (plain
    /// `resume` never looks names up here).
    names: HostNames,
    /// `os=` captured at `feed_start` / `load_snapshot`; consulted only by
    /// `resume_auto`, and only for OS calls this feed's mounts don't cover.
    os: Option<Py<PyAny>>,
    /// Host answers shared by successive snapshots; the async mutex serializes
    /// `resume_auto` while it awaits them. Unused on synchronous sessions.
    pending_futures: Arc<Mutex<PendingCalls>>,
}

impl DriveContext {
    pub(crate) fn new(
        checkout: SharedCheckout,
        instances: InstanceStore,
        print_target: PrintTarget,
        script_name: String,
        names: HostNames,
        os: Option<Py<PyAny>>,
        trace_context: Option<Py<PyAny>>,
    ) -> Self {
        Self {
            checkout,
            instances,
            print_target,
            script_name,
            trace_context,
            names,
            os,
            pending_futures: Arc::new(Mutex::new(PendingCalls::new())),
        }
    }

    fn clone_ref(&self, py: Python<'_>) -> Self {
        Self {
            checkout: SharedCheckout::clone(&self.checkout),
            instances: self.instances.clone_ref(py),
            print_target: self.print_target.clone_handle(py),
            script_name: self.script_name.clone(),
            trace_context: self.trace_context.as_ref().map(|ctx| ctx.clone_ref(py)),
            names: self.names.clone_ref(py),
            os: self.os.as_ref().map(|o| o.clone_ref(py)),
            pending_futures: Arc::clone(&self.pending_futures),
        }
    }
}

// =============================================================================
// feed_start entry points (called from the session pymethods)
// =============================================================================

/// Runs the first feed turn synchronously and returns the resulting snapshot
/// (or [`MontyComplete`]). `external_lookup` / `os` are stored on the
/// [`DriveContext`] for later `resume_auto` calls; every suspension the feed
/// reaches — OS calls included — surfaces as a snapshot.
pub(crate) fn feed_start_sync(
    py: Python<'_>,
    args: FeedArgs,
    names: HostNames,
    script_name: String,
) -> PyResult<Py<PyAny>> {
    let FeedArgs {
        turn,
        code,
        inputs,
        mounts,
        cwd,
        skip_type_check,
        os,
        print_target,
        checkout,
        instances,
    } = args;
    let ctx = DriveContext::new(
        checkout,
        instances,
        print_target,
        script_name,
        names,
        os,
        capture_otel_context(py),
    );
    drive_sync(
        py,
        ctx,
        turn_fn(move |c, p| {
            Box::pin(async move {
                // every call suspends, so each one reaches a snapshot
                c.set_async_functions(None);
                c.feed_with(code, inputs, mounts, cwd.as_deref(), skip_type_check, turn, p)
                    .await
            })
        }),
    )
}

/// Async counterpart of [`feed_start_sync`]: the returned coroutine runs the
/// first feed turn in the awaiting task and resolves to the snapshot (or
/// [`MontyComplete`]).
pub(crate) fn feed_start_async(
    py: Python<'_>,
    args: FeedArgs,
    names: HostNames,
    script_name: String,
) -> PyResult<Bound<'_, PyAny>> {
    let FeedArgs {
        turn,
        code,
        inputs,
        mounts,
        cwd,
        skip_type_check,
        os,
        print_target,
        checkout,
        instances,
    } = args;
    let ctx = DriveContext::new(
        checkout,
        instances,
        print_target,
        script_name,
        names,
        os,
        capture_otel_context(py),
    );
    future_into_py(py, async move {
        drive_async(
            ctx,
            turn_fn(move |c, p| {
                Box::pin(async move {
                    // every call suspends, so each one reaches a snapshot
                    c.set_async_functions(None);
                    c.feed_with(code, inputs, mounts, cwd.as_deref(), skip_type_check, turn, p)
                        .await
                })
            }),
        )
        .await
    })
}

// =============================================================================
// Drive loops: run one turn, then build the snapshot for whatever it reached
// =============================================================================

/// Runs `initial` (a feed or resume turn) with the GIL released, then builds
/// the Python object for whatever event it reaches.
///
/// Every suspension — OS calls included — surfaces to the caller. Nothing is
/// answered automatically here; `resume_auto` is where mounts and the captured
/// `os=` come in.
fn drive_sync(
    py: Python<'_>,
    ctx: DriveContext,
    initial: impl for<'a> FnOnce(&'a mut Checkout, OnPrint<'a>) -> TurnFuture<'a, TurnEvent> + Send,
) -> PyResult<Py<PyAny>> {
    let event = run_turn_sync(py, &ctx.checkout, &ctx.print_target, initial)?;
    build_snapshot(py, ctx, event, false)
}

/// Async counterpart of [`drive_sync`]: the worker turn is awaited directly.
async fn drive_async(
    ctx: DriveContext,
    initial: impl for<'a> FnOnce(&'a mut Checkout, OnPrint<'a>) -> TurnFuture<'a, TurnEvent> + Send,
) -> PyResult<Py<PyAny>> {
    let event = run_turn_async(&ctx.checkout, &ctx.print_target, initial).await?;
    Python::attach(|py| build_snapshot(py, ctx, event, true))
}

/// Answers a suspended OS call from the feed's mounts, returning the next
/// event when one covered it and `None` when the caller must answer it itself.
fn try_mounts_sync(py: Python<'_>, ctx: &DriveContext) -> PyResult<Option<TurnEvent>> {
    run_turn_sync(
        py,
        &ctx.checkout,
        &ctx.print_target,
        turn_fn(|c, p| Box::pin(c.resume_from_mounts(p))),
    )
}

/// Builds the Python object for a caller-visible turn event: a snapshot for a
/// suspension or [`MontyComplete`] for completion. `is_async` selects the sync
/// or async snapshot classes (the latter expose awaitable `resume`).
pub(crate) fn build_snapshot(
    py: Python<'_>,
    ctx: DriveContext,
    event: TurnEvent,
    is_async: bool,
) -> PyResult<Py<PyAny>> {
    match event {
        TurnEvent::Complete(value) => Py::new(
            py,
            MontyComplete {
                value,
                instances: ctx.instances,
            },
        )
        .map(Py::into_any),
        TurnEvent::FunctionCall { .. } | TurnEvent::OsCall { .. } => {
            let call = FunctionCallData::from_event(event);
            let snapshot = SnapshotState::new(ctx);
            let function = FunctionSnapshot::new(snapshot, call);
            if is_async {
                Py::new(py, PyAsyncFunctionSnapshot(function)).map(Py::into_any)
            } else {
                Py::new(py, PyFunctionSnapshot(function)).map(Py::into_any)
            }
        }
        TurnEvent::NameLookup {
            name,
            object_id,
            position,
            ..
        } => {
            let snapshot = SnapshotState::new(ctx);
            let lookup = NameLookupSnapshot {
                snapshot,
                name,
                object_id,
                position,
            };
            if is_async {
                Py::new(py, PyAsyncNameLookupSnapshot(lookup)).map(Py::into_any)
            } else {
                Py::new(py, PyNameLookupSnapshot(lookup)).map(Py::into_any)
            }
        }
        TurnEvent::ResolveFutures {
            pending_call_ids,
            position,
            ..
        } => {
            let snapshot = SnapshotState::new(ctx);
            let futures = FutureSnapshot {
                snapshot,
                pending_call_ids,
                position,
            };
            if is_async {
                Py::new(py, PyAsyncFutureSnapshot(futures)).map(Py::into_any)
            } else {
                Py::new(py, PyFutureSnapshot(futures)).map(Py::into_any)
            }
        }
    }
}

// =============================================================================
// Shared snapshot state and resume plumbing
// =============================================================================

/// The live-cursor state every snapshot carries: the drive context plus a
/// single-use latch shared by resume and abort.
struct SnapshotState {
    ctx: DriveContext,
    /// An abort holds this lock while queued. Cancellation releases the
    /// reservation without consuming the snapshot or dropping host answers.
    consumed: Mutex<Option<&'static str>>,
}

impl SnapshotState {
    fn new(ctx: DriveContext) -> Self {
        Self {
            ctx,
            consumed: Mutex::new(None),
        }
    }

    /// Returns the suspension's OTel context without activating it or consuming the snapshot.
    fn trace_context(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let native = {
            let _claim = self.lock_live()?;
            // Never block an event loop on a turn running in another task.
            let checkout = self.ctx.checkout.try_lock().map_err(snapshot_busy)?;
            checkout
                .as_ref()
                .ok_or_else(|| PyRuntimeError::new_err("snapshot session is closed"))?
                .callback_context()
        };
        snapshot_trace_context(py, &native, self.ctx.trace_context.as_ref())
    }

    /// Reserve the snapshot without waiting for a competing resume or abort.
    fn lock_live(&self) -> PyResult<MutexGuard<'_, Option<&'static str>>> {
        let claim = self.consumed.try_lock().map_err(snapshot_busy)?;
        if let Some(action) = *claim {
            return Err(PyRuntimeError::new_err(format!("snapshot has already been {action}")));
        }
        Ok(claim)
    }

    /// End the feed and release the driver's handles to any outstanding host answers.
    async fn abort(&self) -> PyResult<()> {
        let result = {
            let mut claim = self.lock_live()?;
            let mut checkout = self.ctx.checkout.lock().await;
            self.ctx.pending_futures.lock().await.clear();
            *claim = Some("aborted");
            drop(claim);
            match checkout.as_mut() {
                Some(checkout) => checkout.abort_feed().await,
                None => Err(PoolError::Finished),
            }
        };
        result.map_err(|e| Python::attach(|py| pool_err_to_py(py, e)))
    }

    /// Claims the single resume for this snapshot, returning a fresh drive context.
    fn claim(&self, py: Python<'_>) -> PyResult<DriveContext> {
        self.claim_with(py, |_| Ok(())).map(|(ctx, ())| ctx)
    }

    fn claim_with<T>(
        &self,
        py: Python<'_>,
        prepare: impl FnOnce(&DriveContext) -> PyResult<T>,
    ) -> PyResult<(DriveContext, T)> {
        drop(self.lock_live()?);
        let ctx = self.ctx.clone_ref(py);
        let prepared = prepare(&ctx)?;
        // Preparation can release Python or re-enter it, so another caller may have claimed meanwhile.
        *self.lock_live()? = Some("resumed");
        Ok((ctx, prepared))
    }

    /// Reject stale snapshots before converting host values or waiting for host work.
    /// A busy checkout will be checked again by the turn once it has the lock.
    fn check_checkout(&self) -> PyResult<()> {
        if self.ctx.checkout.try_lock().is_ok_and(|slot| slot.is_none()) {
            return Err(PyRuntimeError::new_err(PoolError::Finished.to_string()));
        }
        Ok(())
    }

    /// Conversion can re-enter Python. Publish the answer's host permissions only
    /// after validation, with the claim held until publication succeeds.
    fn claim_answer<T>(
        &self,
        py: Python<'_>,
        convert: impl FnOnce(&InstanceStore) -> PyResult<T>,
    ) -> PyResult<(DriveContext, T)> {
        drop(self.lock_live()?);
        self.check_checkout()?;
        let ctx = self.ctx.clone_ref(py);
        let (mut claim, answer) = ctx.instances.with_pending_registrations(py, |instances| {
            let answer = convert(instances)?;
            Ok((self.lock_live()?, answer))
        })?;
        *claim = Some("resumed");
        Ok((ctx, answer))
    }

    fn dump(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        let turn = capture_turn_options(py);
        // An async turn needs the calling event loop to release the checkout.
        // Hold the claim until we have the checkout so we cannot dump a later feed.
        let mut checkout = {
            let claim = self.consumed.try_lock().map_err(snapshot_busy)?;
            if let Some(action) = *claim {
                return Err(PyRuntimeError::new_err(format!(
                    "cannot dump a snapshot that has already been {action}"
                )));
            }
            self.ctx.checkout.try_lock().map_err(snapshot_busy)?
        };
        let state = py
            .detach(|| {
                block_on_sync(async move {
                    match checkout.as_mut() {
                        Some(checkout) => checkout.dump_with(turn).await,
                        None => Err(PoolError::Finished),
                    }
                })
            })?
            .map_err(|e| pool_err_to_py(py, e))?;
        Ok(PyBytes::new(py, &state).unbind())
    }
}

fn snapshot_busy(_: TryLockError) -> PyErr {
    PyRuntimeError::new_err("snapshot session is busy")
}

/// An optional receiver uuid as a Python `uuid.UUID | None`.
fn optional_uuid_to_py(py: Python<'_>, uuid: Option<&MontyUuid>) -> PyResult<Option<Py<PyAny>>> {
    uuid.map(|uuid| uuid_to_py(py, uuid)).transpose()
}

/// Parses an `ExternalResult` TypedDict — one of `{'return_value': obj}`,
/// `{'exception': exc}`, `{'exc_type': str, 'message'?: str}`, or
/// `{'future': ...}` — into a [`ResumeValue`]. `call_id` is unused by the pool
/// (the worker tracks it) but kept for parity with the documented shape.
fn parse_external_result(
    py: Python<'_>,
    result: &Bound<'_, PyDict>,
    instances: &InstanceStore,
) -> PyResult<ResumeValue> {
    const ARGS_ERROR: &str = "ExternalResult must be a dict with one of: 'return_value', 'exception', 'exc_type' (with optional 'message'), or 'future'";

    if let Some(exc_type_val) = result.get_item(intern!(py, "exc_type"))? {
        let message_val = result.get_item(intern!(py, "message"))?;
        let expected_len = if message_val.is_some() { 2 } else { 1 };
        if result.len() != expected_len {
            return Err(PyTypeError::new_err(ARGS_ERROR));
        }
        let exc_type_str: String = exc_type_val
            .extract()
            .map_err(|_| PyTypeError::new_err("'exc_type' must be a string"))?;
        let exc_type = exc_type_str
            .parse()
            .map_err(|_| PyTypeError::new_err(format!("Unknown exception type: '{exc_type_str}'")))?;
        let message = message_val
            .map(|m| {
                m.extract::<String>()
                    .map_err(|_| PyTypeError::new_err("'message' must be a string"))
            })
            .transpose()?;
        return Ok(ResumeValue::Error(MontyException::new(exc_type, message)));
    }

    if result.len() != 1 {
        Err(PyTypeError::new_err(ARGS_ERROR))
    } else if let Some(rv) = result.get_item(intern!(py, "return_value"))? {
        let value = py_to_monty_value(&rv, instances).map_err(|e| MontyError::new_err(py, e))?;
        Ok(ResumeValue::Return(value))
    } else if let Some(exc) = result.get_item(intern!(py, "exception"))? {
        if exc.is_instance_of::<PyBaseException>() {
            let py_err = PyErr::from_value(exc);
            Ok(ResumeValue::Error(exc_py_to_monty(py, &py_err)))
        } else {
            Err(PyTypeError::new_err("'exception' must be a BaseException instance"))
        }
    } else if let Some(fut) = result.get_item(intern!(py, "future"))? {
        if fut.is(py.Ellipsis()) {
            Ok(ResumeValue::Future)
        } else {
            Err(PyTypeError::new_err(
                "value for the 'future' key must be Ellipsis (...)",
            ))
        }
    } else {
        Err(PyTypeError::new_err(ARGS_ERROR))
    }
}

// =============================================================================
// FunctionSnapshot (external / OS call) — sync and async
// =============================================================================

struct FunctionSnapshot {
    snapshot: SnapshotState,
    call: FunctionCallData,
    /// The call's arguments as Python objects, decoded on first read. One
    /// decode serves `args` and `kwargs`, so `f(x, y=x)` is one object in both.
    py_arguments: PyOnceLock<(Py<PyTuple>, Py<PyDict>)>,
}

impl FunctionSnapshot {
    fn new(snapshot: SnapshotState, call: FunctionCallData) -> Self {
        Self {
            snapshot,
            call,
            py_arguments: PyOnceLock::new(),
        }
    }

    /// The decoded `(args, kwargs)` of the pending call.
    fn py_arguments(&self, py: Python<'_>) -> PyResult<&(Py<PyTuple>, Py<PyDict>)> {
        self.py_arguments.get_or_try_init(py, || {
            let (args, kwargs) = wire_call_arguments(py, &self.call.args, &self.snapshot.ctx.instances)?;
            Ok((args.unbind(), kwargs.unbind()))
        })
    }

    /// The pending call's positional args.
    fn args<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        Ok(self.py_arguments(py)?.0.bind(py).clone())
    }

    /// The pending call's keyword args; the same dict on every read.
    fn kwargs<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        Ok(self.py_arguments(py)?.1.bind(py).clone())
    }

    fn claim_result(&self, py: Python<'_>, result: &Bound<'_, PyDict>) -> PyResult<(DriveContext, ResumeValue)> {
        self.snapshot
            .claim_answer(py, |instances| parse_external_result(py, result, instances))
    }

    /// `ResumeValue::NotHandled` for an OS-call snapshot: the sandbox raises
    /// the call's own no-handler default.
    fn not_handled_value(&self) -> PyResult<ResumeValue> {
        if self.call.is_os_function {
            Ok(ResumeValue::NotHandled)
        } else {
            Err(PyRuntimeError::new_err(
                "resume_not_handled() is only valid for OS function snapshots",
            ))
        }
    }
}

/// A paused execution waiting for an external function or OS call result.
/// Resume with [`Self::resume`] (or [`Self::resume_not_handled`] for OS calls).
#[pyclass(name = "FunctionSnapshot", module = "pydantic_monty", frozen)]
pub struct PyFunctionSnapshot(FunctionSnapshot);

#[pymethods]
impl PyFunctionSnapshot {
    /// Returns the call's OTel context for manual handlers; requires `opentelemetry-api`.
    fn trace_context(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.0.snapshot.trace_context(py)
    }

    /// Whether the worker permits eager coroutine resolution at this suspension.
    #[getter]
    fn allow_eager_await(&self) -> bool {
        self.0.call.allow_eager_await
    }

    #[getter]
    fn script_name(&self) -> &str {
        &self.0.snapshot.ctx.script_name
    }

    /// Where the suspending expression is in the source.
    #[getter]
    fn position(&self) -> PySourceRange {
        PySourceRange::from(&self.0.call.position)
    }

    #[getter]
    fn is_os_function(&self) -> bool {
        self.0.call.is_os_function
    }

    #[getter]
    fn object_id(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        optional_uuid_to_py(py, self.0.call.object_id.as_ref())
    }

    #[getter]
    fn function_name(&self) -> &str {
        &self.0.call.function_name
    }

    #[getter]
    fn call_id(&self) -> u32 {
        self.0.call.call_id
    }

    #[getter]
    fn args<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        self.0.args(py)
    }

    #[getter]
    fn kwargs<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.0.kwargs(py)
    }

    /// Resumes execution with an `ExternalResult` (return value, exception, or
    /// future), returning the next snapshot or [`MontyComplete`]. Resumes once.
    fn resume(&self, py: Python<'_>, result: &Bound<'_, PyDict>) -> PyResult<Py<PyAny>> {
        let (ctx, value) = self.0.claim_result(py, result)?;
        drive_sync(py, ctx, turn_fn(move |c, p| Box::pin(c.resume(value, p))))
    }

    /// Resumes an OS-call snapshot with monty's default unhandled-OS behaviour.
    fn resume_not_handled(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let value = self.0.not_handled_value()?;
        let ctx = self.0.snapshot.claim(py)?;
        drive_sync(py, ctx, turn_fn(move |c, p| Box::pin(c.resume(value, p))))
    }

    /// Answers this call automatically, then drives to the next snapshot (or
    /// [`MontyComplete`]). A host module's OS call (`import`, `import_stubs`)
    /// is answered from the session's `external_modules=`; any other OS call is
    /// offered to the feed's mounts first and falls back to the `os=` captured at
    /// `feed_start` / `load_snapshot`; an external call is resolved through
    /// `external_lookup=`, and a name absent
    /// from it resolves to `NotFound` so the sandbox raises `NameError` —
    /// matching `feed_run`. A coroutine external raises `RuntimeError` (async
    /// externals need `AsyncMonty`). Consumes the snapshot.
    fn resume_auto(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let (ctx, guard) = self.0.snapshot.claim_with(py, |ctx| {
            let native = py.detach(|| block_on_sync(ctx.checkout.callback_context()))??;
            Ok(callback_context::enter(py, &native))
        })?;
        let call = &self.0.call;
        let value = if call.uses_mounts() {
            if let Some(event) = try_mounts_sync(py, &ctx)? {
                return build_snapshot(py, ctx, event, false);
            }
            match dispatch_os_parts(
                py,
                &call.function_name,
                &call.args,
                ctx.os.as_ref(),
                &ctx.instances,
                false,
            ) {
                OsDispatch::Answer(value) => value,
                OsDispatch::Coroutine(coro) => {
                    // As for external functions below: closed rather than leaked.
                    let _ = coro.bind(py).call_method0(intern!(py, "close"));
                    discard_checkout_sync(py, &ctx.checkout);
                    return Err(PyRuntimeError::new_err("async os callbacks require AsyncMonty"));
                }
            }
        } else {
            match call.dispatch(&ExternalLookup::new(py, &ctx.names, &ctx.instances)) {
                CallResult::Sync(result) => ext_to_resume(result)?,
                CallResult::Coroutine(coro) => {
                    // Close the un-awaited coroutine so it doesn't leak a
                    // "coroutine was never awaited" ResourceWarning: a sync
                    // session has no event loop to drive it.
                    let _ = coro.bind(py).call_method0(intern!(py, "close"));
                    discard_checkout_sync(py, &ctx.checkout);
                    return Err(PyRuntimeError::new_err("async external functions require AsyncMonty"));
                }
                // raised at the import, as the sync `feed_run` raises it
                CallResult::ModuleCoroutine { names, coros, .. } => {
                    ResumeValue::Error(exc_py_to_monty(py, &sync_module_coroutines_error(py, &names, &coros)))
                }
            }
        };
        // no host module: the file search, `os=` then mounts
        let search = call
            .is_os_function
            .then(|| import_search(&call.function_name, &call.args))
            .flatten();
        let value = match (value, search) {
            (ResumeValue::NotFound, Some(search)) => {
                match find_import_file_sync(py, &search, ctx.os.as_ref(), &ctx.instances, &ctx.checkout) {
                    Ok(value) => value,
                    Err(err) => {
                        discard_checkout_sync(py, &ctx.checkout);
                        return Err(err);
                    }
                }
            }
            (value, _) => value,
        };
        drop(guard);
        drive_sync(py, ctx, turn_fn(move |c, p| Box::pin(c.resume(value, p))))
    }

    /// End this feed at the suspension, keeping changes already made to the session.
    fn abort(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| block_on_sync(self.0.snapshot.abort()))?
    }

    fn dump(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        self.0.snapshot.dump(py)
    }

    fn __repr__(&self) -> String {
        format!(
            "FunctionSnapshot(function_name={:?}, is_os_function={})",
            self.0.call.function_name, self.0.call.is_os_function
        )
    }
}

/// Async sibling of [`PyFunctionSnapshot`]: `resume` / `resume_not_handled`
/// return coroutines driven by the awaiting Python task.
#[pyclass(name = "AsyncFunctionSnapshot", module = "pydantic_monty", frozen)]
pub struct PyAsyncFunctionSnapshot(FunctionSnapshot);

#[pymethods]
impl PyAsyncFunctionSnapshot {
    /// Returns the call's OTel context for manual handlers; requires `opentelemetry-api`.
    fn trace_context(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.0.snapshot.trace_context(py)
    }

    /// Whether `resume_auto` may await a coroutine directly at this suspension.
    #[getter]
    fn allow_eager_await(&self) -> bool {
        self.0.call.allow_eager_await
    }

    #[getter]
    fn script_name(&self) -> &str {
        &self.0.snapshot.ctx.script_name
    }

    /// Where the suspending expression is in the source.
    #[getter]
    fn position(&self) -> PySourceRange {
        PySourceRange::from(&self.0.call.position)
    }

    #[getter]
    fn is_os_function(&self) -> bool {
        self.0.call.is_os_function
    }

    #[getter]
    fn object_id(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        optional_uuid_to_py(py, self.0.call.object_id.as_ref())
    }

    #[getter]
    fn function_name(&self) -> &str {
        &self.0.call.function_name
    }

    #[getter]
    fn call_id(&self) -> u32 {
        self.0.call.call_id
    }

    #[getter]
    fn args<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        self.0.args(py)
    }

    #[getter]
    fn kwargs<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.0.kwargs(py)
    }

    fn resume<'py>(slf: Py<Self>, py: Python<'py>, result: &Bound<'_, PyDict>) -> PyResult<Bound<'py, PyAny>> {
        let result = result.clone().unbind();
        future_into_py(py, async move {
            let (ctx, value) = Python::attach(|py| slf.get().0.claim_result(py, result.bind(py)))?;
            drive_async(ctx, turn_fn(move |c, p| Box::pin(c.resume(value, p)))).await
        })
    }

    fn resume_not_handled(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        let value = slf.get().0.not_handled_value()?;
        future_into_py(py, async move {
            let ctx = Python::attach(|py| slf.get().0.snapshot.claim(py))?;
            drive_async(ctx, turn_fn(move |c, p| Box::pin(c.resume(value, p)))).await
        })
    }

    /// Awaits eligible coroutine calls directly; other answers are collected
    /// for later resolution by [`PyAsyncFutureSnapshot::resume_auto`].
    fn resume_auto(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        future_into_py(py, async move {
            let FunctionSnapshot { snapshot, call, .. } = &slf.get().0;
            let ctx = Python::attach(|py| snapshot.claim(py))?;
            if call.uses_mounts()
                && let Some(event) = run_turn_async(
                    &ctx.checkout,
                    &ctx.print_target,
                    turn_fn(|c, p| Box::pin(c.resume_from_mounts(p))),
                )
                .await?
            {
                return Python::attach(|py| build_snapshot(py, ctx, event, true));
            }
            let answer = {
                let mut pending = ctx.pending_futures.lock().await;
                answer_call(
                    call,
                    &ctx.names,
                    &ctx.instances,
                    ctx.os.as_ref(),
                    &ctx.checkout,
                    &mut pending,
                )
                .await
            };
            let answer = discard_on_answer_error(&ctx.checkout, answer).await?;
            drive_async(ctx, turn_fn(move |c, p| Box::pin(answer.resume(c, p)))).await
        })
    }

    /// End this feed at the suspension, keeping changes already made to the session.
    fn abort(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        future_into_py(py, async move {
            slf.get().0.snapshot.abort().await?;
            Ok(None::<()>)
        })
    }

    fn dump(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        self.0.snapshot.dump(py)
    }

    fn __repr__(&self) -> String {
        format!(
            "AsyncFunctionSnapshot(function_name={:?}, is_os_function={})",
            self.0.call.function_name, self.0.call.is_os_function
        )
    }
}

// =============================================================================
// NameLookupSnapshot — sync and async
// =============================================================================

struct NameLookupSnapshot {
    snapshot: SnapshotState,
    name: String,
    /// Id of the receiver for a lazy attribute lookup on a host-backed
    /// object (instance or class type); `None` for a plain undefined-name
    /// lookup.
    object_id: Option<MontyUuid>,
    /// Where the name (or attribute access) is in the source.
    position: SourceRange,
}

/// The argument to `NameLookupSnapshot.resume`, distinguishing an omitted value
/// (`Unset` — raise `NameError`) from an explicitly supplied one (`Set`,
/// including `None`).
///
/// A bare `Option<Bound<PyAny>>` cannot express this: PyO3 extracts Python
/// `None` to Rust `None`, collapsing an explicit `None` binding into the
/// "omitted" case. Capturing the object here keeps `None` a real value, while
/// the unit `Unset` default — which needs no `py` token, unlike any Python
/// object — marks omission.
enum MaybeValue {
    Unset,
    Set(Py<PyAny>),
}

impl<'a, 'py> FromPyObject<'a, 'py> for MaybeValue {
    type Error = Infallible;

    fn extract(obj: Borrowed<'a, 'py, PyAny>) -> Result<Self, Self::Error> {
        Ok(Self::Set(obj.to_owned().unbind()))
    }
}

impl NameLookupSnapshot {
    /// An omitted binding leaves the name undefined. An explicit `None` binds it.
    fn claim_value(&self, py: Python<'_>, value: MaybeValue) -> PyResult<(DriveContext, Option<MontyObject>)> {
        self.snapshot.claim_answer(py, |instances| match value {
            MaybeValue::Unset => Ok(None),
            MaybeValue::Set(value) => py_to_monty_value(value.bind(py), instances)
                .map(Some)
                .map_err(|e| MontyError::new_err(py, e)),
        })
    }
}

/// A paused execution waiting for the value of an undefined name (or, when
/// `object_id` is set, a lazy host attribute). Resume with a `value` to define
/// it, or with nothing to let the sandbox raise `NameError` (`AttributeError`
/// for a host attribute).
#[pyclass(name = "NameLookupSnapshot", module = "pydantic_monty", frozen)]
pub struct PyNameLookupSnapshot(NameLookupSnapshot);

#[pymethods]
impl PyNameLookupSnapshot {
    /// Returns the lookup's OTel context for manual handlers; requires `opentelemetry-api`.
    fn trace_context(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.0.snapshot.trace_context(py)
    }

    #[getter]
    fn script_name(&self) -> &str {
        &self.0.snapshot.ctx.script_name
    }

    /// Where the suspending expression is in the source.
    #[getter]
    fn position(&self) -> PySourceRange {
        PySourceRange::from(&self.0.position)
    }

    #[getter]
    fn variable_name(&self) -> &str {
        &self.0.name
    }

    /// Id of the receiver for a lazy attribute lookup; `None` for a plain
    /// undefined-name lookup.
    #[getter]
    fn object_id(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        optional_uuid_to_py(py, self.0.object_id.as_ref())
    }

    #[pyo3(signature = (*, value=MaybeValue::Unset))]
    fn resume(&self, py: Python<'_>, value: MaybeValue) -> PyResult<Py<PyAny>> {
        let (ctx, value) = self.0.claim_value(py, value)?;
        drive_sync(py, ctx, turn_fn(move |c, p| Box::pin(c.resume_name_lookup(value, p))))
    }

    /// Answers this name lookup automatically from the captured
    /// `external_lookup=`, then drives to the next snapshot. A name absent from
    /// the lookup leaves it undefined, so the sandbox raises `NameError`; a
    /// host error serving a lazy attribute is raised in the sandbox instead.
    /// Consumes the snapshot.
    fn resume_auto(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let (ctx, guard) = self.0.snapshot.claim_with(py, |ctx| {
            let native = py.detach(|| block_on_sync(ctx.checkout.callback_context()))??;
            Ok(callback_context::enter(py, &native))
        })?;
        let lookup = ExternalLookup::new(py, &ctx.names, &ctx.instances);
        let value = match lookup.resolve_name(&self.0.name, self.0.object_id.as_ref()) {
            Ok(value) => value,
            Err(err) => {
                discard_checkout_sync(py, &ctx.checkout);
                return Err(err);
            }
        };
        drop(guard);
        drive_sync(py, ctx, turn_fn(move |c, p| Box::pin(c.resume_name_lookup(value, p))))
    }

    /// End this feed at the suspension, keeping changes already made to the session.
    fn abort(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| block_on_sync(self.0.snapshot.abort()))?
    }

    fn dump(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        self.0.snapshot.dump(py)
    }

    fn __repr__(&self) -> String {
        format!("NameLookupSnapshot(variable_name={:?})", self.0.name)
    }
}

/// Async sibling of [`PyNameLookupSnapshot`].
#[pyclass(name = "AsyncNameLookupSnapshot", module = "pydantic_monty", frozen)]
pub struct PyAsyncNameLookupSnapshot(NameLookupSnapshot);

#[pymethods]
impl PyAsyncNameLookupSnapshot {
    /// Returns the lookup's OTel context for manual handlers; requires `opentelemetry-api`.
    fn trace_context(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.0.snapshot.trace_context(py)
    }

    #[getter]
    fn script_name(&self) -> &str {
        &self.0.snapshot.ctx.script_name
    }

    /// Where the suspending expression is in the source.
    #[getter]
    fn position(&self) -> PySourceRange {
        PySourceRange::from(&self.0.position)
    }

    #[getter]
    fn variable_name(&self) -> &str {
        &self.0.name
    }

    /// Id of the receiver for a lazy attribute lookup; `None` for a plain
    /// undefined-name lookup.
    #[getter]
    fn object_id(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        optional_uuid_to_py(py, self.0.object_id.as_ref())
    }

    #[pyo3(signature = (*, value=MaybeValue::Unset))]
    fn resume(slf: Py<Self>, py: Python<'_>, value: MaybeValue) -> PyResult<Bound<'_, PyAny>> {
        future_into_py(py, async move {
            let (ctx, value) = Python::attach(|py| slf.get().0.claim_value(py, value))?;
            drive_async(ctx, turn_fn(move |c, p| Box::pin(c.resume_name_lookup(value, p)))).await
        })
    }

    /// Async sibling of [`PyNameLookupSnapshot::resume_auto`].
    fn resume_auto(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        future_into_py(py, async move {
            let lookup = &slf.get().0;
            let ctx = Python::attach(|py| lookup.snapshot.claim(py))?;
            let native = ctx.checkout.callback_context().await?;
            let answer = answer_name(&lookup.name, lookup.object_id, &ctx.names, &ctx.instances, &native);
            let answer = discard_on_answer_error(&ctx.checkout, answer).await?;
            drive_async(ctx, turn_fn(move |c, p| Box::pin(answer.resume(c, p)))).await
        })
    }

    /// End this feed at the suspension, keeping changes already made to the session.
    fn abort(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        future_into_py(py, async move {
            slf.get().0.snapshot.abort().await?;
            Ok(None::<()>)
        })
    }

    fn dump(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        self.0.snapshot.dump(py)
    }

    fn __repr__(&self) -> String {
        format!("AsyncNameLookupSnapshot(variable_name={:?})", self.0.name)
    }
}

// =============================================================================
// FutureSnapshot — sync and async
// =============================================================================

struct FutureSnapshot {
    snapshot: SnapshotState,
    pending_call_ids: Vec<u32>,
    /// Where the main task's blocked `await` is in the source.
    position: SourceRange,
}

impl FutureSnapshot {
    /// Validate the whole batch before claiming the snapshot or publishing any host objects.
    fn claim_results(
        &self,
        py: Python<'_>,
        results: &Bound<'_, PyDict>,
    ) -> PyResult<(DriveContext, Vec<(u32, ResumeValue)>)> {
        self.snapshot.claim_answer(py, |instances| {
            let mut resolved = Vec::with_capacity(results.len());
            for (key, value) in results {
                let call_id: u32 = key
                    .extract()
                    .map_err(|_| PyTypeError::new_err("future result keys must be int call ids"))?;
                let dict = value
                    .cast_into::<PyDict>()
                    .map_err(|_| PyTypeError::new_err("future result values must be ExternalResult dicts"))?;
                let resume = parse_external_result(py, &dict, instances)?;
                if matches!(resume, ResumeValue::Future) {
                    return Err(PyTypeError::new_err(format!(
                        "future {call_id} cannot resolve to another future; provide a return value or exception"
                    )));
                }
                resolved.push((call_id, resume));
            }
            Ok(resolved)
        })
    }
}

/// A paused execution where every sandbox task is blocked on external futures.
/// Resume with a `{call_id: ExternalResult}` mapping for one or more futures.
#[pyclass(name = "FutureSnapshot", module = "pydantic_monty", frozen)]
pub struct PyFutureSnapshot(FutureSnapshot);

#[pymethods]
impl PyFutureSnapshot {
    /// Returns the future-resolution OTel context for manual handlers; requires `opentelemetry-api`.
    fn trace_context(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.0.snapshot.trace_context(py)
    }

    #[getter]
    fn script_name(&self) -> &str {
        &self.0.snapshot.ctx.script_name
    }

    /// Where the suspending expression is in the source.
    #[getter]
    fn position(&self) -> PySourceRange {
        PySourceRange::from(&self.0.position)
    }

    #[getter]
    fn pending_call_ids(&self) -> Vec<u32> {
        self.0.pending_call_ids.clone()
    }

    fn resume(&self, py: Python<'_>, results: &Bound<'_, PyDict>) -> PyResult<Py<PyAny>> {
        let (ctx, resolved) = self.0.claim_results(py, results)?;
        drive_sync(py, ctx, turn_fn(move |c, p| Box::pin(c.resume_futures(resolved, p))))
    }

    /// Sync sessions have no event loop to drive coroutine externals, so this
    /// always raises; resolve the pending futures manually with
    /// `resume({call_id: ...})`. Does not consume the snapshot (no side effects).
    #[expect(clippy::unused_self, reason = "a pyclass instance method must take &self")]
    fn resume_auto(&self) -> PyResult<Py<PyAny>> {
        Err(PyRuntimeError::new_err("async external functions require AsyncMonty"))
    }

    /// End this feed at the suspension, keeping changes already made to the session.
    fn abort(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| block_on_sync(self.0.snapshot.abort()))?
    }

    fn dump(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        self.0.snapshot.dump(py)
    }

    fn __repr__(&self) -> String {
        format!("FutureSnapshot(pending_call_ids={:?})", self.0.pending_call_ids)
    }
}

/// Async sibling of [`PyFutureSnapshot`].
#[pyclass(name = "AsyncFutureSnapshot", module = "pydantic_monty", frozen)]
pub struct PyAsyncFutureSnapshot(FutureSnapshot);

#[pymethods]
impl PyAsyncFutureSnapshot {
    /// Returns the future-resolution OTel context for manual handlers; requires `opentelemetry-api`.
    fn trace_context(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.0.snapshot.trace_context(py)
    }

    #[getter]
    fn script_name(&self) -> &str {
        &self.0.snapshot.ctx.script_name
    }

    /// Where the suspending expression is in the source.
    #[getter]
    fn position(&self) -> PySourceRange {
        PySourceRange::from(&self.0.position)
    }

    #[getter]
    fn pending_call_ids(&self) -> Vec<u32> {
        self.0.pending_call_ids.clone()
    }

    fn resume<'py>(slf: Py<Self>, py: Python<'py>, results: &Bound<'_, PyDict>) -> PyResult<Bound<'py, PyAny>> {
        let results = results.clone().unbind();
        future_into_py(py, async move {
            let (ctx, resolved) = Python::attach(|py| slf.get().0.claim_results(py, results.bind(py)))?;
            drive_async(ctx, turn_fn(move |c, p| Box::pin(c.resume_futures(resolved, p)))).await
        })
    }

    /// Waits for one or more of the coroutine externals scheduled by earlier
    /// `resume_auto` calls to settle, delivers them, and drives to the next
    /// snapshot. Raises if there are no pending coroutines to await — e.g. on a
    /// snapshot restored via `load_snapshot`, whose scheduled coroutines lived in
    /// the previous process — without consuming it; resolve those manually.
    fn resume_auto(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        future_into_py(py, async move {
            let (ctx, mut join_set) = Python::attach(|py| {
                let snapshot = &slf.get().0.snapshot;
                snapshot.claim_with(py, |ctx| {
                    snapshot.check_checkout()?;
                    let join_set = Arc::clone(&ctx.pending_futures)
                        .try_lock_owned()
                        .map_err(snapshot_busy)?;
                    if join_set.is_empty() {
                        Err(PyRuntimeError::new_err(
                            "No pending async tasks but ResolveFutures requested",
                        ))
                    } else {
                        Ok(join_set)
                    }
                })
            })?;
            let answer = TurnAnswer::wait_for_futures(&mut join_set).await;
            drop(join_set);
            let answer = discard_on_answer_error(&ctx.checkout, answer).await?;
            drive_async(ctx, turn_fn(move |c, p| Box::pin(answer.resume(c, p)))).await
        })
    }

    /// End this feed at the suspension, keeping changes already made to the session.
    fn abort(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        future_into_py(py, async move {
            slf.get().0.snapshot.abort().await?;
            Ok(None::<()>)
        })
    }

    fn dump(&self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        self.0.snapshot.dump(py)
    }

    fn __repr__(&self) -> String {
        format!("AsyncFutureSnapshot(pending_call_ids={:?})", self.0.pending_call_ids)
    }
}

// =============================================================================
// MontyComplete — terminal value (shared by sync and async)
// =============================================================================

/// The result of a completed `feed_start` execution. `output` converts the
/// final value from monty's representation to a Python object on each access.
#[pyclass(name = "MontyComplete", module = "pydantic_monty", frozen)]
pub struct MontyComplete {
    value: MontyObject,
    instances: InstanceStore,
}

#[pymethods]
impl MontyComplete {
    #[getter]
    fn output(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        decode_result(py, &self.value, &self.instances)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let output = self.output(py)?;
        Ok(format!("MontyComplete(output={})", output.bind(py).repr()?))
    }
}
