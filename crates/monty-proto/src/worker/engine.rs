//! The seam between the protocol worker and a language runtime.
//!
//! [`Worker`](super::Worker) owns everything the wire defines: request
//! dispatch, the session state machine, call-id validation, event framing,
//! budget stamping, print pacing and streamed calls. It asks an [`Engine`] for
//! everything the language defines: how a session is created, fed, suspended,
//! resumed, dumped and restored. Python implements it in `python.rs`.

use monty_types::{
    CallArgs, ExecutionClock, ExtFunctionResult, Language, MontyException, MontyObject, MontyUuid, NameLookupResult,
    NamedValues, OsFunctionCall, OsPolicy, PrintWriter, ResourceLimits, ResourceTracker, SourceRange,
};

use crate::pb;

/// A language runtime driven by the protocol worker.
///
/// Methods that run sandbox code take the turn's `PrintWriter`, so output
/// streams as `Print` events while the engine runs. Methods that consume a
/// session give it back inside their result, so the session survives a failed feed.
pub trait Engine: Default {
    /// An idle session, between feeds.
    type Repl;
    /// A feed suspended on the host; never a completed one.
    type Progress;
    /// A feed parked before it runs, waiting on a host answer (Python's type-check imports).
    type Pending;
    /// Session metadata a dump carries beside the session, handed to [`adopt`](Self::adopt).
    type Restored;

    /// Languages this engine compiles; the first is the runtime's default.
    const LANGUAGES: &'static [Language];

    /// Validates the engine's own `Configure` fields; `Err` is the `SessionRefused` message.
    fn configure(&mut self, configure: &pb::Configure) -> Result<(), String>;

