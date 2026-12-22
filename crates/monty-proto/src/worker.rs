//! The transport-agnostic Monty protocol worker state machine.
//!
//! [`Worker`] is the REPL session worker that both `monty subprocess` (native,
//! over stdio pipes) and the browser wasm worker (over `postMessage`) drive. It
//! consumes [`pb::ClientRequest`]s and emits [`pb::WorkerEvent`]s through an
//! [`EventSink`], so the same turn logic serves any byte channel — the only
//! difference between transports is the sink and how requests are read.
//!
//! The worker is strictly turn-based: one request in, zero or more streamed
//! `Print` and `StreamedCalls` events out, then exactly one turn-ending event
//! (see `monty-proto` for the schema and protocol rules).
//!
//! Crash isolation is the entire point: a host must treat a worker that exits
//! (or EOFs) *without* a `FatalError` event as crashed — stack overflows and
//! allocator aborts produce no final frame. This crate has no opinion on how
//! the host transport surfaces that; it only ensures every *graceful* turn ends
//! with exactly one turn-ending event.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashSet},
    iter, mem,
    time::{Duration, Instant},
};

use monty::{
    CheckedSource, Dump, MontyRepl, ReplProgress, ReplStartError, Session, SessionRef, dump,
    type_check_nesting_exception,
};
use monty_type_checking::{
    ImportFiles, ImportSearch, MAX_IMPORT_MODULES, MAX_IMPORT_SOURCE_BYTES, SourceFile, TypeCheckContext, TypeChecker,
    scan_imports, top_level_names,
};
use monty_types::{
    AssertMessageAnnotations, CHECKER_MODULE_NAMES, CompileOptions, ExcType, ExecutionClock, ExtFunctionResult,
    IMPORT_PRELUDE_MODULES, IMPORT_STUBS_CALL_ID, ModuleFile, ModuleStub, MontyException, MontyObject, NamedValues,
    OsFunctionCall, OsPolicy, PrintStream, PrintWriter, PrintWriterCallback, ResourceLimits, ResourceTracker,
    SANDBOX_MODULE_NAMES, SOURCE_SCAN_THRESHOLD, SourceRange, TypeCheckState, TypeCheckingConfig,
    measure_into_baseline, release_from_baseline,
};

use super::{
    BudgetVec, DEFAULT_PRINT_FLUSH_INTERVAL, FrameError, FrameReader, MAX_FRAME_LEN, ProtoConvertError,
    WireFunctionCall, check_protocol_version, exceeds_max_frame_len, ext_result_from_proto, future_results_from_proto,
    named_values_from_proto, os_call_from_proto, os_call_to_proto, pb, write_frame,
};
use crate::{
    convert::{import_stub_offers, limits::micros_field},
    wire::uuid_to_pb,
};

/// First client protocol version that can service `OsCall.write_bytes_at`.
///
/// Older clients still get sequential `wb` writes through the original write/append calls.
const POSITIONAL_WRITES_PROTOCOL_VERSION: u32 = 9;

/// A sink for framed [`pb::WorkerEvent`]s, decoupling the worker from its
/// transport.
///
/// The native subprocess implements this over stdout; the wasm worker buffers
/// frames for the host to read (see [`VecEventSink`]). `send` frames the event
/// (4-byte LE length prefix + protobuf) exactly as `monty-proto`'s
/// [`write_frame`] does.
///
/// `Err` is a transport failure the caller treats as terminal: a broken pipe
/// (the client is gone) for stdout, or — for an in-memory buffer that cannot
/// fail on I/O — only an oversize frame, which [`write_frame`] rejects *before*
/// buffering any bytes, so the stream stays in sync and the worker can recover.
pub trait EventSink {
    /// Frames and emits one event.
    fn send(&mut self, event: &pb::WorkerEvent) -> Result<(), FrameError>;

    /// Called once a `Configure` carrying a first request is accepted, before
    /// that request runs: a host bounding the process from outside (the
    /// subprocess shell's allocator ceiling) must apply the session's budget first.
    fn session_opened(&mut self, _budget: SessionBudget) {}
}

/// An [`EventSink`] that appends framed events to an in-memory buffer.
///
/// Used by the wasm worker, which collects a turn's frames and hands the whole
/// buffer back to the host in one `postMessage`, and by tests that drive
/// [`Worker`] in-process. [`Self::take`] yields the accumulated frames and
/// resets the buffer for the next turn.
#[derive(Default)]
pub struct VecEventSink {
    frames: Vec<u8>,
}

impl VecEventSink {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the frames buffered since the last call and clears the buffer.
    pub fn take(&mut self) -> Vec<u8> {
        mem::take(&mut self.frames)
    }
}

impl EventSink for VecEventSink {
    fn send(&mut self, event: &pb::WorkerEvent) -> Result<(), FrameError> {
        // `Vec<u8>: io::Write` never fails on I/O, so the only error this can
        // surface is `FrameTooLarge`, which `write_frame` raises before
        // appending anything.
        write_frame(&mut self.frames, event)
    }
}

/// What the host loop should do after [`Worker::handle`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleOutcome {
    /// Keep serving the next request.
    Continue,
    /// The worker received `Shutdown` and should exit cleanly.
    Shutdown,
    /// The worker emitted a `FatalError` (e.g. client/worker version skew) and
    /// must terminate. Distinct from `Shutdown` so a native host can exit with
    /// a non-zero status; a message-based host treats it like `Shutdown`.
    Fatal,
}

/// Runs one buffered turn: reads exactly one framed `ClientRequest` from
/// `request_frame`, handles it on `worker`, and returns the concatenated framed
/// events (zero or more `Print`s then one turn-ending event) plus what the host
/// should do next.
///
/// This is the per-turn entry point for a message-based transport such as a
/// wasm Web Worker, where each `postMessage` carries one request frame and the
/// reply carries that turn's frames. It mirrors the native shell's stdio loop
/// body — malformed frames become a `protocol_violation` (recoverable) or a
/// `FatalError` (desync), and an unrecoverable oversize event becomes a
/// `FatalError` — but writes to an in-memory buffer instead of a pipe.
///
/// Unlike a streaming transport, `Print` events are buffered for the whole turn
/// and returned together rather than delivered incrementally.
pub fn dispatch_frame(worker: &mut Worker, request_frame: &[u8]) -> (Vec<u8>, HandleOutcome) {
    let mut sink = VecEventSink::new();
    let outcome = dispatch_into(worker, request_frame, &mut sink);
    (sink.take(), outcome)
}

/// Decodes and handles one request frame, sending all resulting frames to
/// `sink`. Factored out of [`dispatch_frame`] so the framing/recovery decisions
/// stay separate from buffer ownership.
fn dispatch_into(worker: &mut Worker, request_frame: &[u8], sink: &mut VecEventSink) -> HandleOutcome {
    let mut reader = FrameReader::new(request_frame);
    match reader.read::<pb::ClientRequest>() {
        Ok(Some(request)) => match worker.handle(request, sink) {
            Ok(outcome) => outcome,
            // an oversize turn-ending event was rejected before any bytes were
            // buffered, so the reply is still parseable — but an oversize
            // suspension (or any unrecoverable error) leaves no resume point,
            // so emit a fatal last gasp and stop the worker
            Err(FrameError::FrameTooLarge { len, max }) => {
                let _ = sink.send(
                    &worker.fatal_event(&format!("response frame of {len} bytes exceeds maximum of {max} bytes")),
                );
                HandleOutcome::Shutdown
            }
            // `VecEventSink` cannot fail on I/O, so this is unreachable in
            // practice; treat any other transport error as terminal anyway
            Err(_) => HandleOutcome::Shutdown,
        },
        // an empty buffer carries no request — nothing to do
        Ok(None) => HandleOutcome::Continue,
        // the frame decoded structurally but its payload was invalid (bad
        // dates, unknown enum names); the buffer is in sync, so answer with a
        // recoverable violation and keep serving
        Err(FrameError::Decode(err)) => {
            let _ = sink.send(&protocol_violation(&format!("malformed request: {err}")));
            HandleOutcome::Continue
        }
        // framing itself is broken — unrecoverable by design
        Err(err) => {
            let _ = sink.send(&worker.fatal_event(&format!("malformed request frame: {err}")));
            HandleOutcome::Shutdown
        }
    }
}

/// The current sandbox budget visible to an external host.
///
/// Hosts use the memory fields to arm their allocator and `max_suspensions` to
/// restore their accounting.
#[derive(Debug, Default, Clone, Copy)]
pub struct SessionBudget {
    /// `max_memory` in bytes; `None` when unlimited, or when no session exists.
    pub max_memory: Option<usize>,
    /// Whether the session type checks each fed snippet.
    pub type_check: bool,
    /// Maximum suspensions the host may service; enforced outside the worker.
    /// `None` only when no session exists.
    pub max_suspensions: Option<usize>,
    /// Host-enforced sleep budget; `None` when unlimited or no session exists.
    pub max_total_sleep: Option<Duration>,
}

/// REPL session state of the worker.
enum SessionState {
    /// No repl materialized yet. `Some` once `Configure` has stored the config
    /// (the repl is built lazily on the first `Feed` / `Dump`); `None` on a
    /// freshly spawned or just-`Reset` worker, before `Configure`. `Load` is
    /// valid only from here — it cannot clobber a started session.
    Configured(Option<Box<pb::Configure>>),
    /// Session ready for the next `Feed`.
    Ready(Box<MontyRepl>),
    /// Mid-feed, waiting for a resume request. Never holds
    /// `ReplProgress::Complete` — completion ends the turn immediately.
    Suspended(Box<ReplProgress>),
    /// A feed awaiting an import answer before type checking.
    AwaitingTypeCheck(Box<PendingFeed>, TypeCheckRequest),
}

/// The outstanding request of a feed that has not started running.
enum TypeCheckRequest {
    Stubs(Vec<String>),
    File(ImportSearch),
}

/// A feed held until its type-check dependencies are resolved.
struct PendingFeed {
    repl: Box<MontyRepl>,
    code: String,
    inputs: NamedValues,
    imports: Option<ImportFiles>,
    /// A file lookup waiting for its root's host stub reply.
    next_search: Option<ImportSearch>,
    /// Whether to ask the host for files that are not already cached by the VM.
    search_files: bool,
    /// The prelude replays prior bindings and only resolves already-loaded sources.
    replaying_imports: bool,
}

