//! The transport-agnostic Monty protocol worker state machine.
//!
//! [`Worker`] is the REPL session worker that both `monty subprocess` (native,
//! over stdio pipes) and the browser wasm worker (over `postMessage`) drive. It
//! consumes [`pb::ClientRequest`]s and emits [`pb::WorkerEvent`]s through an
//! [`EventSink`], so the same turn logic serves any byte channel — the only
//! difference between transports is the sink and how requests are read.
//!
//! The worker owns the protocol; an [`Engine`] owns the language. Python's
//! engine is [`PythonEngine`], behind the `worker-python` feature.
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

mod engine;
mod print;
#[cfg(feature = "worker-python")]
mod python;
pub mod stdio;

use std::{collections::HashSet, mem, time::Duration};

pub use engine::{
    Engine, Failed, FeedInput, FeedStep, Loaded, LoadedSession, Outcome, PendingStep, SessionRef, SessionSettings,
    Step, Suspension,
};
use monty_types::{
    ExcType, ExecutionClock, ExtFunctionResult, MontyException, MontyObject, OsFunctionCall, OsPolicy, PrintWriter,
    ResourceLimits, ResourceTracker,
};
use print::ProtoPrint;
#[cfg(feature = "worker-python")]
pub use python::{PythonEngine, PythonPending, PythonRestored};

use super::{
    BudgetVec, DEFAULT_PRINT_FLUSH_INTERVAL, FrameError, FrameReader, MAX_FRAME_LEN, ProtoConvertError,
    WireFunctionCall, check_protocol_version, exceeds_max_frame_len, ext_result_from_proto, future_results_from_proto,
    named_values_from_proto, os_call_from_proto, os_call_to_proto, pb, write_frame,
};
use crate::{convert::limits::micros_field, wire::uuid_to_pb};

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
pub fn dispatch_frame<E: Engine>(worker: &mut Worker<E>, request_frame: &[u8]) -> (Vec<u8>, HandleOutcome) {
    let mut sink = VecEventSink::new();
    let outcome = dispatch_into(worker, request_frame, &mut sink);
    (sink.take(), outcome)
}