    /// Work the engine does between sessions, while the worker is idle.
    /// `Err` is reported by the caller, which keeps serving.
    fn warm_up(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// Whether the materialized session type checks fed snippets, for the host's budget.
    fn type_checks(&self) -> bool;

    /// Builds the idle session the first feed or dump materializes.
    /// `Err` ends the turn with that exception, leaving the session unstarted.
    fn create_repl(&mut self, config: &pb::Configure, settings: &SessionSettings)
    -> Result<Self::Repl, MontyException>;

    /// Prepares and runs a snippet: it runs, waits on the host first, or is rejected.
    fn feed(&mut self, repl: Self::Repl, feed: FeedInput, script_name: &str, print: PrintWriter<'_>) -> FeedStep<Self>;

    /// Continues a parked feed with the host's answer to its ask.
    fn resume_pending(
        &mut self,
        pending: Box<Self::Pending>,
        resume: pb::ResumeCall,
        script_name: &str,
        print: PrintWriter<'_>,
    ) -> PendingStep<Self>;

    /// Ends a parked feed with `exc`, returning the session and the turn-ending event.
    fn abort_pending(&mut self, pending: Box<Self::Pending>, exc: &MontyException) -> (Self::Repl, pb::WorkerEvent);

    /// Why a parked feed cannot be dumped.
    fn pending_dump_error(pending: &Self::Pending) -> &'static str;

    /// Called when a feed completed, before the session is stored.
    fn feed_completed(&mut self, repl: &Self::Repl);

    /// Called when a feed failed or was aborted after it started.
    fn feed_failed(&mut self);

    /// Answers a `FunctionCall` or `OsCall` suspension.
    fn resume_call(
        &mut self,
        progress: Self::Progress,
        result: ExtFunctionResult,
        print: PrintWriter<'_>,
    ) -> Step<Self>;

    /// Answers a call that allowed an eager await with its settled coroutine.
    fn resume_eager(
        &mut self,
        progress: Self::Progress,
        result: Result<MontyObject, MontyException>,
        print: PrintWriter<'_>,
    ) -> Step<Self>;

    /// Continues a function call the worker streamed: with a pending future when
    /// `sent` is `Ok`, or raising its error at the call site, in the same turn.
    fn resume_started(
        &mut self,
        progress: Self::Progress,
        sent: Result<(), MontyException>,
        print: PrintWriter<'_>,
    ) -> Step<Self>;

    /// Answers a `NameLookup` suspension.
    fn resume_name_lookup(
        &mut self,
        progress: Self::Progress,
        result: NameLookupResult,
        print: PrintWriter<'_>,
    ) -> Step<Self>;

    /// Delivers settled futures to a `ResolveFutures` suspension.
    fn resume_futures(
        &mut self,
        progress: Self::Progress,
        results: Vec<(u32, ExtFunctionResult)>,
        print: PrintWriter<'_>,
    ) -> Step<Self>;

    /// Raises `exc` uncatchably at the suspension point.
    fn abort(&mut self, progress: Self::Progress, exc: MontyException, print: PrintWriter<'_>) -> Step<Self>;

    /// What a suspended feed waits for, with mutable access to the payloads the announcement lends to the wire.
    fn suspension(progress: &mut Self::Progress) -> Suspension<'_>;

    /// Discards a suspended feed, keeping the session.
    fn into_repl(progress: Self::Progress) -> Self::Repl;

    /// The idle session's resource tracker.
    fn repl_tracker(repl: &Self::Repl) -> &ResourceTracker;

    /// The suspended feed's resource tracker.
    fn progress_tracker(progress: &Self::Progress) -> &ResourceTracker;

    /// The parked feed's resource tracker.
    fn pending_tracker(pending: &Self::Pending) -> &ResourceTracker;

    /// Serializes the session and the metadata that lives outside it;
    /// `Err` is the message of the `dump failed: …` protocol violation.
    fn dump(&self, script_name: &str, session: SessionRef<'_, Self>) -> Result<Vec<u8>, String>;

    /// Restores a dump without adopting anything yet: the worker checks it,
    /// applies [`restore_settings`](Self::restore_settings), then calls [`adopt`](Self::adopt).
    /// `Err` is the protocol-violation message.
    fn load(&self, state: &[u8]) -> Result<Loaded<Self>, String>;

    /// Applies the checkout's settings to a restored session, tightening its limits.
    fn restore_settings(session: &mut LoadedSession<Self>, settings: &SessionSettings);

    /// Takes on the metadata of a session that just loaded.
    fn adopt(&mut self, restored: Self::Restored);

    /// Drops all session state.
    fn reset(&mut self);
}

/// The protocol-level settings a session runs under, from its `Configure`.
#[derive(Debug, Clone)]
pub struct SessionSettings {
    /// The script name used in tracebacks and diagnostics.
    pub script_name: String,
    /// Resource limits; a restored session tightens its own limits to these.
    pub limits: ResourceLimits,
    /// The clock that times the session.
    pub execution_clock: ExecutionClock,
    /// The host's policy for clocks, zones, sleeps and entropy.
    pub os_policy: OsPolicy,
    /// The client cannot service positional binary writes.
    pub legacy_binary_writes: bool,
}

/// One `Feed` request, with its inputs decoded.
pub struct FeedInput {
    /// The snippet.
    pub code: String,
    /// Names bound before the snippet runs.
    pub inputs: NamedValues,
    /// A working directory to switch to; empty keeps the current one.
    pub cwd: String,
    /// Exclude the snippet from type checking.
    pub skip_type_check: bool,
    /// Ask the host for imported files the type checker needs.
    pub resolve_type_check_imports: bool,
}

/// How a feed proceeds once the engine has looked at it.
pub enum FeedStep<E: Engine> {
    /// The snippet ran: it completed, suspended or failed.
    Ran(Step<E>),
    /// The snippet waits on the host: the event is an `OsCall` ask.
    Parked(Box<E::Pending>, pb::WorkerEvent),
    /// The snippet does not run; the session is ready again and the event ends the turn.
    Rejected(E::Repl, pb::WorkerEvent),
}

/// The result of answering a parked feed.
pub enum PendingStep<E: Engine> {
    /// The answer was applied.
    Fed(FeedStep<E>),
    /// The answer was malformed: the event is a protocol violation and the feed stays parked.
    Invalid(Box<E::Pending>, pb::WorkerEvent),
}

/// What a run or resume produced: the session carries on idle or suspended,
/// or the feed failed and the session survives.
pub type Step<E> = Result<Outcome<E>, Box<Failed<E>>>;

/// A feed that completed or suspended.
pub enum Outcome<E: Engine> {
    /// The snippet completed; the session is ready again.
    Complete {
        /// The session.
        repl: E::Repl,
        /// The snippet's result.
        value: MontyObject,
    },
    /// The snippet waits on the host.
    Suspended(E::Progress),
}

/// A feed that failed with a sandbox exception; the session survives.
pub struct Failed<E: Engine> {
    /// The session, ready for the next feed.
    pub repl: E::Repl,
    /// The exception that ended the feed.
    pub error: MontyException,
}

/// What a suspended feed waits for.
///
/// `args` and `call` are borrowed mutably: the announcement lends them to the
/// event and the worker moves them back once it is sent, since a dump needs them.
pub enum Suspension<'a> {
    /// An external function call, or a host method call when `object_id` is set.
    FunctionCall {
        /// The function or method name.
        function_name: &'a str,
        /// Positional and keyword arguments.
        args: &'a mut CallArgs,
        /// The id the host answers with.
        call_id: u32,
        /// The receiver of a host method call.
        object_id: Option<MontyUuid>,
        /// Whether the host may answer with a settled coroutine.
        allow_eager_await: bool,
        /// The callee is an async host function value.
        is_async: bool,
        /// Where the call is in the source.
        position: &'a SourceRange,
    },
    /// An OS operation for the host to service.
    OsCall {
        /// The typed call.
        call: &'a mut OsFunctionCall,
        /// The id the host answers with.
        call_id: u32,
        /// Whether the host may answer with a future.
        allow_eager_await: bool,
        /// Where the call is in the source.
        position: &'a SourceRange,
    },
    /// An undefined name, or a lazy attribute of a host object when `object_id` is set.
    NameLookup {
        /// The name being looked up.
        name: &'a str,
        /// The host object whose attribute is read.
        object_id: Option<MontyUuid>,
        /// Where the name is in the source.
        position: &'a SourceRange,
    },
    /// Every task is blocked on host futures.
    ResolveFutures {
        /// The futures the sandbox waits on.
        pending_call_ids: &'a [u32],
        /// Where the main task's blocked `await` is in the source.
        position: &'a SourceRange,
    },
}

/// A borrowed session to dump.
pub enum SessionRef<'a, E: Engine> {
    /// Between feeds.
    Idle(&'a E::Repl),
    /// Mid-feed, waiting on the host.
    Suspended(&'a E::Progress),
}

/// A session restored from a dump.
pub struct Loaded<E: Engine> {
    /// The script name the dump was taken under.
    pub script_name: String,
    /// The restored session.
    pub session: LoadedSession<E>,
    /// Metadata for [`Engine::adopt`].
    pub restored: E::Restored,
}

/// The state a dump restores to.
pub enum LoadedSession<E: Engine> {
    /// Between feeds.
    Idle(E::Repl),
    /// Mid-feed; the worker re-announces the suspension.
    Suspended(E::Progress),
    /// A dump taken at completion, which the worker reports as `Complete`.
    Complete {
        /// The session.
        repl: E::Repl,
        /// The completed snippet's result.
        value: MontyObject,
    },
}