/// All state of one protocol worker: the current REPL session plus the
/// per-session metadata (script name, type-check context) that lives outside
/// the repl.
///
/// The worker performs no filesystem I/O: mounts are host configuration the
/// client handles entirely by servicing filesystem `OsCall` events itself, so
/// no mount state (or host path) ever reaches the worker.
///
/// Drive it by reading framed [`pb::ClientRequest`]s from the host transport
/// and passing each to [`Self::handle`] along with an [`EventSink`]; the worker
/// streams `Print` and `StreamedCalls` events and one turn-ending event per request.
#[expect(clippy::struct_excessive_bools, reason = "independent session and worker flags")]
pub struct Worker {
    state: SessionState,
    /// Script name of the current session (used for error and type-check
    /// diagnostics).
    script_name: String,
    /// The session's checker: taken from `warm_checker` or built by the first
    /// type-checked feed, and always dropped on reset.
    type_checker: Option<TypeChecker>,
    /// Built by [`Self::warm_up`] between sessions. No session writes to it until
    /// it is moved into `type_checker`, so it can outlive sessions that never type-check.
    warm_checker: Option<TypeChecker>,
    /// Bytes [`Self::warm_up`] added to the baseline for the checker now in `warm_checker`,
    /// or in `type_checker` once a session takes it; [`Self::reset`] releases them.
    warm_checker_cost: usize,
    /// Whether [`Self::warm_up`] builds `warm_checker`.
    prewarm_type_checker: bool,
    /// `Some` when the session was created with `type_check: true`.
    type_check: Option<TypeCheckState>,
    /// How long [`ProtoPrint`] may hold buffered output, from the session's
    /// `Configure`. `Duration::ZERO` means line buffering (see the field's
    /// documentation in the schema).
    print_flush_interval: Duration,
    /// The session's `OsPolicy` from `Configure`, applied when creating the REPL or restoring one by `Load`.
    os_policy: OsPolicy,
    /// Set for clients below [`POSITIONAL_WRITES_PROTOCOL_VERSION`], which cannot handle positional binary writes.
    legacy_binary_writes: bool,
    /// Host module stubs received through `import_stubs` or restored by `Load`.
    module_stubs: Vec<ModuleStub>,
    /// The client set `Configure.accepts_streamed_calls`, so calls to async host
    /// functions stream as `StreamedCalls` instead of suspending.
    accepts_streamed_calls: bool,
    /// The current feed's `Feed.stream_async_calls`; started calls also need `accepts_streamed_calls`.
    feed_streams_async_calls: bool,
    /// The current feed's `Feed.async_functions`: calls to these names start
    /// like calls to an async host function value. Replaced by every `Feed`.
    feed_async_functions: HashSet<String>,
    /// Calls this session has started without suspending, held under
    /// `max_suspensions` as the client holds its suspension count.
    calls_streamed: usize,
}

impl Default for Worker {
    fn default() -> Self {
        Self {
            state: SessionState::Configured(None),
            script_name: String::new(),
            type_checker: None,
            warm_checker: None,
            warm_checker_cost: 0,
            prewarm_type_checker: false,
            type_check: None,
            print_flush_interval: DEFAULT_PRINT_FLUSH_INTERVAL,
            os_policy: OsPolicy::default(),
            legacy_binary_writes: false,
            module_stubs: Vec::new(),
            accepts_streamed_calls: false,
            feed_streams_async_calls: false,
            feed_async_functions: HashSet::new(),
            calls_streamed: 0,
        }
    }
}

impl Worker {
    /// A worker whose [`Self::warm_up`] prepares a type checker between sessions.
    ///
    /// Trades roughly 6 MiB of idle memory per worker for skipping most of a session's first type check.
    /// Without type-checked sessions the warm checker is never used, so the memory is wasted.
    /// An unused checker's cost stays in `BASELINE_MEMORY` after the worker drops, so keep one such worker
    /// per process: a replacement's sessions get up to ~6 MiB extra headroom until the next arming.
    #[must_use]
    pub fn with_prewarmed_type_checker() -> Self {
        Self {
            prewarm_type_checker: true,
            ..Self::default()
        }
    }

    /// Builds the warm type checker when this worker has one enabled, none is built and no session is running.
    ///
    /// Call it at startup and after sending each turn-ending event, so the work falls between sessions;
    /// a request arriving mid-build waits for it.
    /// Its memory joins the worker baseline, so no session's `max_memory` pays for it.
    ///
    /// `Err` means the built-in warm-up snippet failed to check, a build bug rather than a runtime condition.
    /// The checker is kept either way: it is still correct, only less warm, so callers should report and carry on.
    pub fn warm_up(&mut self) -> Result<(), String> {
        if self.prewarm_type_checker
            && self.warm_checker.is_none()
            && matches!(self.state, SessionState::Configured(None))
        {
            let ((checker, warmed), cost) = measure_into_baseline(|| {
                let mut type_checker = TypeChecker::default();
                let warmed = type_checker.warm_up();
                (type_checker, warmed)
            });
            self.warm_checker = Some(checker);
            self.warm_checker_cost = cost;
            warmed
        } else {
            Ok(())
        }
    }

    /// Handles one request: streams any mid-turn events and emits exactly one
    /// turn-ending event through `sink`, then reports what the host loop should
    /// do next. `Err` means the sink is broken (for stdout, the client is
    /// gone).
    pub fn handle(
        &mut self,
        request: pb::ClientRequest,
        sink: &mut dyn EventSink,
    ) -> Result<HandleOutcome, FrameError> {
        let Some(kind) = request.kind else {
            sink.send(&protocol_violation("request has no kind"))?;
            return Ok(HandleOutcome::Continue);
        };

        let mut event = match kind {
            pb::client_request::Kind::Configure(mut configure) => {
                // An unsupported protocol version is fatal: the client may frame
                // or interpret later messages differently, so serving it risks a
                // silent desync. Emit the fatal last gasp and stop the worker.
                if let Err(refusal) = check_protocol_version(configure.protocol_version) {
                    sink.send(&self.fatal_event(&refusal))?;
                    return Ok(HandleOutcome::Fatal);
                }
                let first = configure.first.take();
                let reply = self.handle_configure(configure);
                match first {
                    Some(first) => self.handle_first(first, reply, sink),
                    None => reply,
                }
            }
            pb::client_request::Kind::Feed(feed) => self.handle_repl_feed(feed, sink),
            // The Monty sandbox has no host interpreter to install packages for;
            // dependency installation is only supported by the CPython worker.
            // Answer with a session-preserving error rather than a hard failure.
            pb::client_request::Kind::InstallDependencies(_) => error_event(
                ExcType::RuntimeError,
                "dependency installation is only supported by the CPython worker",
            ),
            pb::client_request::Kind::ResumeCall(resume) => self.handle_resume_call(resume, sink),
            pb::client_request::Kind::ResumeNameLookup(resume) => self.handle_resume_name_lookup(resume, sink),
            pb::client_request::Kind::ResumeFutures(resume) => self.handle_resume_futures(resume, sink),
            pb::client_request::Kind::AbortFeed(abort) => self.handle_abort_feed(abort, sink),
            pb::client_request::Kind::Dump(_) => self.handle_dump(),
            pb::client_request::Kind::Load(load) => self.handle_load(&load),
            pb::client_request::Kind::Reset(_) => {
                self.reset();
                ok_event()
            }
            pb::client_request::Kind::Shutdown(_) => {
                sink.send(&ok_event())?;
                return Ok(HandleOutcome::Shutdown);
            }
            // a liveness answer meant for a serving relay; it opens no turn,
            // so it gets no reply
            pb::client_request::Kind::Pong(_) => return Ok(HandleOutcome::Continue),
        };
        self.stamp_session_budget(&mut event);
        let sent = sink.send(&event);
        // a suspension announcement was *lent* the payload it announces, so
        // take it back before anything can observe the stored suspension
        // without it — on the failed-send path too, since the session may yet
        // be dumped or answered
        if let Err(err) = self.reclaim_suspension_payload(&mut event) {
            sink.send(&self.fatal_event(&format!("suspension payload could not be restored: {err}")))?;
            return Ok(HandleOutcome::Fatal);
        }
        if let Err(err) = sent {
            self.recover_send_error(&event, err, sink)?;
        }
        Ok(HandleOutcome::Continue)
    }

    /// Moves a suspension announcement's payload back into the suspension it
    /// announces, undoing the loan taken by [`suspension_event_function_call`]
    /// / [`suspension_event_os_call`]. A no-op for every other event.
    ///
    /// The gap this closes is short by construction: the payload is lent as the
    /// event is built and reclaimed as soon as [`Self::handle`] has sent it,
    /// with only timing stamps and print draining in between.
    ///
    /// `Err` means the wire arms and [`OsFunctionCall`] have drifted apart —
    /// the conversion back is total for a payload this worker just produced, so
    /// a failure would leave a suspension the client's answer can no longer be
    /// applied to. The caller makes that fatal rather than serving on.
    fn reclaim_suspension_payload(&mut self, event: &mut pb::WorkerEvent) -> Result<(), ProtoConvertError> {
        let SessionState::Suspended(progress) = &mut self.state else {
            return Ok(());
        };
        match (progress.as_mut(), &mut event.kind) {
            (ReplProgress::FunctionCall(call), Some(pb::worker_event::Kind::FunctionCall(announced))) => {
                call.args = mem::take(announced).into_call_args()?;
            }
            (ReplProgress::OsCall(call), Some(pb::worker_event::Kind::OsCall(announced)))
                if announced.call.is_some() =>
            {
                call.function_call = os_call_from_proto(mem::take(announced))?.1;
            }
            // any other pairing is an event that borrowed nothing
            _ => {}
        }
        Ok(())
    }

    /// What the session the worker is *currently* holding would run under.
    ///
    /// A host that bounds the worker process from outside the interpreter (the
    /// subprocess shell caps its own allocator) sizes that bound from this,
    /// after every request: the budget changes when a session is configured,
    /// restored from a dump with limits capped by `Configure`, or ended by `Reset`.
    #[must_use]
    pub fn session_budget(&self) -> SessionBudget {
        match &self.state {
            SessionState::Configured(Some(config)) => SessionBudget {
                max_memory: config
                    .limits
                    .as_ref()
                    .and_then(|limits| limits.max_memory_bytes)
                    .map(|v| usize::try_from(v).unwrap_or(usize::MAX)),
                type_check: config.type_check,
                // the wire default applies before the repl exists too
                max_suspensions: Some(ResourceLimits::from(config.limits.unwrap_or_default()).max_suspensions),
                max_total_sleep: config
                    .limits
                    .as_ref()
                    .and_then(|limits| limits.max_total_sleep_micros)
                    .map(Duration::from_micros),
            },
            SessionState::Configured(None) => SessionBudget::default(),
            SessionState::Ready(repl) => self.tracker_budget(repl.tracker()),
            SessionState::Suspended(progress) => self.tracker_budget(progress.tracker()),
            SessionState::AwaitingTypeCheck(pending, _) => self.tracker_budget(pending.repl.tracker()),
        }
    }