/// Decodes and handles one request frame, sending all resulting frames to
/// `sink`. Factored out of [`dispatch_frame`] so the framing/recovery decisions
/// stay separate from buffer ownership.
fn dispatch_into<E: Engine>(worker: &mut Worker<E>, request_frame: &[u8], sink: &mut VecEventSink) -> HandleOutcome {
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
enum SessionState<E: Engine> {
    /// No repl materialized yet. `Some` once `Configure` has stored the config
    /// (the repl is built lazily on the first `Feed` / `Dump`); `None` on a
    /// freshly spawned or just-`Reset` worker, before `Configure`. `Load` is
    /// valid only from here — it cannot clobber a started session.
    Configured(Option<Box<pb::Configure>>),
    /// Session ready for the next `Feed`.
    Ready(E::Repl),
    /// Mid-feed, waiting for a resume request. Never a completed feed: completion ends the turn immediately.
    Suspended(E::Progress),
    /// A feed waiting on a host answer before it runs.
    Parked(Box<E::Pending>),
}

/// All state of one protocol worker: the current REPL session, the per-session
/// protocol settings, and the [`Engine`] that runs the language.
///
/// The worker performs no filesystem I/O: mounts are host configuration the
/// client handles entirely by servicing filesystem `OsCall` events itself, so
/// no mount state (or host path) ever reaches the worker.
///
/// Drive it by reading framed [`pb::ClientRequest`]s from the host transport
/// and passing each to [`Self::handle`] along with an [`EventSink`]; the worker
/// streams `Print` and `StreamedCalls` events and one turn-ending event per request.
pub struct Worker<E: Engine> {
    engine: E,
    state: SessionState<E>,
    /// Script name of the current session (used for error and type-check diagnostics).
    script_name: String,
    /// How long [`ProtoPrint`] may hold buffered output, from the session's
    /// `Configure`. `Duration::ZERO` means line buffering (see the field's
    /// documentation in the schema).
    print_flush_interval: Duration,
    /// The session's `OsPolicy` from `Configure`, applied when creating the REPL or restoring one by `Load`.
    os_policy: OsPolicy,
    /// Set for clients below [`POSITIONAL_WRITES_PROTOCOL_VERSION`], which cannot handle positional binary writes.
    legacy_binary_writes: bool,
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

impl<E: Engine> Default for Worker<E> {
    fn default() -> Self {
        Self::with_engine(E::default())
    }
}

impl<E: Engine> Worker<E> {
    /// A worker driving `engine`.
    #[must_use]
    pub fn with_engine(engine: E) -> Self {
        Self {
            engine,
            state: SessionState::Configured(None),
            script_name: String::new(),
            print_flush_interval: DEFAULT_PRINT_FLUSH_INTERVAL,
            os_policy: OsPolicy::default(),
            legacy_binary_writes: false,
            accepts_streamed_calls: false,
            feed_streams_async_calls: false,
            feed_async_functions: HashSet::new(),
            calls_streamed: 0,
        }
    }

    /// Runs the engine's between-session work when no session is running.
    ///
    /// Call it at startup and after sending each turn-ending event, so the work falls between sessions;
    /// a request arriving mid-build waits for it.
    ///
    /// `Err` is a build bug rather than a runtime condition; callers should report it and carry on.
    pub fn warm_up(&mut self) -> Result<(), String> {
        if matches!(self.state, SessionState::Configured(None)) {
            self.engine.warm_up()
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
    /// announces, undoing the loan taken by [`suspension_event`]. A no-op for
    /// every other event.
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
        match (E::suspension(progress), &mut event.kind) {
            (Suspension::FunctionCall { args, .. }, Some(pb::worker_event::Kind::FunctionCall(announced))) => {
                *args = mem::take(announced).into_call_args()?;
            }
            (Suspension::OsCall { call, .. }, Some(pb::worker_event::Kind::OsCall(announced)))
                if announced.call.is_some() =>
            {
                *call = os_call_from_proto(mem::take(announced))?.1;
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
            SessionState::Ready(repl) => self.tracker_budget(E::repl_tracker(repl)),
            SessionState::Suspended(progress) => self.tracker_budget(E::progress_tracker(progress)),
            SessionState::Parked(pending) => self.tracker_budget(E::pending_tracker(pending)),
        }
    }

    /// The materialized session's tracker; `None` before the repl exists.
    fn tracker(&self) -> Option<&ResourceTracker> {
        match &self.state {
            SessionState::Ready(repl) => Some(E::repl_tracker(repl)),
            SessionState::Suspended(progress) => Some(E::progress_tracker(progress)),
            SessionState::Parked(pending) => Some(E::pending_tracker(pending)),
            SessionState::Configured(_) => None,
        }
    }

    /// The budget of a materialized session, whose limits live in its tracker.
    fn tracker_budget(&self, tracker: &ResourceTracker) -> SessionBudget {
        SessionBudget {
            max_memory: tracker.max_memory(),
            type_check: self.engine.type_checks(),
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
                SessionState::Suspended(_) | SessionState::Parked(_)
            ));
        }
        // no repl materialized yet → no tracker to report
        if let Some(tracker) = self.tracker() {
            stamp_budget(event, tracker);
        }
    }

    /// Stores the session config; the repl is built lazily by [`Self::ensure_repl`]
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
            if let Err(message) = self.engine.configure(&configure) {
                return session_refused(&message);
            }
            let clock = configure.execution_clock.unwrap_or(pb::ExecutionClock::Wall as i32);
            self.legacy_binary_writes = configure.protocol_version < POSITIONAL_WRITES_PROTOCOL_VERSION;
            self.state = SessionState::Configured(Some(Box::new(configure)));
            let mut event = ok_event();
            event.execution_clock = Some(clock);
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
            pb::configure::First::Feed(feed) => self.handle_repl_feed(feed, sink),
            pb::configure::First::Load(load) => self.handle_load(&load),
        };
        event.execution_clock = configured.execution_clock;
        event
    }

    /// The protocol settings a stored `Configure` describes.
    fn settings(&self, config: &pb::Configure) -> SessionSettings {
        SessionSettings {
            script_name: config.script_name.clone(),
            limits: config.limits.unwrap_or_default().into(),
            execution_clock: pb::ExecutionClock::try_from(config.execution_clock.unwrap_or_default())
                .expect("validated clock")
                .into(),
            os_policy: self.os_policy.clone(),
            legacy_binary_writes: self.legacy_binary_writes,
        }
    }

    /// Materializes the repl from the stored config the first time the session
    /// runs (feed/dump). A no-op once the repl exists; errors only if the
    /// worker was never configured (which the pool's `Configure`-first checkout
    /// prevents in normal operation).
    fn ensure_repl(&mut self) -> Result<(), Box<pb::WorkerEvent>> {
        let config = match &mut self.state {
            SessionState::Configured(config) => config.take(),
            // already materialized (or mid-feed) — nothing to do here
            SessionState::Ready(_) | SessionState::Suspended(_) | SessionState::Parked(_) => return Ok(()),
        };
        let Some(config) = config else {
            return Err(Box::new(protocol_violation("session has not been configured")));
        };
        let settings = self.settings(&config);
        let repl = match self.engine.create_repl(&config, &settings) {
            Ok(repl) => repl,
            // the configuration is dropped, so the host can configure a workable session
            Err(exc) => return Err(Box::new(error_event_from(&exc))),
        };
        self.script_name = settings.script_name;
        self.state = SessionState::Ready(repl);
        Ok(())
    }

    /// Hands a snippet to the engine, which may run it, park it on a host ask, or reject it.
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
        let SessionState::Ready(repl) = mem::replace(&mut self.state, SessionState::Configured(None)) else {
            unreachable!("checked Ready above");
        };
        self.feed_streams_async_calls = feed.stream_async_calls;
        self.feed_async_functions = feed.async_functions.into_inner().into_iter().collect();
        let input = FeedInput {
            code: feed.code,
            inputs,
            cwd: feed.cwd,
            skip_type_check: feed.skip_type_check,
            resolve_type_check_imports: feed.resolve_type_check_imports,
        };
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let step = self
            .engine
            .feed(repl, input, &self.script_name, PrintWriter::Callback(&mut print));
        let event = self.feed_step(step, &mut print);
        print.drain();
        event
    }

    /// Stores the session a feed step leaves and returns its turn-ending event.
    fn feed_step(&mut self, step: FeedStep<E>, print: &mut ProtoPrint<'_>) -> pb::WorkerEvent {
        match step {
            FeedStep::Ran(step) => self.drive(step, print),
            FeedStep::Parked(pending, event) => {
                self.state = SessionState::Parked(pending);
                event
            }
            FeedStep::Rejected(repl, event) => {
                self.state = SessionState::Ready(repl);
                event
            }
        }
    }

    /// Answers a suspended external function or OS call with the client's
    /// result, checking the `call_id` matches, then resumes execution.
    fn handle_resume_call(&mut self, resume: pb::ResumeCall, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        if matches!(self.state, SessionState::Parked(_)) {
            return self.handle_resume_pending(resume, sink);
        }
        let SessionState::Suspended(progress) = &mut self.state else {
            return protocol_violation("ResumeCall without a suspended function/OS call");
        };
        let (Suspension::FunctionCall { call_id, .. } | Suspension::OsCall { call_id, .. }) = E::suspension(progress)
        else {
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
                let Suspension::OsCall { call, .. } = E::suspension(progress) else {
                    return protocol_violation("NotHandled is only valid answering a suspended OS call");
                };
                call.no_handler_result()
            } else {
                match ext_result_from_proto(wire_result, resume.values) {
                    Ok(result) => result,
                    Err(err) => return protocol_violation(&format!("invalid result: {err}")),
                }
            };
        let progress = self.take_suspended();
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let outcome = self
            .engine
            .resume_call(progress, result, PrintWriter::Callback(&mut print));
        let event = self.drive(outcome, &mut print);
        print.drain();
        event
    }

    /// Answers a parked feed's host ask. A malformed answer leaves it parked.
    fn handle_resume_pending(&mut self, resume: pb::ResumeCall, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        let SessionState::Parked(pending) = mem::replace(&mut self.state, SessionState::Configured(None)) else {
            unreachable!("checked by the caller");
        };
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let step = self
            .engine
            .resume_pending(pending, resume, &self.script_name, PrintWriter::Callback(&mut print));
        let event = match step {
            PendingStep::Fed(step) => self.feed_step(step, &mut print),
            PendingStep::Invalid(pending, event) => {
                self.state = SessionState::Parked(pending);
                event
            }
        };
        print.drain();
        event
    }

    /// Answers a suspended name lookup with the value (or absence) the client
    /// resolved, then resumes execution.
    fn handle_resume_name_lookup(&mut self, resume: pb::ResumeNameLookup, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        let SessionState::Suspended(progress) = &mut self.state else {
            return protocol_violation("ResumeNameLookup without a suspended name lookup");
        };
        if !matches!(E::suspension(progress), Suspension::NameLookup { .. }) {
            return protocol_violation("ResumeNameLookup without a suspended name lookup");
        }
        let result = match resume.try_into() {
            Ok(result) => result,
            Err(err) => return protocol_violation(&format!("invalid result: {err}")),
        };
        let progress = self.take_suspended();
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let outcome = self
            .engine
            .resume_name_lookup(progress, result, PrintWriter::Callback(&mut print));
        let event = self.drive(outcome, &mut print);
        print.drain();
        event
    }

    /// Raises the client's exception uncatchably at any pending suspension.
    /// The `Error` reply returns the session to `Ready`.
    fn handle_abort_feed(&mut self, abort: pb::AbortFeed, sink: &mut dyn EventSink) -> pb::WorkerEvent {
        if !matches!(self.state, SessionState::Suspended(_) | SessionState::Parked(_)) {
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
            SessionState::Parked(pending) => {
                let (repl, event) = self.engine.abort_pending(pending, &exc);
                self.state = SessionState::Ready(repl);
                return event;
            }
            _ => unreachable!("checked above"),
        };
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let outcome = self.engine.abort(progress, exc, PrintWriter::Callback(&mut print));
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
        let SessionState::Suspended(progress) = &mut self.state else {
            return protocol_violation("ResumeFutures without suspended futures");
        };
        let reply = match E::suspension(progress) {
            Suspension::FunctionCall {
                allow_eager_await: true,
                call_id,
                ..
            }
            | Suspension::OsCall {
                allow_eager_await: true,
                call_id,
                ..
            } => match eager_result(results, call_id) {
                Ok(result) => FuturesReply::Eager(result),
                Err(message) => return protocol_violation(message),
            },
            Suspension::ResolveFutures { .. } => FuturesReply::Batch(results),
            _ => return protocol_violation("ResumeFutures without suspended futures"),
        };
        let progress = self.take_suspended();
        let mut print = ProtoPrint::new(sink, self.print_flush_interval);
        let outcome = match reply {
            FuturesReply::Eager(result) => {
                self.engine
                    .resume_eager(progress, result, PrintWriter::Callback(&mut print))
            }
            FuturesReply::Batch(results) => {
                self.engine
                    .resume_futures(progress, results, PrintWriter::Callback(&mut print))
            }
        };
        let event = self.drive(outcome, &mut print);
        print.drain();
        event
    }

    /// Takes the suspended feed out of the state the caller just checked.
    fn take_suspended(&mut self) -> E::Progress {
        let SessionState::Suspended(progress) = mem::replace(&mut self.state, SessionState::Configured(None)) else {
            unreachable!("checked by the caller");
        };
        progress
    }

    /// Serializes the current session, and the metadata that lives outside it,
    /// into the engine's dump format. The session stays live — dumping is read-only.
    fn handle_dump(&mut self) -> pb::WorkerEvent {
        // a never-fed session is materialized into an empty repl so it can be
        // dumped; a never-configured worker has nothing to dump
        if let Err(event) = self.ensure_repl() {
            return *event;
        }
        let session = match &self.state {
            SessionState::Ready(repl) => SessionRef::Idle(repl),
            SessionState::Suspended(progress) => SessionRef::Suspended(progress),
            SessionState::Parked(pending) => return error_event(ExcType::RuntimeError, E::pending_dump_error(pending)),
            SessionState::Configured(_) => unreachable!("ensure_repl materialized the repl or errored"),
        };
        match self.engine.dump(&self.script_name, session) {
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
        let SessionState::Configured(config) = &self.state else {
            return protocol_violation("Load requires a session that has not started (a feed has already run)");
        };
        let settings = self.settings(config.as_deref().unwrap_or(&pb::Configure::default()));
        let Loaded {
            script_name,
            mut session,
            restored,
        } = match self.engine.load(&load.state) {
            Ok(loaded) => loaded,
            Err(message) => return protocol_violation(&message),
        };
        let tracker = match &session {
            LoadedSession::Idle(repl) | LoadedSession::Complete { repl, .. } => E::repl_tracker(repl),
            LoadedSession::Suspended(progress) => E::progress_tracker(progress),
        };
        if tracker.execution_clock() != settings.execution_clock {
            return protocol_violation("snapshot execution clock differs from Configure");
        }
        if self.legacy_binary_writes
            && let LoadedSession::Suspended(progress) = &mut session
            && let Suspension::OsCall { call, .. } = E::suspension(progress)
            && requires_positional_writes(call)
        {
            return protocol_violation("snapshot requires positional filesystem writes");
        }
        // Retain snapshot clocks and stricter limits across both idle and suspended restores.
        // The checkout's `OsPolicy` replaces the dump's: the policy is the restoring host's
        // authority over the clock, zone, sleeps and entropy, not session state.
        E::restore_settings(&mut session, &settings);
        // In-process Rust producers can dump suspensions exceeding the wire size limit;
        // check transport compatibility even though snapshot integrity is the host's responsibility.
        let mut event = match session {
            LoadedSession::Idle(repl) => {
                self.state = SessionState::Ready(repl);
                ok_event()
            }
            LoadedSession::Complete { repl, value } => {
                self.state = SessionState::Ready(repl);
                complete_event(value)
            }
            LoadedSession::Suspended(mut progress) => {
                let mut event = suspension_event::<E>(&mut progress);
                // size-checked with the stamps `handle` sends it with
                stamp_budget(&mut event, E::progress_tracker(&progress));
                if let Some(message) = oversize_suspension_error_message(&event) {
                    return protocol_violation(&message);
                }
                self.state = SessionState::Suspended(progress);
                event
            }
        };
        // adopt the restored metadata only once the payload actually loaded —
        // a failed load leaves the worker in its prior un-started state,
        // re-loadable. Surface the adopted script name so the client can
        // report it without parsing the opaque dump.
        self.script_name = script_name;
        self.engine.adopt(restored);
        event.restored_script_name = Some(self.script_name.clone());
        event
    }

    /// Runs until a turn-ending event. OS calls not answered by `OsPolicy`
    /// go to the client, including all filesystem I/O. Calls to async host
    /// functions stream through `print` and continue (see [`Self::start_call`]).
    fn drive(&mut self, mut step: Step<E>, print: &mut ProtoPrint<'_>) -> pb::WorkerEvent {
        let step = loop {
            let starts = match &mut step {
                Ok(Outcome::Suspended(progress)) => {
                    let max_suspensions = E::progress_tracker(progress).max_suspensions();
                    self.starts_without_waiting(&E::suspension(progress), max_suspensions)
                }
                _ => false,
            };
            if !starts {
                break step;
            }
            let Ok(Outcome::Suspended(progress)) = step else {
                unreachable!("checked above")
            };
            self.calls_streamed += 1;
            step = self.start_call(progress, print);
        };
        match step {
            Ok(Outcome::Complete { repl, value }) => {
                self.engine.feed_completed(&repl);
                self.state = SessionState::Ready(repl);
                complete_event(value)
            }
            Ok(Outcome::Suspended(mut progress)) => {
                let mut event = suspension_event::<E>(&mut progress);
                // stamped before the size check, so the frame measured is
                // the frame `handle` sends
                stamp_budget(&mut event, E::progress_tracker(&progress));
                if let Some(message) = oversize_suspension_error_message(&event) {
                    self.abort_feed_with_runtime_error(E::into_repl(progress), &message)
                } else {
                    self.state = SessionState::Suspended(progress);
                    event
                }
            }
            Err(failed) => {
                // sandbox-level failure: the session always survives
                let Failed { repl, error } = *failed;
                self.state = SessionState::Ready(repl);
                self.engine.feed_failed();
                error_event_from(&error)
            }
        }
    }

    /// Whether a suspension streams as a started call: the client accepts them in
    /// this feed, the callee is an async host function value or a name the feed declared,
    /// the call is not awaited at once and the session has started fewer calls than `max_suspensions`.
    ///
    /// An immediate `await` with nothing else to run gains nothing from starting,
    /// so it suspends for the host to answer eagerly, costing one suspension, not two.
    ///
    /// Past the limit the call suspends instead, so the client's suspension
    /// budget aborts the feed: a loop of started calls never suspends otherwise.
    fn starts_without_waiting(&self, suspension: &Suspension<'_>, max_suspensions: usize) -> bool {
        let Suspension::FunctionCall {
            function_name,
            object_id,
            allow_eager_await,
            is_async,
            ..
        } = suspension
        else {
            return false;
        };
        self.accepts_streamed_calls
            && self.feed_streams_async_calls
            && !allow_eager_await
            && self.calls_streamed < max_suspensions
            && (*is_async || (object_id.is_none() && self.feed_async_functions.contains(*function_name)))
    }

    /// Streams a call to an async host function as `StreamedCalls` and resumes it
    /// with a pending future, without waiting for the client.
    ///
    /// A call that cannot be sent (its frame is oversize, or the sink failed)
    /// raises `RuntimeError` at the call site instead: the client never saw it,
    /// so no future could ever settle.
    fn start_call(&mut self, mut progress: E::Progress, print: &mut ProtoPrint<'_>) -> Step<E> {
        let Suspension::FunctionCall {
            function_name,
            args,
            call_id,
            object_id,
            position,
            ..
        } = E::suspension(&mut progress)
        else {
            unreachable!("only function calls start without waiting")
        };
        let wire = WireFunctionCall::new(
            function_name.to_owned(),
            mem::take(args),
            call_id,
            object_id,
            false,
            position.clone(),
        );
        let event = event(pb::worker_event::Kind::StreamedCalls(pb::StreamedCalls {
            calls: vec![wire].into(),
        }));
        let sent = match oversize_suspension_error_message(&event) {
            Some(message) => Err(MontyException::new(ExcType::RuntimeError, Some(message))),
            None => print.send_event(&event),
        };
        self.engine.resume_started(progress, sent, PrintWriter::Callback(print))
    }

    /// Ends the current feed with a runtime error while keeping the REPL usable.
    fn abort_feed_with_runtime_error(&mut self, repl: E::Repl, message: &str) -> pb::WorkerEvent {
        self.state = SessionState::Ready(repl);
        self.engine.feed_failed();
        error_event(ExcType::RuntimeError, message)
    }

    /// Drops all session state, returning to the unconfigured state ready for
    /// the next `Configure` (or `Load`).
    fn reset(&mut self) {
        self.state = SessionState::Configured(None);
        self.engine.reset();
        self.script_name = String::new();
        self.print_flush_interval = DEFAULT_PRINT_FLUSH_INTERVAL;
        self.os_policy = OsPolicy::default();
        self.accepts_streamed_calls = false;
        self.feed_streams_async_calls = false;
        self.feed_async_functions.clear();
        self.calls_streamed = 0;
    }
}