    /// The budget of a materialized session, whose limits live in its tracker.
    fn tracker_budget(&self, tracker: &ResourceTracker) -> SessionBudget {
        SessionBudget {
            max_memory: tracker.max_memory(),
            type_check: self.type_check.is_some(),
            max_suspensions: Some(tracker.max_suspensions()),
            max_total_sleep: tracker.max_total_sleep(),
        }
    }

    /// Builds a timing-stamped `FatalError` event for an unrecoverable
    /// condition the host detected (frame desync, oversize request). The host
    /// sends it and exits right after; it is the worker's parseable last gasp.
    #[must_use]
    pub fn fatal_event(&self, message: &str) -> pb::WorkerEvent {
        let mut event = fatal_error_event(message);
        // fatal paths bypass `handle`, so stamp timing here to keep the
        // "every turn-ending event carries timing" contract intact
        self.stamp_session_budget(&mut event);
        event
    }

    /// Recovers from a failure to write a turn-ending event.
    ///
    /// [`write_frame`] rejects an oversize frame *before* writing any bytes, so
    /// the stream stays synced and an oversize event (a large `Complete`, or a
    /// `DumpResult` while suspended) can be answered with a clean,
    /// session-preserving error. An oversize *suspension announcement* is
    /// unrecoverable — the worker is suspended but the client never learned the
    /// resume point — so it propagates to the host loop's fatal handling, as
    /// does any genuine I/O break.
    fn recover_send_error(
        &mut self,
        failed: &pb::WorkerEvent,
        err: FrameError,
        sink: &mut dyn EventSink,
    ) -> Result<(), FrameError> {
        let announces_suspension = matches!(
            failed.kind,
            Some(
                pb::worker_event::Kind::FunctionCall(_)
                    | pb::worker_event::Kind::OsCall(_)
                    | pb::worker_event::Kind::NameLookup(_)
                    | pb::worker_event::Kind::ResolveFutures(_)
            )
        );
        match err {
            FrameError::FrameTooLarge { len, max } if !announces_suspension => {
                let mut event = error_event(
                    ExcType::RuntimeError,
                    &format!("result frame of {len} bytes exceeds the maximum of {max} bytes"),
                );
                self.stamp_session_budget(&mut event);
                sink.send(&event)
            }
            other => Err(other),
        }
    }

    /// Stamps session timing and client-enforced limits onto an event.
    ///
    /// Reported timing drives the client's backstop. Fields are absent without
    /// a session.
    fn stamp_session_budget(&self, event: &mut pb::WorkerEvent) {
        if matches!(
            event.kind,
            Some(pb::worker_event::Kind::Error(_) | pb::worker_event::Kind::TypingError(_))
        ) {
            event.feed_suspended = Some(matches!(
                self.state,
                SessionState::Suspended(_) | SessionState::AwaitingTypeCheck(..)
            ));
        }
        let tracker = match &self.state {
            SessionState::Ready(repl) => repl.tracker(),
            SessionState::Suspended(progress) => progress.tracker(),
            SessionState::AwaitingTypeCheck(pending, _) => pending.repl.tracker(),
            // no repl materialized yet → no tracker to report
            SessionState::Configured(_) => return,
        };
        stamp_budget(event, tracker);
    }

    /// Stores the session config; the repl is built lazily by [`ensure_repl`]
    /// on the first feed/dump (or restored by `Load` instead). Valid only on a
    /// not-yet-configured worker; invalid settings are a `SessionRefused`.
    fn handle_configure(&mut self, configure: pb::Configure) -> pb::WorkerEvent {
        if matches!(self.state, SessionState::Configured(None)) {
            // Applied on arrival rather than in `ensure_repl`, which a `Load`
            // never reaches: a dump restores the repl directly, and print
            // pacing is a delivery setting the dump does not carry.
            // Absent means an older client, or one with no opinion; both get
            // the default rather than the line buffering that predates it.
            self.print_flush_interval = configure
                .print_flush_interval_ms
                .map_or(DEFAULT_PRINT_FLUSH_INTERVAL, |ms| Duration::from_millis(u64::from(ms)));
            // Also a delivery setting: a `Load` after this `Configure` gets it too.
            self.accepts_streamed_calls = configure.accepts_streamed_calls;
            if let Some(clock) = configure.execution_clock {
                let Ok(clock) = pb::ExecutionClock::try_from(clock) else {
                    return session_refused("invalid execution_clock");
                };
                if !ExecutionClock::from(clock).is_available() {
                    return session_refused("CPU execution clock is unavailable");
                }
            }
            // Reject invalid settings on the Configure turn.
            self.os_policy = match configure.os_policy.clone().map(OsPolicy::try_from) {
                None => OsPolicy::default(),
                Some(Ok(os_policy)) => os_policy,
                Some(Err(err)) => return session_refused(&format!("invalid os_policy: {err}")),
            };
            // ty walks the stubs with every feed, unguarded.
            if let Some(stubs) = &configure.type_check_stubs
                && type_check_nesting_exception(stubs, "repl_type_stubs.pyi", SOURCE_SCAN_THRESHOLD).is_err()
            {
                return session_refused("invalid type_check_stubs: Source is too deeply nested");
            }
            let clock = configure.execution_clock.unwrap_or(pb::ExecutionClock::Wall as i32);
            self.legacy_binary_writes = configure.protocol_version < POSITIONAL_WRITES_PROTOCOL_VERSION;
            let limits: ResourceLimits = configure.limits.unwrap_or_default().into();
            self.state = SessionState::Configured(Some(Box::new(configure)));
            let mut event = ok_event();
            event.execution_clock = Some(clock);
            event.applied_limits = Some((&limits).into());
            event
        } else {
            // the worker still holds a session, so this is the client's bug, not a refusal
            protocol_violation("Configure while a session already exists")
        }
    }

    /// Runs the first request a `Configure` carried, given that `Configure`'s
    /// reply: any other reply than `Ok` answers for the request, which never
    /// runs, while an accepted session arms its budget first and lends its
    /// clock to the reply.
    fn handle_first(
        &mut self,
        first: pb::configure::First,
        configured: pb::WorkerEvent,
        sink: &mut dyn EventSink,
    ) -> pb::WorkerEvent {
        if !matches!(configured.kind, Some(pb::worker_event::Kind::Ok(_))) {
            return configured;
        }
        sink.session_opened(self.session_budget());
        let mut event = match first {
            pb::configure::First::Feed(feed) => {
                let mut reply = self.handle_repl_feed(feed, sink);
                reply.applied_limits = configured.applied_limits;
                reply
            }
            pb::configure::First::Load(load) => self.handle_load(&load),
        };
        event.execution_clock = configured.execution_clock;
        event
    }

    /// Materializes the repl from the stored config the first time the session
    /// runs (feed/dump), applying the config's script name, limits, and
    /// type-check setup. A no-op once the repl exists; errors only if the
    /// worker was never configured (which the pool's `Configure`-first checkout
    /// prevents in normal operation).
    fn ensure_repl(&mut self) -> Result<(), Box<pb::WorkerEvent>> {
        let config = match &mut self.state {
            SessionState::Configured(config) => config.take(),
            // already materialized (or mid-feed) — nothing to do here
            SessionState::Ready(_) | SessionState::Suspended(_) | SessionState::AwaitingTypeCheck(..) => return Ok(()),
        };
        let Some(config) = config else {
            return Err(Box::new(protocol_violation("session has not been configured")));
        };
        let type_check_config = TypeCheckingConfig::from(config.as_ref());
        // Destructured exhaustively on purpose: a new `Configure` field must
        // fail to compile here until the worker decides what to do with it.
        let pb::Configure {
            script_name,
            limits,
            execution_clock,
            type_check,
            type_check_stubs,
            assert_message_annotations,
            import_prelude,
            // read above, through the accessor that validates the enum number
            type_check_format: _,
            type_check_color: _,
            // range-checked when `Configure` arrived
            protocol_version: _,
            // informational only — never checked
            monty_version: _,
            // applied when the `Configure` arrived, so a `Load` honors it too
            print_flush_interval_ms: _,
            // validated and stored when the `Configure` arrived
            os_policy: _,
            // a relay's concern; the worker never stores sessions
            persistence: _,
            // a relay's concern; the worker has no profiles
            profile: _,
            // applied when the `Configure` arrived, so a `Load` honors it too
            accepts_streamed_calls: _,
            // taken and run when the `Configure` arrived
            first: _,
        } = *config;
        let limits = limits.unwrap_or_default().into();
        self.script_name = script_name;
        // A name the host's stubs declare is the host's to supply, so the prelude leaves it unbound
        // for `external_lookup`, at runtime and in the checker alike.
        let host_names = match &type_check_stubs {
            Some(stubs) if type_check && import_prelude => top_level_names(stubs),
            _ => BTreeSet::new(),
        };
        let prelude_source = |statement| {
            if import_prelude {
                import_prelude_source(statement, &host_names)
            } else {
                String::new()
            }
        };
        self.type_check = type_check.then(|| {
            // Later snippets are checked against the stubs file, where `import` lines are not
            // re-exported: the prelude goes there for earlier definitions and in the imports for new code.
            let checker_prelude = prelude_source("import");
            let mut committed_stubs = type_check_stubs.unwrap_or_default();
            // One line, on the blank line that otherwise precedes the first snippet, keeps
            // the line numbers of diagnostics that point into the stubs file.
            if !committed_stubs.is_empty() && !committed_stubs.ends_with('\n') {
                committed_stubs.push('\n');
            }
            committed_stubs.push_str(&checker_prelude.trim_end().replace("\nimport ", ", "));
            TypeCheckState {
                committed_stubs,
                pending_snippet: None,
                config: type_check_config,
                committed_imports: checker_prelude,
                pending_imports: String::new(),
                asked_modules: Vec::new(),
                offered_modules: BTreeSet::new(),
                pending_module_files: BTreeMap::new(),
                cached_type_files: BTreeMap::new(),
            }
        });
        // Missing field means an older client; the feature defaults to on.
        let options = CompileOptions {
            assert_message_annotations: assert_message_annotations.map_or_else(
                AssertMessageAnnotations::default,
                AssertMessageAnnotations::from_max_bytes,
            ),
            // Not on the wire: every host gets the default.
            source_scan_threshold: SOURCE_SCAN_THRESHOLD,
        };
        let mut repl = MontyRepl::new(
            &self.script_name,
            ResourceTracker::new(limits).with_execution_clock(
                pb::ExecutionClock::try_from(execution_clock.unwrap_or_default())
                    .expect("validated clock")
                    .into(),
            ),
            options,
        )
        .with_os_policy(self.os_policy.clone());
        repl.set_legacy_binary_writes(self.legacy_binary_writes);
        // Lazy imports bind the names without loading a module, so the prelude cannot suspend or print.
        // It runs unnumbered, so the first fed snippet is still `<python-input-0>`.
        let prelude = if import_prelude {
            repl.feed_run_unnumbered(
                &prelude_source("lazy import"),
                "<import-prelude>",
                NamedValues::default(),
                PrintWriter::Disabled,
            )
        } else {
            Ok(MontyObject::none())
        };
        self.state = SessionState::Ready(Box::new(repl));
        match prelude {
            Ok(_) => Ok(()),
            Err(exc) => Err(Box::new(error_event_from(&exc))),
        }
    }

    /// Checks source nesting and requests missing host stubs before starting a feed.
    fn handle_repl_feed(&mut self, feed: pb::Feed, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        if let Err(event) = self.ensure_repl() {
            return *event;
        }
        if !matches!(self.state, SessionState::Ready(_)) {
            return protocol_violation("Feed without a session ready for input");
        }
        let inputs = match named_values_from_proto(feed.inputs, feed.values) {
            Ok(inputs) => inputs,
            Err(err) => return protocol_violation(&format!("invalid inputs: {err}")),
        };
        let SessionState::Ready(mut repl) = mem::replace(&mut self.state, SessionState::Configured(None)) else {
            unreachable!("checked Ready above");
        };
        self.feed_streams_async_calls = feed.stream_async_calls;
        self.feed_async_functions = feed.async_functions.into_inner().into_iter().collect();
        // Check nesting before the import scan, ty or the compiler parses the snippet.
        let code = feed.code;
        let checked = match repl.check_source(&code) {
            Ok(checked) => checked,
            Err(error) => {
                self.state = SessionState::Ready(repl);
                return error_event_from(&error);
            }
        };
        // The working directory persists in the REPL (including `os.chdir`); the client
        // sends one only to switch it, and the switch holds whatever the feed's outcome.
        if !feed.cwd.is_empty() {
            repl.set_cwd(&feed.cwd);
        }
        // snippets fed with skip_type_check never become type-check context:
        // the caller explicitly excluded them from checking, so later snippets
        // must not be checked against their (unchecked) bindings either
        let type_checked = !feed.skip_type_check && self.type_check.is_some();
        // The import scan and ty both parse the snippet and recurse through its AST unguarded.
        // `check_source` already ran the lexer scan, so only the AST walk is left.
        if type_checked && let Err(error) = type_check_nesting_exception(&code, &self.script_name, usize::MAX) {
            self.state = SessionState::Ready(repl);
            return error_event_from(&error);
        }
        if type_checked && let Some(state) = &mut self.type_check {
            let snippet_imports = scan_imports(&code);
            state.pending_snippet = Some(code.clone());
            state.pending_imports = snippet_imports.prelude;
            let search_files = feed.resolve_type_check_imports;
            let imports = (search_files || repl.has_cached_file_modules() || !state.cached_type_files.is_empty())
                .then(ImportFiles::default);
            // Each host stub answer is final for the session. File misses are not.
            let mut unasked = snippet_imports.modules.into_iter().filter(|module| {
                let name = module.name.as_str();
                !SANDBOX_MODULE_NAMES.contains(&name)
                    && !CHECKER_MODULE_NAMES.contains(&name)
                    && !state.asked_modules.iter().any(|asked| asked == name)
                    && !repl.is_file_module_cached(name)
            });
            let ask_stubs = unasked.next().map(|first| {
                let position = SourceRange::new(
                    &repl.next_script_name(),
                    first.range.start().to_u32(),
                    first.range.end().to_u32(),
                );
                let asked = iter::once(first.name)
                    .chain(unasked.map(|module| module.name))
                    .collect();
                (asked, position)
            });
            if imports.is_none() && ask_stubs.is_none() {
                return self.start_feed(repl, checked, inputs, true, sink);
            }
            let mut pending = Box::new(PendingFeed {
                repl,
                code,
                inputs,
                imports,
                next_search: None,
                search_files,
                replaying_imports: false,
            });
            if let Some(imports) = &mut pending.imports
                && let Err(message) = imports.scan(&pending.code, None)
            {
                return self.fail_pending_feed(pending, &type_check_import_error(message));
            }
            if let Some((asked, position)) = ask_stubs {
                self.request_type_check_stubs(pending, asked, &position)
            } else {
                self.resolve_type_check_files(pending, sink)
            }
        } else {
            self.start_feed(repl, checked, inputs, false, sink)
        }
    }

    /// Optionally type-checks, injects inputs and executes to the turn-ending event.
    fn start_feed(
        &mut self,
        repl: Box<MontyRepl>,
        checked: CheckedSource<'_>,
        inputs: NamedValues,
        type_checked: bool,
        sink: &mut dyn EventSink,
    ) -> pb::WorkerEvent {
        if type_checked && let Some(event) = self.type_check_feed(checked.code()) {
            self.state = SessionState::Ready(repl);
            self.discard_pending_snippet();
            return event;
        }
        if let Some(state) = &mut self.type_check {
            state
                .pending_module_files
                .retain(|module, file| file.is_stub() || !repl.is_file_module_cached(module));
            if let Err(exc) = retain_type_files(state) {
                self.state = SessionState::Ready(repl);
                self.discard_pending_snippet();
                return error_event_from(&exc);
            }
        }
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let result = repl.feed_start_checked(checked, inputs, PrintWriter::Callback(&mut print));
        let event = self.drive(result, &mut print);
        print.drain();
        event
    }

    /// Suspends the preflight to ask the host what modules and stubs it provides.
    fn request_type_check_stubs(
        &mut self,
        pending: Box<PendingFeed>,
        asked: Vec<String>,
        position: &SourceRange,
    ) -> pb::WorkerEvent {
        let ask = OsFunctionCall::ImportStubs(asked.clone());
        self.state = SessionState::AwaitingTypeCheck(pending, TypeCheckRequest::Stubs(asked));
        event(pb::worker_event::Kind::OsCall(os_call_to_proto(
            IMPORT_STUBS_CALL_ID,
            ask,
            false,
            position,
        )))
    }

    /// Reuses loaded sources and retained type files before asking the host.
    fn resolve_type_check_files(&mut self, mut pending: Box<PendingFeed>, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        if let Some(imports) = &mut pending.imports {
            let state = self.type_check.as_ref().expect("file discovery in a type-checked feed");
            loop {
                let search = pending
                    .next_search
                    .take()
                    .or_else(|| imports.next_search(pending.repl.cwd()));
                let Some(search) = search else {
                    if pending.replaying_imports {
                        break;
                    }
                    pending.replaying_imports = true;
                    if let Err(message) = imports.scan(&state.committed_imports, None) {
                        return self.fail_pending_feed(pending, &type_check_import_error(message));
                    }
                    continue;
                };
                let loaded = pending.repl.cached_module_source(&search.args.module);
                let retained = state.cached_type_files.get(&search.args.module).filter(|file| {
                    if let Some((path, _)) = loaded {
                        // The runtime cache takes precedence except for the loaded file's own stub.
                        file.is_stub() && file.path.strip_suffix('i') == Some(path)
                    } else {
                        search.args.candidates_with_stubs(true).any(|path| path == file.path)
                    }
                });
                let file = retained.cloned().or_else(|| {
                    loaded.map(|(path, source)| ModuleFile {
                        path: path.to_owned(),
                        source: source.to_owned(),
                    })
                });
                if let Some(file) = file {
                    if let Err(exc) = add_type_check_file(imports, search.args.module, file) {
                        return self.fail_pending_feed(pending, &exc);
                    }
                } else if pending.search_files
                    && !pending.replaying_imports
                    && !pending.repl.is_file_module_cached(&search.args.module)
                {
                    let root = search.args.module.split('.').next().expect("module has a root");
                    if state.offered_modules.contains(root) {
                        continue;
                    }
                    let position = SourceRange::new(&pending.repl.next_script_name(), 0, 0);
                    if !state.asked_modules.iter().any(|name| name == root) {
                        let asked = vec![root.to_owned()];
                        pending.next_search = Some(search);
                        return self.request_type_check_stubs(pending, asked, &position);
                    }
                    let ask = OsFunctionCall::ImportTypeFile(search.args.clone());
                    self.state = SessionState::AwaitingTypeCheck(pending, TypeCheckRequest::File(search));
                    return event(pb::worker_event::Kind::OsCall(os_call_to_proto(
                        IMPORT_STUBS_CALL_ID,
                        ask,
                        false,
                        &position,
                    )));
                }
            }
        }
        let files = match pending.imports.take().map(ImportFiles::into_files).transpose() {
            Ok(files) => files.unwrap_or_default(),
            Err(exc) => return self.fail_pending_feed(pending, &exc),
        };
        let PendingFeed { repl, code, inputs, .. } = *pending;
        if let Some(state) = &mut self.type_check {
            state.pending_module_files = files;
        }
        // already found within the bound on arrival, so this cannot fail
        let checked = match repl.check_source(&code) {
            Ok(checked) => checked,
            Err(error) => {
                self.state = SessionState::Ready(repl);
                self.discard_pending_snippet();
                return error_event_from(&error);
            }
        };
        self.start_feed(repl, checked, inputs, true, sink)
    }