/// Wraps an event kind into a `WorkerEvent` with zeroed timing fields;
/// [`Worker::handle`] (and [`Worker::fatal_event`]) stamps the timing fields onto
/// every turn-ending event just before it is sent.
pub(crate) fn event(kind: pb::worker_event::Kind) -> pb::WorkerEvent {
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

/// Builds a turn-ending `Error` event, preserving the exception's traceback.
#[must_use]
pub fn error_event_from(exc: &MontyException) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::Error(pb::Error {
        exception: Some(exc.into()),
    }))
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

/// Builds the announcement of a suspension, **moving** the call's arguments or
/// OS payload into it.
///
/// The suspension keeps its payload — a `Dump` of the suspended state (and its
/// replay on `Load`) needs it — so it comes back via
/// [`Worker::reclaim_suspension_payload`] once the event has been sent. It is
/// lent rather than copied because it is the largest thing a suspension
/// carries and is already live twice over (the interpreter's own values,
/// plus this converted copy): a third copy for the announcement, on top of the
/// encode buffer, is what used to push a large host-call argument past the
/// session's memory limit. `GetEnviron` is the placeholder an OS call leaves
/// behind: a unit variant, so the swap allocates nothing.
fn suspension_event<E: Engine>(progress: &mut E::Progress) -> pb::WorkerEvent {
    match E::suspension(progress) {
        Suspension::FunctionCall {
            function_name,
            args,
            call_id,
            object_id,
            allow_eager_await,
            position,
            ..
        } => event(pb::worker_event::Kind::FunctionCall(WireFunctionCall::new(
            function_name.to_owned(),
            mem::take(args),
            call_id,
            object_id,
            allow_eager_await,
            position.clone(),
        ))),
        Suspension::OsCall {
            call,
            call_id,
            allow_eager_await,
            position,
        } => {
            let function_call = mem::replace(call, OsFunctionCall::GetEnviron);
            event(pb::worker_event::Kind::OsCall(os_call_to_proto(
                call_id,
                function_call,
                allow_eager_await,
                position,
            )))
        }
        Suspension::NameLookup {
            name,
            object_id,
            position,
        } => event(pb::worker_event::Kind::NameLookup(pb::NameLookup {
            name: name.to_owned(),
            object_id: object_id.as_ref().map(uuid_to_pb),
            position: Some(position.into()),
        })),
        Suspension::ResolveFutures {
            pending_call_ids,
            position,
        } => event(pb::worker_event::Kind::ResolveFutures(pb::ResolveFutures {
            pending_call_ids: pending_call_ids.to_vec().into(),
            position: Some(position.into()),
        })),
    }
}

fn complete_event(value: MontyObject) -> pb::WorkerEvent {
    event(pb::worker_event::Kind::Complete(value.into()))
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