    /// Applies a preflight reply. Malformed replies leave the request pending.
    fn handle_resume_type_check(&mut self, resume: pb::ResumeCall, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        let SessionState::AwaitingTypeCheck(pending, request) = &mut self.state else {
            unreachable!("checked by the caller");
        };
        if resume.call_id != IMPORT_STUBS_CALL_ID {
            return protocol_violation(&format!(
                "ResumeCall call_id {} does not match {IMPORT_STUBS_CALL_ID}",
                resume.call_id
            ));
        }
        let Some(wire_result) = resume.result else {
            return protocol_violation("ResumeCall has no result");
        };
        let result = if matches!(wire_result.kind, Some(pb::ext_function_result::Kind::NotHandled(_))) {
            ExtFunctionResult::NotFound(String::new())
        } else {
            match ext_result_from_proto(wire_result, resume.values) {
                Ok(result) => result,
                Err(err) => return protocol_violation(&format!("invalid result: {err}")),
            }
        };
        let failure = match (request, result) {
            (
                TypeCheckRequest::Stubs(asked),
                result @ (ExtFunctionResult::Return(_) | ExtFunctionResult::NotFound(_)),
            ) => {
                let state = self.type_check.as_mut().expect("stub request in a type-checked feed");
                if let ExtFunctionResult::Return(answer) = result {
                    let stubs = match import_stub_offers(&answer, asked, &mut state.offered_modules) {
                        Ok(stubs) => stubs,
                        Err(message) => return protocol_violation(&message),
                    };
                    for stub in stubs {
                        if !self.module_stubs.iter().any(|known| known.module() == stub.module()) {
                            self.module_stubs.push(stub);
                        }
                    }
                }
                state.asked_modules.append(asked);
                None
            }
            (TypeCheckRequest::Stubs(_), ExtFunctionResult::Future(_)) => {
                return protocol_violation("import_stubs cannot be answered with a future");
            }
            (TypeCheckRequest::Stubs(_), ExtFunctionResult::ModuleFile(_)) => {
                return protocol_violation("import_stubs cannot be answered with a module file");
            }
            (TypeCheckRequest::File(search), ExtFunctionResult::ModuleFile(file)) => {
                if !search.args.candidates_with_stubs(true).any(|path| path == file.path) {
                    return protocol_violation("type-check import answered with a path outside its candidates");
                }
                let imports = pending.imports.as_mut().expect("file discovery in progress");
                add_type_check_file(imports, mem::take(&mut search.args.module), file).err()
            }
            (TypeCheckRequest::File(_), ExtFunctionResult::Future(_)) => {
                return protocol_violation("type-check import cannot be answered with a future");
            }
            (TypeCheckRequest::File(search), ExtFunctionResult::Error(exc)) => pending
                .imports
                .as_mut()
                .expect("file discovery in progress")
                .record_read_error(search, exc)
                .err(),
            (TypeCheckRequest::Stubs(_), ExtFunctionResult::Error(exc)) => Some(exc),
            (TypeCheckRequest::File(_), ExtFunctionResult::NotFound(_)) => None,
            (TypeCheckRequest::File(_), ExtFunctionResult::Return(_)) => {
                return protocol_violation("type-check import must be answered with a module file or not-found");
            }
        };
        let SessionState::AwaitingTypeCheck(pending, _) = mem::replace(&mut self.state, SessionState::Configured(None))
        else {
            unreachable!("checked above");
        };
        if let Some(exc) = failure {
            self.fail_pending_feed(pending, &exc)
        } else {
            self.resolve_type_check_files(pending, sink)
        }
    }

    /// Returns the exception and readies the session after a feed fails before execution.
    fn fail_pending_feed(&mut self, pending: Box<PendingFeed>, exc: &MontyException) -> pb::WorkerEvent {
        self.state = SessionState::Ready(pending.repl);
        self.discard_pending_snippet();
        error_event_from(exc)
    }

    /// Excludes a failed feed from later type checks.
    fn discard_pending_snippet(&mut self) {
        if let Some(state) = &mut self.type_check {
            state.pending_snippet = None;
            state.pending_imports.clear();
            state.pending_module_files.clear();
        }
    }

    /// Answers a suspended external function or OS call with the client's
    /// result, checking the `call_id` matches, then resumes execution.
    fn handle_resume_call(&mut self, resume: pb::ResumeCall, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        if matches!(self.state, SessionState::AwaitingTypeCheck(..)) {
            return self.handle_resume_type_check(resume, sink);
        }
        let expected_call_id = match &self.state {
            SessionState::Suspended(progress) => match progress.as_ref() {
                ReplProgress::FunctionCall(call) => Some(call.call_id),
                ReplProgress::OsCall(call) => Some(call.call_id),
                _ => None,
            },
            _ => None,
        };
        let Some(call_id) = expected_call_id else {
            return protocol_violation("ResumeCall without a suspended function/OS call");
        };
        if resume.call_id != call_id {
            return protocol_violation(&format!(
                "ResumeCall call_id {} does not match {call_id}",
                resume.call_id
            ));
        }
        let Some(wire_result) = resume.result else {
            return protocol_violation("ResumeCall has no result");
        };
        // NotHandled resolves against the suspended call itself — the worker
        // owns the no-handler semantics (`OsFunctionCall::on_no_handler`), so
        // the client never has to compute or echo the default exception.
        let result: ExtFunctionResult =
            if matches!(wire_result.kind, Some(pb::ext_function_result::Kind::NotHandled(_))) {
                let SessionState::Suspended(progress) = &self.state else {
                    unreachable!("checked above");
                };
                let ReplProgress::OsCall(call) = progress.as_ref() else {
                    return protocol_violation("NotHandled is only valid answering a suspended OS call");
                };
                call.function_call.no_handler_result()
            } else {
                match ext_result_from_proto(wire_result, resume.values) {
                    Ok(result) => result,
                    Err(err) => return protocol_violation(&format!("invalid result: {err}")),
                }
            };
        let SessionState::Suspended(progress) = mem::replace(&mut self.state, SessionState::Configured(None)) else {
            unreachable!("checked above");
        };
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let outcome = match *progress {
            ReplProgress::FunctionCall(call) => call.resume(result, PrintWriter::Callback(&mut print)),
            ReplProgress::OsCall(call) => {
                if let OsFunctionCall::Import(import) = &call.function_call
                    && let Some(state) = &mut self.type_check
                    && let Some(expected) = state
                        .pending_module_files
                        .get(&import.module)
                        .filter(|file| !file.is_stub())
                    && !matches!(result, ExtFunctionResult::Error(_) | ExtFunctionResult::NotFound(_))
                    && !matches!(&result, ExtFunctionResult::ModuleFile(file) if file == expected)
                {
                    state.cached_type_files.remove(&import.module);
                    let exc =
                        type_check_import_error(format!("module '{}' changed after type checking", import.module));
                    call.abort(exc, PrintWriter::Callback(&mut print))
                } else {
                    call.resume(result, PrintWriter::Callback(&mut print))
                }
            }
            _ => unreachable!("checked above"),
        };
        let event = self.drive(outcome, &mut print);
        print.drain();
        event
    }

    /// Answers a suspended name lookup with the value (or absence) the client
    /// resolved, then resumes execution.
    fn handle_resume_name_lookup(&mut self, resume: pb::ResumeNameLookup, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        let SessionState::Suspended(progress) = &self.state else {
            return protocol_violation("ResumeNameLookup without a suspended name lookup");
        };
        if !matches!(progress.as_ref(), ReplProgress::NameLookup(_)) {
            return protocol_violation("ResumeNameLookup without a suspended name lookup");
        }
        let result = match resume.try_into() {
            Ok(result) => result,
            Err(err) => return protocol_violation(&format!("invalid result: {err}")),
        };
        let SessionState::Suspended(progress) = mem::replace(&mut self.state, SessionState::Configured(None)) else {
            unreachable!("checked above");
        };
        let ReplProgress::NameLookup(lookup) = *progress else {
            unreachable!("checked above");
        };
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let outcome = lookup.resume(result, PrintWriter::Callback(&mut print));
        let event = self.drive(outcome, &mut print);
        print.drain();
        event
    }

    /// Raises the client's exception uncatchably at any pending suspension.
    /// The `Error` reply returns the session to `Ready`.
    fn handle_abort_feed(&mut self, abort: pb::AbortFeed, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        // Guard against a corrupt `Complete` state instead of crashing.
        let suspended = matches!(&self.state, SessionState::Suspended(progress)
            if !matches!(progress.as_ref(), ReplProgress::Complete { .. }));
        if !suspended && !matches!(self.state, SessionState::AwaitingTypeCheck(..)) {
            return protocol_violation("AbortFeed without a suspended feed");
        }
        let Some(exception) = abort.exception else {
            return protocol_violation("AbortFeed has no exception");
        };
        let exc = match MontyException::try_from(exception) {
            Ok(exc) => exc,
            Err(err) => return protocol_violation(&format!("invalid exception: {err}")),
        };
        let progress = match mem::replace(&mut self.state, SessionState::Configured(None)) {
            SessionState::Suspended(progress) => progress,
            SessionState::AwaitingTypeCheck(pending, _) => return self.fail_pending_feed(pending, &exc),
            _ => unreachable!("checked above"),
        };
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let outcome = match *progress {
            ReplProgress::FunctionCall(call) => call.abort(exc, PrintWriter::Callback(&mut print)),
            ReplProgress::OsCall(call) => call.abort(exc, PrintWriter::Callback(&mut print)),
            ReplProgress::NameLookup(lookup) => lookup.abort(exc, PrintWriter::Callback(&mut print)),
            ReplProgress::ResolveFutures(state) => state.abort(exc, PrintWriter::Callback(&mut print)),
            ReplProgress::Complete { .. } => unreachable!("checked above"),
        };
        let event = self.drive(outcome, &mut print);
        print.drain();
        event
    }

    /// Delivers settled futures to a `ResolveFutures` suspension, or one
    /// settled coroutine to the function call that allowed an eager reply.
    fn handle_resume_futures(&mut self, resume: pb::ResumeFutures, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        let results = match future_results_from_proto(resume.results, resume.values) {
            Ok(results) => results,
            Err(err) => return protocol_violation(&format!("invalid results: {err}")),
        };
        // Shaped against the borrowed state, so a rejected reply leaves the suspension intact.
        let SessionState::Suspended(progress) = &self.state else {
            return protocol_violation("ResumeFutures without suspended futures");
        };
        let reply = match progress.as_ref() {
            ReplProgress::FunctionCall(call) if call.allow_eager_await => match eager_result(results, call.call_id) {
                Ok(result) => FuturesReply::Eager(result),
                Err(message) => return protocol_violation(message),
            },
            ReplProgress::OsCall(call) if call.allow_eager_await => match eager_result(results, call.call_id) {
                Ok(result) => FuturesReply::Eager(result),
                Err(message) => return protocol_violation(message),
            },
            ReplProgress::ResolveFutures(_) => FuturesReply::Batch(results),
            _ => return protocol_violation("ResumeFutures without suspended futures"),
        };
        let SessionState::Suspended(progress) = mem::replace(&mut self.state, SessionState::Configured(None)) else {
            unreachable!("checked above");
        };
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let outcome = match (*progress, reply) {
            (ReplProgress::FunctionCall(call), FuturesReply::Eager(result)) => {
                call.resume_eager(result, PrintWriter::Callback(&mut print))
            }
            (ReplProgress::OsCall(call), FuturesReply::Eager(result)) => {
                call.resume_eager(result, PrintWriter::Callback(&mut print))
            }
            (ReplProgress::ResolveFutures(state), FuturesReply::Batch(results)) => {
                state.resume(results, PrintWriter::Callback(&mut print))
            }
            _ => unreachable!("reply shaped by the suspension above"),
        };
        let event = self.drive(outcome, &mut print);
        print.drain();
        event
    }

    /// Serializes the current session, and the metadata that lives outside it,
    /// into monty's dump format. The session stays live — dumping is read-only.
    fn handle_dump(&mut self) -> pb::WorkerEvent {
        // a never-fed session is materialized into an empty repl so it can be
        // dumped; a never-configured worker has nothing to dump
        if let Err(event) = self.ensure_repl() {
            return *event;
        }
        let session = match &self.state {
            SessionState::Ready(repl) => SessionRef::Idle(repl),
            SessionState::Suspended(progress) => SessionRef::Suspended(progress),
            // the feed is not yet part of the session, so the dump could not carry it
            SessionState::AwaitingTypeCheck(_, request) => {
                let message = match request {
                    TypeCheckRequest::Stubs(_) => "cannot dump while a feed awaits its module stubs",
                    TypeCheckRequest::File(_) => "cannot dump while a feed awaits a module source for type checking",
                };
                return error_event(ExcType::RuntimeError, message);
            }
            SessionState::Configured(_) => unreachable!("ensure_repl materialized the repl or errored"),
        };
        match dump(&self.script_name, self.type_check.as_ref(), &self.module_stubs, session) {
            Ok(state) => event(pb::worker_event::Kind::DumpResult(pb::DumpResult {
                state: state.into(),
            })),
            Err(err) => protocol_violation(&format!("dump failed: {err}")),
        }
    }

    /// Restores a dump produced by [`Self::handle_dump`] into this worker. A
    /// restored suspension re-emits its suspension event so the client learns
    /// the resume point.
    ///
    /// `Load` is valid only when no repl has been materialized yet — a freshly
    /// checked-out (`Configure`d, unfed) worker — so it initializes the session
    /// instead of feeding. Once a feed has run (or a prior `Load` restored a
    /// session), the repl exists and `Load` is rejected rather than silently
    /// discarding it.
    fn handle_load(&mut self, load: &pb::Load) -> pb::WorkerEvent {
        let (limits, clock) = match &self.state {
            SessionState::Configured(config) => {
                let configured = config.as_ref();
                let clock = configured.and_then(|config| config.execution_clock).unwrap_or_default();
                (
                    ResourceLimits::from(configured.and_then(|config| config.limits).unwrap_or_default()),
                    pb::ExecutionClock::try_from(clock).expect("validated clock").into(),
                )
            }
            _ => return protocol_violation("Load requires a session that has not started (a feed has already run)"),
        };
        let restored = match Dump::load(&load.state) {
            Ok(restored) => restored,
            Err(err) => return protocol_violation(&format!("failed to load session: {err}")),
        };
        let Dump {
            script_name,
            type_check,
            module_stubs,
            mut state,
        } = restored;
        let tracker = match &state {
            Session::Idle(repl) => Some(repl.tracker()),
            Session::Suspended(progress) => Some(progress.tracker()),
            Session::Running(_) => None,
        };
        if tracker.is_some_and(|tracker| tracker.execution_clock() != clock) {
            return protocol_violation("snapshot execution clock differs from Configure");
        }
        if self.legacy_binary_writes
            && let Session::Suspended(progress) = &state
            && let ReplProgress::OsCall(call) = progress.as_ref()
            && requires_positional_writes(&call.function_call)
        {
            return protocol_violation("snapshot requires positional filesystem writes");
        }
        // Retain snapshot clocks and stricter limits across both idle and suspended restores.
        // The checkout's `OsPolicy` replaces the dump's: the policy is the restoring host's
        // authority over the clock, zone, sleeps and entropy, not session state.
        match &mut state {
            Session::Idle(repl) => {
                repl.tracker_mut().tighten_limits(&limits);
                repl.set_os_policy(self.os_policy.clone());
                repl.set_legacy_binary_writes(self.legacy_binary_writes);
            }
            Session::Suspended(progress) => {
                progress.tracker_mut().tighten_limits(&limits);
                progress.set_os_policy(self.os_policy.clone());
                progress.set_legacy_binary_writes(self.legacy_binary_writes);
            }
            Session::Running(_) => {}
        }
        // In-process Rust producers can dump suspensions exceeding the wire size limit;
        // check transport compatibility even though snapshot integrity is the host's responsibility.
        let mut event = match state {
            Session::Idle(repl) => {
                self.state = SessionState::Ready(repl);
                ok_event()
            }
            // the protocol only ever serves repl sessions; a `MontyRun`
            // execution has no way to accept further feeds
            Session::Running(_) => protocol_violation("dump holds a one-shot run, not a repl session"),
            Session::Suspended(progress) => match *progress {
                // The public Rust dump API can serialize Complete, even though
                // this worker only dumps idle or suspended sessions.
                ReplProgress::Complete { repl, value } => {
                    self.state = SessionState::Ready(Box::new(repl));
                    complete_event(value)
                }
                mut progress => {
                    let mut event = suspension_event(&mut progress);
                    // size-checked with the stamps `handle` sends it with
                    stamp_budget(&mut event, progress.tracker());
                    if let Some(message) = oversize_suspension_error_message(&event) {
                        protocol_violation(&message)
                    } else {
                        self.state = SessionState::Suspended(Box::new(progress));
                        event
                    }
                }
            },
        };
        // adopt the restored metadata only once the payload actually loaded
        // (state is now Ready/Suspended) — a failed load leaves the worker in
        // its prior un-started state, re-loadable. Surface the adopted script
        // name so the client can report it without parsing the opaque dump.
        if matches!(self.state, SessionState::Ready(_) | SessionState::Suspended(_)) {
            self.script_name = script_name;
            // The dump's stubs, not this worker's `Configure`: the session was checked against them.
            self.module_stubs = module_stubs;
            self.type_check = type_check.map(|mut state| {
                // Before offers were recorded, only the modules with stubs were recoverable.
                state.offered_modules.extend(
                    self.module_stubs
                        .iter()
                        .filter_map(|stub| stub.module().split('.').next().map(str::to_owned)),
                );
                state
            });
            event.restored_script_name = Some(self.script_name.clone());
        }
        event
    }

    /// Runs until a turn-ending event. OS calls not answered by `OsPolicy`
    /// go to the client, including all filesystem I/O. Calls to async host
    /// functions stream through `print` and continue (see [`start_call`]).
    fn drive(
        &mut self,
        mut result: Result<ReplProgress, Box<ReplStartError>>,
        print: &mut ProtoPrint<'_>,
    ) -> pb::WorkerEvent {
        let result = loop {
            let starts = match &result {
                Ok(progress @ ReplProgress::FunctionCall(call)) => {
                    self.starts_without_waiting(call, progress.tracker())
                }
                _ => false,
            };
            if !starts {
                break result;
            }
            let Ok(ReplProgress::FunctionCall(call)) = result else {
                unreachable!("checked above")
            };
            self.calls_streamed += 1;
            result = start_call(call, print);
        };
        match result {
            Ok(ReplProgress::Complete { repl, value }) => {
                if let Some(state) = &mut self.type_check
                    && let Some(snippet) = state.pending_snippet.take()
                {
                    // The stubs' star import does not re-export imports. Keep them separately,
                    // deduplicated and ordered so the latest binding wins.
                    let imports = mem::take(&mut state.pending_imports);
                    let mut committed: Vec<&str> = state.committed_imports.lines().collect();
                    for import in imports.lines() {
                        committed.retain(|line| *line != import);
                        committed.push(import);
                    }
                    let mut joined = committed.join("\n");
                    if !joined.is_empty() {
                        joined.push('\n');
                    }
                    state.committed_imports = joined;
                    state.committed_stubs.push('\n');
                    state.committed_stubs.push_str(&snippet);
                    state.pending_module_files.clear();
                    state
                        .cached_type_files
                        .retain(|name, file| file.is_stub() || repl.cached_module_source(name).is_none());
                }
                self.state = SessionState::Ready(Box::new(repl));
                complete_event(value)
            }
            Ok(ReplProgress::OsCall(mut call)) => {
                let mut event = suspension_event_os_call(&mut call);
                let progress = ReplProgress::OsCall(call);
                // stamped before the size check, so the frame measured is
                // the frame `handle` sends
                stamp_budget(&mut event, progress.tracker());
                if let Some(message) = oversize_suspension_error_message(&event) {
                    self.abort_feed_with_runtime_error(progress.into_repl(), &message)
                } else {
                    self.state = SessionState::Suspended(Box::new(progress));
                    event
                }
            }
            Ok(ReplProgress::FunctionCall(mut call)) => {
                let mut event = suspension_event_function_call(&mut call);
                let progress = ReplProgress::FunctionCall(call);
                stamp_budget(&mut event, progress.tracker());
                if let Some(message) = oversize_suspension_error_message(&event) {
                    self.abort_feed_with_runtime_error(progress.into_repl(), &message)
                } else {
                    self.state = SessionState::Suspended(Box::new(progress));
                    event
                }
            }
            Ok(mut progress) => {
                let event = suspension_event(&mut progress);
                self.state = SessionState::Suspended(Box::new(progress));
                event
            }
            Err(err) => {
                // Python-level failure: the session always survives
                self.state = SessionState::Ready(Box::new(err.repl));
                self.discard_pending_snippet();
                error_event_from(&err.error)
            }
        }
    }

    /// Whether `call` streams as a started call: the client accepts them in
    /// this feed, the callee is an async host function value or a name the feed declared,
    /// the call is not awaited at once and the session has started fewer calls than `max_suspensions`.
    ///
    /// An immediate `await` with nothing else to run gains nothing from starting,
    /// so it suspends for the host to answer eagerly, costing one suspension, not two.
    ///
    /// Past the limit the call suspends instead, so the client's suspension
    /// budget aborts the feed: a loop of started calls never suspends otherwise.
    fn starts_without_waiting(&self, call: &monty::ReplFunctionCall, tracker: &ResourceTracker) -> bool {
        self.accepts_streamed_calls
            && self.feed_streams_async_calls
            && !call.allow_eager_await
            && self.calls_streamed < tracker.max_suspensions()
            && (call.is_async || (call.object_id.is_none() && self.feed_async_functions.contains(&call.function_name)))
    }

    /// Ends the current feed with a runtime error while keeping the REPL usable.
    fn abort_feed_with_runtime_error(&mut self, repl: MontyRepl, message: &str) -> pb::WorkerEvent {
        self.state = SessionState::Ready(Box::new(repl));
        self.discard_pending_snippet();
        error_event(ExcType::RuntimeError, message)
    }

    /// Checks against accumulated stubs and imports, returning an event on failure.
    fn type_check_feed(&mut self, code: &str) -> Option<pb::WorkerEvent> {
        let state = self.type_check.as_ref()?;
        let stubs =
            (!state.committed_stubs.is_empty()).then(|| SourceFile::new(&state.committed_stubs, "repl_type_stubs.pyi"));
        let context = TypeCheckContext {
            stubs: stubs.as_ref(),
            module_stubs: &self.module_stubs,
            prelude: &state.committed_imports,
        };
        let type_checker = self
            .type_checker
            .get_or_insert_with(|| self.warm_checker.take().unwrap_or_default());
        match type_checker.run_with_imports(
            &SourceFile::new(code, &self.script_name),
            &context,
            &state.pending_module_files,
            state.config,
        ) {
            Ok(None) => None,
            Ok(Some(diagnostics)) => Some(event(pb::worker_event::Kind::TypingError(pb::TypingError {
                diagnostics: diagnostics.to_string(),
            }))),
            Err(err) => Some(protocol_violation(&format!("type checker failed: {err}"))),
        }
    }

    /// Drops all session state, returning to the unconfigured state ready for
    /// the next `Configure` (or `Load`).
    fn reset(&mut self) {
        self.state = SessionState::Configured(None);
        // Invalidating source files leaves Salsa caches and interned data allocated.
        self.type_checker = None;
        // A warm checker the session took was just dropped with it; release its cost
        // before the host re-arms, so the baseline returns to the floor, not floor plus residue.
        if self.warm_checker.is_none() {
            release_from_baseline(mem::take(&mut self.warm_checker_cost));
        }
        self.type_check = None;
        self.script_name = String::new();
        self.print_flush_interval = DEFAULT_PRINT_FLUSH_INTERVAL;
        self.os_policy = OsPolicy::default();
        self.module_stubs = Vec::new();
        self.accepts_streamed_calls = false;
        self.feed_streams_async_calls = false;
        self.feed_async_functions.clear();
        self.calls_streamed = 0;
    }
}

/// Retains stubs and sources that may not be loaded by runtime imports.
fn retain_type_files(state: &mut TypeCheckState) -> Result<(), MontyException> {
    let pending = &state.pending_module_files;
    if pending.is_empty() {
        return Ok(());
    }
    let (count, bytes) = state
        .cached_type_files
        .iter()
        .filter(|(name, _)| !pending.contains_key(*name))
        .chain(pending)
        .fold((0, 0_usize), |(count, bytes), (_, file)| {
            (count + 1, bytes.saturating_add(file.source.len()))
        });
    if count > MAX_IMPORT_MODULES || bytes > MAX_IMPORT_SOURCE_BYTES {
        return Err(type_check_import_error(
            "mounted type file cache exceeds 128 files or 16 MiB of source",
        ));
    }
    state.cached_type_files.extend(pending.clone());
    Ok(())
}

/// Guards imported source before either the discovery visitor or ty parses it.
fn add_type_check_file(imports: &mut ImportFiles, module: String, file: ModuleFile) -> Result<(), MontyException> {
    type_check_nesting_exception(&file.source, &file.path, SOURCE_SCAN_THRESHOLD)?;
    imports.add(module, file).map_err(type_check_import_error)
}

/// Reports a file discovery or source consistency error before running the module.
fn type_check_import_error(message: impl Into<String>) -> MontyException {
    MontyException::new(ExcType::RuntimeError, Some(message.into()))
}

/// Wraps an event kind into a `WorkerEvent` with zeroed timing fields;
/// [`Worker::handle`] (and [`Worker::fatal_event`]) stamps the timing fields onto
/// every turn-ending event just before it is sent.
fn event(kind: pb::worker_event::Kind) -> pb::WorkerEvent {
    pb::WorkerEvent {
        kind: Some(kind),
        ..Default::default()
    }
}

/// Whether re-emitting a suspended call requires a positional-write-capable host.
fn requires_positional_writes(call: &OsFunctionCall) -> bool {
    match call {
        OsFunctionCall::WriteBytesAt(_) => true,
        OsFunctionCall::Open(args) => args.mode.is_binary() && args.mode.readable() && args.mode.writable(),
        OsFunctionCall::CreateExclusive(args) => args.mode.is_binary() && args.mode.readable() && args.mode.writable(),
        _ => false,
    }
}

/// Builds the turn-ending event for a recoverable protocol violation (wrong
/// state, bad call id, invalid payload). The worker's state is unchanged.
///
/// Public so a host transport can answer a frame that decoded but is not a
/// valid request (e.g. a malformed client message) without reaching into the
/// event-kind types.
#[must_use]
pub fn protocol_violation(message: &str) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::Error(pb::Error {
        exception: Some(pb::RaisedException {
            exc_type: ExcType::RuntimeError.to_string(),
            message: Some(format!("protocol violation: {message}")),
            traceback: BudgetVec::new(),
            data: None,
        }),
    }))
}

/// Builds the turn-ending refusal of a `Configure` whose settings are invalid:
/// no session exists, and any `first` request does not run.
fn session_refused(message: &str) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::SessionRefused(pb::SessionRefused {
        message: message.to_owned(),
    }))
}

/// Builds an *unstamped* `FatalError` event.
///
/// Public for hosts that cannot stamp timing because no [`Worker`] is in scope —
/// notably a panic hook firing on a thread that no longer owns the worker. When
/// a worker is available, prefer [`Worker::fatal_event`], which stamps timing.
#[must_use]
pub fn fatal_error_event(message: &str) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::FatalError(pb::FatalError {
        message: message.to_owned(),
    }))
}

fn ok_event() -> pb::WorkerEvent {
    event(pb::worker_event::Kind::Ok(pb::Ok {}))
}

/// Builds a turn-ending `Error` event from an exception type and message.
fn error_event(exc_type: ExcType, message: &str) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::Error(pb::Error {
        exception: Some(pb::RaisedException {
            exc_type: exc_type.to_string(),
            message: Some(message.to_owned()),
            traceback: BudgetVec::new(),
            data: None,
        }),
    }))
}

/// Preserves the exception's traceback in the error event.
fn error_event_from(exc: &MontyException) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::Error(pb::Error {
        exception: Some(exc.into()),
    }))
}

/// One `statement` line per [`IMPORT_PRELUDE_MODULES`] entry not in `skip`: the session's prelude
/// with `lazy import`, or the checker's view of it with `import`.
fn import_prelude_source(statement: &str, skip: &BTreeSet<String>) -> String {
    let mut source = String::new();
    for module in IMPORT_PRELUDE_MODULES.iter().filter(|module| !skip.contains(**module)) {
        source.push_str(statement);
        source.push(' ');
        source.push_str(module);
        source.push('\n');
    }
    source
}

/// Stamps `tracker`'s timing and client-enforced limits onto an event. Called
/// again by [`Worker::handle`] just before sending, so a suspension announcement
/// is size-checked with the stamps it will carry.
fn stamp_budget(event: &mut pb::WorkerEvent, tracker: &ResourceTracker) {
    event.total_execution_micros = u64::try_from(tracker.elapsed().as_micros()).unwrap_or(u64::MAX);
    event.feed_execution_micros = u64::try_from(tracker.feed_elapsed().as_micros()).unwrap_or(u64::MAX);
    event.max_feed_duration_micros = micros_field(tracker.max_feed_duration());
    event.max_turn_duration_micros = micros_field(tracker.max_turn_duration());
    event.max_total_sleep_micros = micros_field(tracker.max_total_sleep());
    event.max_suspensions = Some(tracker.max_suspensions() as u64);
}

/// Describes a suspension announcement that would exceed the wire frame limit.
///
/// The worker turns this into a host-visible error before entering the
/// suspension, because the client cannot resume a call it never received.
/// The event must already carry its session stamps (see [`stamp_budget`]).
fn oversize_suspension_error_message(event: &pb::WorkerEvent) -> Option<String> {
    exceeds_max_frame_len(event)
        .map(|len| format!("argument frame of {len} bytes exceeds the maximum of {MAX_FRAME_LEN} bytes"))
}

/// Builds the suspension event for a `FunctionCall`, **moving** the
/// arguments into it.
///
/// The suspension keeps its args — a `Dump` of the suspended state (and its
/// replay on `Load`) needs them — so they come back via
/// [`Worker::reclaim_suspension_payload`] once the event has been sent. They are
/// lent rather than copied because they are the largest thing a suspension
/// carries and are already live twice over here (the interpreter's own values,
/// plus this converted copy): a third copy for the announcement, on top of the
/// encode buffer, is what used to push a large host-call argument past the
/// session's memory limit.
fn suspension_event_function_call(call: &mut monty::ReplFunctionCall) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::FunctionCall(WireFunctionCall::new(
        call.function_name.clone(),
        mem::take(&mut call.args),
        call.call_id,
        call.object_id,
        call.allow_eager_await,
        call.position.clone(),
    )))
}

/// Streams a call to an async host function as `StreamedCalls` and resumes it
/// with a pending future, without waiting for the client.
///
/// A call that cannot be sent (its frame is oversize, or the sink failed)
/// raises `RuntimeError` at the call site instead: the client never saw it,
/// so no future could ever settle.
fn start_call(
    mut call: monty::ReplFunctionCall,
    print: &mut ProtoPrint<'_>,
) -> Result<ReplProgress, Box<ReplStartError>> {
    let wire = WireFunctionCall::new(
        call.function_name.clone(),
        mem::take(&mut call.args),
        call.call_id,
        call.object_id,
        false,
        call.position.clone(),
    );
    let event = event(pb::worker_event::Kind::StreamedCalls(pb::StreamedCalls {
        calls: vec![wire].into(),
    }));
    let sent = match oversize_suspension_error_message(&event) {
        Some(message) => Err(MontyException::new(ExcType::RuntimeError, Some(message))),
        None => print.send_event(&event),
    };
    match sent {
        // the sandbox never suspended, so the same turn's execution clock keeps running
        Ok(()) => call.resume_pending_in_turn(PrintWriter::Callback(print)),
        Err(exc) => call.resume_in_turn(ExtFunctionResult::Error(exc), PrintWriter::Callback(print)),
    }
}

/// Builds the suspension event for an `OsCall`, **moving** the call payload
/// into it — see
/// [`suspension_event_function_call`] for why, and
/// [`Worker::reclaim_suspension_payload`] for how it comes back. `GetEnviron` is
/// the placeholder left behind: a unit variant, so the swap allocates nothing.
fn suspension_event_os_call(call: &mut monty::ReplOsCall) -> pb::WorkerEvent {
    let function_call = mem::replace(&mut call.function_call, OsFunctionCall::GetEnviron);
    event(pb::worker_event::Kind::OsCall(os_call_to_proto(
        call.call_id,
        function_call,
        call.allow_eager_await,
        &call.position,
    )))
}

fn complete_event(value: MontyObject) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::Complete(value.into()))
}

/// Builds the suspension event for a non-`Complete` progress state. Used on
/// `Load` to re-announce a restored suspension; fresh suspensions go through
/// `drive`, which adds the oversize check before delegating to the same
/// per-variant builders.
fn suspension_event(progress: &mut ReplProgress) -> pb::WorkerEvent {
    match progress {
        ReplProgress::FunctionCall(call) => suspension_event_function_call(call),
        ReplProgress::OsCall(call) => suspension_event_os_call(call),
        ReplProgress::NameLookup(lookup) => event(pb::worker_event::Kind::NameLookup(pb::NameLookup {
            name: lookup.name.clone(),
            object_id: lookup.object_id().as_ref().map(uuid_to_pb),
            position: Some((&lookup.position).into()),
        })),
        ReplProgress::ResolveFutures(state) => event(pb::worker_event::Kind::ResolveFutures(pb::ResolveFutures {
            pending_call_ids: state.pending_call_ids().to_vec().into(),
            position: Some(state.position().into()),
        })),
        ReplProgress::Complete { .. } => unreachable!("Complete is handled before suspension_event"),
    }
}

/// A validated `ResumeFutures` body, shaped for the suspension it answers.
enum FuturesReply {
    /// One settled coroutine for a call with `allow_eager_await`.
    Eager(Result<MontyObject, MontyException>),
    /// Results for a `ResolveFutures` suspension.
    Batch(Vec<(u32, ExtFunctionResult)>),
}

/// Checks an eager reply is exactly one settled result for `call_id`; the
/// error is the protocol-violation message.
fn eager_result(
    results: Vec<(u32, ExtFunctionResult)>,
    call_id: u32,
) -> Result<Result<MontyObject, MontyException>, &'static str> {
    match <[_; 1]>::try_from(results) {
        Ok([(id, ExtFunctionResult::Return(value))]) if id == call_id => Ok(Ok(value)),
        Ok([(id, ExtFunctionResult::Error(exc))]) if id == call_id => Ok(Err(exc)),
        Ok([(id, _)]) if id == call_id => Err("eager coroutine must resolve to a value or exception"),
        _ => Err("eager ResumeFutures must contain exactly the suspended call id"),
    }
}

/// Streams sandbox `print()` output as `Print` events through an
/// [`EventSink`], along with the other mid-turn events (`StreamedCalls`),
/// which flush the buffer first so output and calls keep their order.
///
/// Debounced: a frame is written once the buffer reaches
/// [`Self::FLUSH_BYTES`] or its oldest byte has waited out `interval`, so the
/// number of events a turn produces follows elapsed time and output volume
/// rather than how many times the program called `print()` — which is what
/// makes a loop of tiny prints cost the client (and its telemetry) roughly
/// what one large print costs. [`Self::drain`] empties the buffer before every
/// turn-ending event, so ordering against suspensions stays exact.
///
/// Output on both streams shares the buffer, held as one segment per run, so
/// alternating between them batches like any other output and still reaches
/// the client in the order the sandbox produced it.
///
/// A zero `interval` disables the timer and restores line buffering, one event
/// per completed line.
struct ProtoPrint<'a> {
    /// Buffered output, one segment per run on a single stream.
    segments: Vec<pb::PrintSegment>,
    /// Text bytes held across `segments`, so the size check stays O(1).
    buffered_bytes: usize,
    sink: &'a mut dyn EventSink,
    /// How long the oldest buffered byte may wait; zero means line buffering.
    interval: Duration,
    /// When the buffer stopped being empty; `None` while it is empty.
    buffered_since: Option<Instant>,
}

impl<'a> ProtoPrint<'a> {
    /// Flush threshold for output that never reaches the interval.
    const FLUSH_BYTES: usize = 8 * 1024;

    fn new(sink: &'a mut dyn EventSink, interval: Duration) -> Self {
        Self {
            segments: Vec::new(),
            buffered_bytes: 0,
            sink,
            interval,
            buffered_since: None,
        }
    }

    /// Writes everything buffered (if anything) as one `Print` event.
    fn flush(&mut self) -> Result<(), MontyException> {
        if self.segments.is_empty() {
            return Ok(());
        }
        self.buffered_since = None;
        self.buffered_bytes = 0;
        let segments = mem::take(&mut self.segments);
        self.send(segments)
    }

    /// Emits one `Print` event per completed line, leaving any trailing
    /// partial line buffered. With the timer off the contract is one event per
    /// completed line, so a single write carrying embedded newlines has to be
    /// split rather than shipped whole; a line spanning a stream switch keeps
    /// its runs together in one event.
    fn flush_lines(&mut self) -> Result<(), MontyException> {
        while let Some((index, end)) = self.first_line_end() {
            let mut line: Vec<pb::PrintSegment> = self.segments.drain(..index).collect();
            let rest = self.segments[0].text.split_off(end);
            line.push(pb::PrintSegment {
                stream: self.segments[0].stream,
                text: mem::replace(&mut self.segments[0].text, rest),
            });
            if self.segments[0].text.is_empty() {
                self.segments.remove(0);
            }
            self.buffered_bytes -= line.iter().map(|segment| segment.text.len()).sum::<usize>();
            self.send(line)?;
        }
        if self.segments.is_empty() {
            self.buffered_since = None;
        }
        Ok(())
    }

    /// Where the first buffered line ends: the segment holding the `\n`, and
    /// the offset just past it. `None` while no line is complete.
    fn first_line_end(&self) -> Option<(usize, usize)> {
        self.segments
            .iter()
            .enumerate()
            .find_map(|(index, segment)| segment.text.find('\n').map(|at| (index, at + 1)))
    }

    /// Sends a mid-turn event after any buffered output, so output and the
    /// event keep the order the sandbox produced them in.
    fn send_event(&mut self, event: &pb::WorkerEvent) -> Result<(), MontyException> {
        self.flush()?;
        self.sink.send(event).map_err(|err| {
            MontyException::new(
                ExcType::RuntimeError,
                Some(format!("failed to send call to host: {err}")),
            )
        })
    }

    /// Sends `segments` as one `Print` event.
    fn send(&mut self, segments: Vec<pb::PrintSegment>) -> Result<(), MontyException> {
        let event = event(pb::worker_event::Kind::Print(pb::Print {
            segments: segments.into(),
        }));
        self.sink.send(&event).map_err(|err| {
            MontyException::new(
                ExcType::RuntimeError,
                Some(format!("failed to stream print output: {err}")),
            )
        })
    }

    /// Flushes whatever the buffer has earned: complete lines when the timer
    /// is off, then a frame if it has filled or its oldest byte has waited out
    /// `interval`.
    fn maybe_flush(&mut self) -> Result<(), MontyException> {
        // Lines leave first so the size threshold below cannot merge a
        // multi-line write back into one frame.
        if self.interval.is_zero() {
            self.flush_lines()?;
        }
        if self.buffered_bytes >= Self::FLUSH_BYTES || (!self.interval.is_zero() && self.interval_elapsed()) {
            self.flush()
        } else {
            Ok(())
        }
    }

    /// Whether buffered output has waited out `interval`. False when the
    /// buffer is empty, so an idle writer never reads the clock twice.
    fn interval_elapsed(&self) -> bool {
        self.buffered_since
            .is_some_and(|since| since.elapsed() >= self.interval)
    }

    /// Starts the interval clock when the buffer leaves the empty state.
    fn mark_buffered(&mut self) {
        if self.buffered_since.is_none() {
            self.buffered_since = Some(Instant::now());
        }
    }

    /// Flushes whatever is buffered; called before every turn-ending event.
    /// Errors are ignored — if the sink is broken the turn-ending write fails
    /// anyway.
    fn drain(&mut self) {
        let _ = self.flush();
    }

    /// Buffers `text`, extending the trailing segment while it is on the same
    /// stream and starting a new one when the stream changes.
    fn append(&mut self, stream: PrintStream, text: &str) {
        self.mark_buffered();
        self.buffered_bytes += text.len();
        let stream = wire_stream(stream);
        match self.segments.last_mut() {
            Some(segment) if segment.stream == stream => segment.text.push_str(text),
            _ => self.segments.push(pb::PrintSegment {
                stream,
                text: text.to_owned(),
            }),
        }
    }

    fn write(&mut self, stream: PrintStream, output: &str) -> Result<(), MontyException> {
        // Append in pieces no larger than the flush threshold so a single huge
        // write cannot inflate the buffer (and the untracked copy it holds)
        // past `FLUSH_BYTES`: each filled chunk is flushed before the next is
        // appended.
        let mut rest = output;
        while !rest.is_empty() {
            let take = floor_char_boundary(rest, Self::FLUSH_BYTES - self.buffered_bytes);
            if take == 0 {
                // not even one char fits in the remaining room; flush to free
                // the whole threshold (far larger than any single char)
                self.flush()?;
                continue;
            }
            self.append(stream, &rest[..take]);
            rest = &rest[take..];
            self.maybe_flush()?;
        }
        Ok(())
    }

    fn push(&mut self, stream: PrintStream, end: char) -> Result<(), MontyException> {
        self.append(stream, end.encode_utf8(&mut [0; 4]));
        self.maybe_flush()
    }
}

/// Maps the interpreter's stream tag onto its wire enum value.
fn wire_stream(stream: PrintStream) -> i32 {
    match stream {
        PrintStream::Stdout => i32::from(pb::PrintStream::Stdout),
        PrintStream::Stderr => i32::from(pb::PrintStream::Stderr),
    }
}

impl PrintWriterCallback for ProtoPrint<'_> {
    fn stdout_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.write(PrintStream::Stdout, &output)
    }

    fn stdout_push(&mut self, end: char) -> Result<(), MontyException> {
        self.push(PrintStream::Stdout, end)
    }

    fn stderr_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.write(PrintStream::Stderr, &output)
    }

    fn stderr_push(&mut self, end: char) -> Result<(), MontyException> {
        self.push(PrintStream::Stderr, end)
    }

    /// Releases output the program stopped writing to: without this a script
    /// that prints and then computes in silence would hold that line until its
    /// next print or the end of the turn. A zero `interval` has no timer to
    /// expire, so line buffering is left to decide flushes on its own.
    fn poll_flush(&mut self) -> Result<(), MontyException> {
        if !self.interval.is_zero() && self.interval_elapsed() {
            self.flush()
        } else {
            Ok(())
        }
    }
}

/// Largest index `<= max` (capped at `s.len()`) that is a char boundary of
/// `s`, so `s[..idx]` is always valid UTF-8. A stable stand-in for the
/// unstable `str::floor_char_boundary`.
fn floor_char_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        s.len()
    } else {
        let mut idx = max;
        // index 0 is always a boundary, so this terminates
        while !s.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }
}
