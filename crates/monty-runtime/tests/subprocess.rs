//! Integration tests for `monty subprocess`: spawn the real binary and
//! drive it over the wire protocol, including crash scenarios — the entire
//! point of the subprocess mode is that a dead worker is a recoverable event
//! for the client.

use std::{
    io::{Read, Write},
    iter::repeat_n,
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use monty_proto::{
    BudgetVec, FrameError, FrameReader, MAX_FRAME_LEN, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION,
    WireFunctionCall, exceeds_max_frame_len, ext_result_to_proto, named_values_to_proto, pb, write_frame,
};
use monty_types::{
    CallArgs, DateTimeSource, ExcType, ExtFunctionResult, FileMode, IMPORT_STUBS_CALL_ID, MontyDate, MontyDateTime,
    MontyException, MontyFileHandle, MontyObject, NameLookupResult, NamedValues, OsPolicy, RandomSeed, RandomStart,
    SandboxTimeZone, SleepMode, SourceRange,
    scan::{EntryInfo, ScanEntry, scan_reply},
    unstable::{self, MontyNode},
};

/// How long a death-expecting helper waits for the worker to exit. Generous:
/// the regression it guards is "the worker never dies", so the only cost of a
/// long wait is how late that failure is reported on a slow CI machine.
const DEATH_TIMEOUT: Duration = Duration::from_secs(20);

fn configure() -> pb::Configure {
    pb::Configure {
        script_name: "main.py".to_owned(),
        limits: None,
        type_check: false,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        assert_message_annotations: None,
        ..Default::default()
    }
}

/// The clock and the sleeps routed to the client.
fn call_host() -> OsPolicy {
    OsPolicy {
        datetime: DateTimeSource::CallHost,
        sleep: SleepMode::CallHost,
        ..OsPolicy::default()
    }
}

/// A spawned `monty subprocess` worker with framed pipes.
struct ChildProc {
    child: Child,
    writer: ChildStdin,
    reader: FrameReader<ChildStdout>,
}

impl ChildProc {
    /// Spawns the worker with its stderr inherited, so diagnostics show up in
    /// the test output.
    fn spawn() -> Self {
        Self::spawn_with(Stdio::inherit(), &[])
    }

    /// Start a fresh session with a memory ceiling for allocation tests.
    fn with_memory_limit(max_memory: u64) -> Self {
        let mut child = Self::spawn();
        child.create_repl_with(configure_with_max_memory(max_memory));
        child
    }

    /// Spawns a child that builds its type checker while idle (`--prewarm-type-checker`).
    fn spawn_warm() -> Self {
        Self::spawn_with(Stdio::inherit(), &["--prewarm-type-checker"])
    }

    /// Spawns the worker with its stderr captured, for tests asserting on the
    /// diagnostics it prints before dying (see [`Self::reap_with_stderr`]).
    fn spawn_stderr_piped() -> Self {
        Self::spawn_with(Stdio::piped(), &[])
    }

    fn spawn_with(stderr: Stdio, args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_monty"))
            .arg("subprocess")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("failed to spawn monty subprocess");
        let writer = child.stdin.take().expect("child stdin");
        let reader = FrameReader::new(child.stdout.take().expect("child stdout"));
        Self { child, writer, reader }
    }

    fn send(&mut self, kind: pb::client_request::Kind) {
        write_frame(
            &mut self.writer,
            &pb::ClientRequest {
                kind: Some(kind),
                traceparent: None,
            },
        )
        .expect("failed to write request");
    }

    /// Sends a `Configure` carrying the session's first request, and reads
    /// its streamed prints and its turn-ending event whole.
    fn send_opening(
        &mut self,
        first: pb::configure::First,
        configure: pb::Configure,
    ) -> (Vec<pb::Print>, pb::WorkerEvent) {
        self.send(pb::client_request::Kind::Configure(pb::Configure {
            first: Some(first),
            ..configure
        }));
        let mut prints = Vec::new();
        loop {
            let event = self
                .reader
                .read::<pb::WorkerEvent>()
                .expect("failed to read event")
                .expect("unexpected EOF from worker");
            match event.kind {
                Some(pb::worker_event::Kind::Print(print)) => prints.push(print),
                _ => return (prints, event),
            }
        }
    }

    /// Reads a single event.
    fn recv(&mut self) -> pb::worker_event::Kind {
        self.reader
            .read::<pb::WorkerEvent>()
            .expect("failed to read event")
            .expect("unexpected EOF from worker")
            .kind
            .expect("event has no kind")
    }

    /// Reads until the turn-ending event, collecting streamed prints.
    fn recv_turn(&mut self) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        let mut prints = Vec::new();
        loop {
            match self.recv() {
                pb::worker_event::Kind::Print(print) => prints.push(print),
                other => return (prints, other),
            }
        }
    }

    fn create_repl(&mut self) {
        self.create_repl_with(configure());
    }

    fn create_repl_with_os_policy(&mut self, os_policy: &OsPolicy) {
        self.create_repl_with(pb::Configure {
            os_policy: Some(os_policy.into()),
            ..configure()
        });
    }

    fn create_repl_with(&mut self, create: pb::Configure) {
        self.send(pb::client_request::Kind::Configure(create));
        match self.recv() {
            pb::worker_event::Kind::Ok(_) => {}
            other => panic!("expected Ok for Configure, got {other:?}"),
        }
    }

    /// Feeds a snippet and returns `(prints, turn-ending event)`.
    fn feed(&mut self, code: &str) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        self.feed_with(code, NamedValues::new())
    }

    fn feed_with(&mut self, code: &str, inputs: NamedValues) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        let (inputs, values) = named_values_to_proto(inputs);
        self.send(pb::client_request::Kind::Feed(pb::Feed {
            code: code.to_owned(),
            inputs,
            values: Some(values),
            skip_type_check: false,
            cwd: "/".to_owned(),
            async_functions: Vec::new().into(),
            stream_async_calls: false,
            resolve_type_check_imports: false,
        }));
        self.recv_turn()
    }

    /// Feeds a snippet and asserts it completes, returning the value.
    #[track_caller]
    fn feed_complete(&mut self, code: &str) -> MontyObject {
        let (_, event) = self.feed(code);
        expect_complete(event)
    }

    fn resume_call(
        &mut self,
        call_id: u32,
        result: pb::ext_function_result::Kind,
    ) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        self.send(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id,
            result: Some(pb::ExtFunctionResult { kind: Some(result) }),
            values: None,
        }));
        self.recv_turn()
    }

    /// Answers a suspended call with a returned value.
    fn resume_return(&mut self, call_id: u32, value: MontyObject) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        let (result, values) = ext_result_to_proto(ExtFunctionResult::Return(value));
        self.send(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id,
            result: Some(result),
            values,
        }));
        self.recv_turn()
    }

    /// Answers a suspended call with a future that the parent resolves later.
    fn resume_future(&mut self, call_id: u32) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        let (result, values) = ext_result_to_proto(ExtFunctionResult::Future(call_id));
        self.send(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id,
            result: Some(result),
            values,
        }));
        self.recv_turn()
    }

    /// Answers one pending future after a `ResolveFutures` suspension.
    fn resume_futures_one(
        &mut self,
        call_id: u32,
        result: ExtFunctionResult,
    ) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        let (result, values) = ext_result_to_proto(result);
        self.send(pb::client_request::Kind::ResumeFutures(pb::ResumeFutures {
            results: vec![pb::FutureResult {
                call_id,
                result: Some(result),
            }]
            .into(),
            values,
        }));
        self.recv_turn()
    }

    /// Feeds a snippet expected to kill the worker, asserting no turn-ending
    /// event arrives — EOF (the usual case) or a truncated frame instead.
    #[track_caller]
    fn feed_expecting_death(&mut self, code: &str) {
        self.send(pb::client_request::Kind::Feed(pb::Feed {
            code: code.to_owned(),
            inputs: vec![].into(),
            values: None,
            skip_type_check: false,
            cwd: "/".to_owned(),
            async_functions: Vec::new().into(),
            stream_async_calls: false,
            resolve_type_check_imports: false,
        }));
        self.expect_death();
    }

    /// Writes a bare 200 MiB frame-length prefix — no body — and expects the
    /// worker to die buying the buffer: under the wire cap, over any limit a
    /// test applies, and four bytes of writing, so the client cannot block on a
    /// pipe whose reader has already gone.
    #[track_caller]
    fn oversized_prefix_expecting_death(&mut self) {
        self.writer
            .write_all(&(200u32 * 1024 * 1024).to_le_bytes())
            .expect("failed to write length prefix");
        self.expect_death();
    }

    /// Asserts the worker dies without a turn-ending event: EOF (the usual
    /// case) or a truncated frame. Waits for the exit *first* — a surviving
    /// worker writes nothing, so reading it would block forever and hang the
    /// suite instead of failing it; once it is dead the read cannot block.
    #[track_caller]
    fn expect_death(&mut self) {
        let deadline = Instant::now() + DEATH_TIMEOUT;
        while self.child.try_wait().expect("failed to poll child").is_none() {
            assert!(
                Instant::now() < deadline,
                "expected the worker to die, still alive after {DEATH_TIMEOUT:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        match self.reader.read::<pb::WorkerEvent>() {
            Ok(None) | Err(_) => {}
            Ok(Some(event)) => panic!("expected the worker to die, got {:?}", event.kind),
        }
    }

    /// Waits for the worker and returns its status with everything it wrote to
    /// stderr. Only valid for a worker spawned by [`Self::spawn_stderr_piped`].
    fn reap_with_stderr(&mut self) -> (ExitStatus, String) {
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .expect("child stderr must be piped")
            .read_to_string(&mut stderr)
            .expect("failed to read child stderr");
        let status = self.child.wait().expect("failed to wait for child");
        (status, stderr)
    }

    /// Tells the worker to shut down and asserts a clean exit.
    fn shutdown(mut self) {
        self.send(pb::client_request::Kind::Shutdown(pb::Shutdown {}));
        match self.recv() {
            pb::worker_event::Kind::Ok(_) => {}
            other => panic!("expected Ok for Shutdown, got {other:?}"),
        }
        let status = self.child.wait().expect("failed to wait for child");
        assert!(status.success(), "child exited with {status:?}");
    }
}

impl Drop for ChildProc {
    fn drop(&mut self) {
        // don't leak workers when a test fails mid-protocol
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The value of a `Complete` event.
#[track_caller]
fn expect_complete(event: pb::worker_event::Kind) -> MontyObject {
    match event {
        pb::worker_event::Kind::Complete(complete) => MontyObject::try_from(complete).expect("invalid complete value"),
        other => panic!("expected Complete, got {other:?}"),
    }
}

#[track_caller]
fn expect_refusal(event: pb::worker_event::Kind) -> String {
    match event {
        pb::worker_event::Kind::SessionRefused(refused) => refused.message,
        other => panic!("expected SessionRefused, got {other:?}"),
    }
}

fn expect_error(event: pb::worker_event::Kind) -> pb::RaisedException {
    match event {
        pb::worker_event::Kind::Error(error) => error.exception.expect("error has no exception"),
        other => panic!("expected Error, got {other:?}"),
    }
}

/// The positional arguments of an announced call, each copied out of the call's arena.
#[track_caller]
fn call_args(call: &WireFunctionCall) -> Vec<MontyObject> {
    call.clone()
        .into_call_args()
        .expect("valid call arguments")
        .args()
        .map(|arg| arg.to_owned())
        .collect()
}

// =============================================================================
// Happy path
// =============================================================================

#[test]
fn session_state_persists_across_feeds() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    assert_eq!(child.feed_complete("x = 1 + 2\nx"), MontyObject::int(3));
    // `x` defined by the first feed is visible to the second
    assert_eq!(child.feed_complete("x * 2"), MontyObject::int(6));
    child.shutdown();
}

#[test]
fn inputs_are_injected() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let inputs = NamedValues::from(vec![("a".to_owned(), MontyObject::int(20))]);
    let (_, event) = child.feed_with("a + 1", inputs);
    assert_eq!(expect_complete(event), MontyObject::int(21));
    child.shutdown();
}

#[test]
fn print_output_is_streamed_in_order() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (prints, event) = child.feed("print('one')\nprint('two')\nprint('three', end='')\n'done'");
    expect_complete(event);
    let segments = || prints.iter().flat_map(|print| print.segments.iter());
    let text: String = segments().map(|segment| segment.text.as_str()).collect();
    // the partial (no-newline) third line must still arrive before the turn ends
    assert_eq!(text, "one\ntwo\nthree");
    assert!(segments().all(|segment| segment.stream == i32::from(pb::PrintStream::Stdout)));
    child.shutdown();
}

#[test]
fn runtime_error_preserves_session() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    assert_eq!(child.feed_complete("kept = 41"), MontyObject::none());
    let (_, event) = child.feed("1 / 0");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "ZeroDivisionError");
    assert_eq!(error.message.as_deref(), Some("division by zero"));
    assert!(!error.traceback.is_empty(), "traceback frames must cross the wire");
    // the session survives the error, including earlier globals
    assert_eq!(child.feed_complete("kept + 1"), MontyObject::int(42));
    child.shutdown();
}

/// A `Configure` can carry the session's first `Feed`: one reply, stamped with
/// the acknowledged clock, under the session's limits.
#[test]
fn a_first_feed_opens_its_session() {
    let mut child = ChildProc::spawn();
    let configure = pb::Configure {
        limits: Some(pb::ResourceLimits {
            max_feed_duration_micros: Some(100_000),
            ..Default::default()
        }),
        execution_clock: Some(pb::ExecutionClock::Wall as i32),
        os_policy: Some((&OsPolicy::default()).into()),
        ..configure()
    };
    let (_, event) = child.send_opening(first_feed("while True:\n    pass"), configure);
    assert_eq!(event.execution_clock, Some(pb::ExecutionClock::Wall as i32));
    let error = expect_error(event.kind.expect("event kind"));
    assert_eq!(error.exc_type, "TimeoutError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A refused `Configure` is the reply, and the first request it carries never runs.
#[test]
fn a_refused_configure_runs_nothing() {
    let mut child = ChildProc::spawn();
    let configure = pb::Configure {
        execution_clock: Some(99),
        ..configure()
    };
    let (prints, event) = child.send_opening(first_feed("print('ran')"), configure);
    assert!(prints.is_empty(), "the refused request ran: {prints:?}");
    assert_eq!(
        expect_refusal(event.kind.expect("event kind")),
        "invalid execution_clock"
    );
    // nothing opened, so the worker can still be configured
    child.create_repl();
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A first `Feed` of `code` with no inputs.
fn first_feed(code: &str) -> pb::configure::First {
    pb::configure::First::Feed(pb::Feed {
        code: code.to_owned(),
        inputs: vec![].into(),
        values: None,
        skip_type_check: false,
        cwd: "/".to_owned(),
        async_functions: Vec::new().into(),
        stream_async_calls: false,
        resolve_type_check_imports: false,
    })
}

// =============================================================================
// Suspensions
// =============================================================================

#[test]
fn external_function_round_trip() {
    let mut child = ChildProc::spawn();
    child.create_repl();

    // calling an unknown name suspends at FunctionCall directly (NameLookup
    // is only emitted for bare name *reads*)
    let (_, event) = child.feed("add(1, 2)");
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    assert_eq!(call.function_name, "add");
    assert_eq!(call.object_id, None);
    assert_eq!(call_args(&call), vec![MontyObject::int(1), MontyObject::int(2)]);

    let (_, event) = child.resume_return(call.call_id, MontyObject::int(3));
    assert_eq!(expect_complete(event), MontyObject::int(3));
    child.shutdown();
}

/// `AbortFeed` raises the supplied error uncatchably and keeps the session usable.
#[test]
fn abort_feed_round_trip() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) =
        child.feed("while True:\n    try:\n        open('/etc/passwd')\n    except Exception:\n        pass");
    let pb::worker_event::Kind::OsCall(_) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    child.send(pb::client_request::Kind::AbortFeed(pb::AbortFeed {
        exception: Some(pb::RaisedException {
            exc_type: "RuntimeError".to_owned(),
            message: Some("suspension limit 3 exceeded".to_owned()),
            traceback: BudgetVec::new(),
            data: None,
        }),
    }));
    let (_, event) = child.recv_turn();
    let error = expect_error(event);
    assert_eq!(error.exc_type, "RuntimeError");
    assert_eq!(error.message.as_deref(), Some("suspension limit 3 exceeded"));
    assert_eq!(
        error
            .traceback
            .first()
            .and_then(|frame| frame.start.map(|loc| loc.line)),
        Some(3)
    );
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A suspension announcement is size-checked *with* its session stamps: one
/// that fits `MAX_FRAME_LEN` only before the stamps are added must be refused
/// as the clean oversized-argument error, not fail at send time and kill the
/// worker (the client would never learn the resume point).
///
/// Allocates ~256 MiB several times over (sizing here, the sandbox string, its
/// wire copy), so it is memory-heavy; disable it if it proves flaky in CI.
#[test]
fn near_limit_suspension_is_refused_cleanly() {
    let announcement = |arg_len: usize| pb::WorkerEvent {
        kind: Some(pb::worker_event::Kind::FunctionCall(WireFunctionCall::new(
            "f".to_owned(),
            CallArgs::from(vec![MontyObject::string("x".repeat(arg_len))]),
            1,
            None,
            false,
            SourceRange {
                filename: "main.py".to_owned(),
                start: 0,
                end: 7,
            },
        ))),
        ..Default::default()
    };
    // Size the argument so the unstamped announcement is exactly
    // `MAX_FRAME_LEN`: shrink an oversize probe by its excess, then walk up
    // past the length varints that lose a byte as the sizes they describe
    // drop below 2^28 (= `MAX_FRAME_LEN`).
    let probe = MAX_FRAME_LEN as usize + 16;
    let probe_len = exceeds_max_frame_len(&announcement(probe)).expect("probe exceeds the limit") as usize;
    let mut arg_len = probe - (probe_len - MAX_FRAME_LEN as usize);
    while exceeds_max_frame_len(&announcement(arg_len + 1)).is_none() {
        arg_len += 1;
    }
    assert!(exceeds_max_frame_len(&announcement(arg_len)).is_none());

    let mut child = ChildProc::spawn();
    // a configured limit is stamped on every reply, so the sent frame is
    // always larger than the unstamped announcement
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: Some(pb::ResourceLimits {
            max_suspensions: Some(5),
            ..Default::default()
        }),
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        ..Default::default()
    });
    let (_, event) = child.feed(&format!("f('x' * {arg_len})"));
    let error = expect_error(event);
    assert_eq!(error.exc_type, "RuntimeError");
    assert!(
        error
            .message
            .as_deref()
            .is_some_and(|m| m.starts_with("argument frame of ") && m.contains("exceeds the maximum of")),
        "unexpected message: {:?}",
        error.message
    );
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

#[test]
fn name_lookup_round_trip() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    // a bare name read suspends at NameLookup; the client supplies the value
    let (_, event) = child.feed("answer + 1");
    let pb::worker_event::Kind::NameLookup(lookup) = event else {
        panic!("expected NameLookup, got {event:?}");
    };
    assert_eq!(lookup.name, "answer");
    child.send(pb::client_request::Kind::ResumeNameLookup(
        NameLookupResult::from(MontyObject::int(41)).into(),
    ));
    let (_, event) = child.recv_turn();
    assert_eq!(expect_complete(event), MontyObject::int(42));
    child.shutdown();
}

/// An `error` answer to a name lookup is raised inside the sandbox where the
/// name was read — catchable there, and reported with a sandbox traceback
/// when it is not — and the session survives it.
#[test]
fn name_lookup_error_raises_in_sandbox() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("try:\n    secret\nexcept PermissionError as e:\n    caught = str(e)\ncaught");
    let pb::worker_event::Kind::NameLookup(lookup) = event else {
        panic!("expected NameLookup, got {event:?}");
    };
    assert_eq!(lookup.name, "secret");
    let exc = pb::RaisedException {
        exc_type: "PermissionError".to_owned(),
        message: Some("secret is off limits".to_owned()),
        traceback: BudgetVec::new(),
        data: None,
    };
    child.send(pb::client_request::Kind::ResumeNameLookup(pb::ResumeNameLookup {
        values: None,
        kind: Some(pb::resume_name_lookup::Kind::Error(exc.clone())),
    }));
    let (_, event) = child.recv_turn();
    assert_eq!(
        expect_complete(event),
        MontyObject::string("secret is off limits".to_owned())
    );

    let (_, event) = child.feed("secret");
    assert!(matches!(event, pb::worker_event::Kind::NameLookup(_)));
    child.send(pb::client_request::Kind::ResumeNameLookup(pb::ResumeNameLookup {
        values: None,
        kind: Some(pb::resume_name_lookup::Kind::Error(exc)),
    }));
    let (_, event) = child.recv_turn();
    let error = expect_error(event);
    assert_eq!(error.exc_type, "PermissionError");
    assert_eq!(error.message.as_deref(), Some("secret is off limits"));
    assert!(
        !error.traceback.is_empty(),
        "the sandbox frame must be on the traceback"
    );
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

#[test]
fn external_function_not_found_raises_name_error() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("undefined_fn()");
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    // the client has no handler for this name -> Python NameError
    let (_, event) = child.resume_call(
        call.call_id,
        pb::ext_function_result::Kind::NotFound("undefined_fn".to_owned()),
    );
    let error = expect_error(event);
    assert_eq!(error.exc_type, "NameError");
    assert_eq!(error.message.as_deref(), Some("name 'undefined_fn' is not defined"));
    child.shutdown();
}

/// Default sleeps reach the client capped at ten seconds; clock and entropy calls stay in the worker.
#[test]
fn clock_and_entropy_are_answered_in_the_worker_by_default() {
    let mut child = ChildProc::spawn();
    child.create_repl();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before the epoch")
        .as_secs_f64();
    let (_, event) = child.feed(&format!(
        "import time
from datetime import date, datetime
abs(time.time() - {now}) < 60 and date.today().year == datetime.now().year"
    ));
    assert_eq!(expect_complete(event), MontyObject::bool(true));
    let (_, event) = child.feed("import time\ntime.sleep(3600)");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(
        call.call,
        Some(pb::os_call::Call::SystemSleep(pb::os_call::Sleep { seconds: 10.0 }))
    );
    let (_, event) = child.resume_return(call.call_id, MontyObject::none());
    assert_eq!(expect_complete(event), MontyObject::none());
    let (_, event) = child.feed(
        "import asyncio
asyncio.run(asyncio.sleep(3600, 'woken'))",
    );
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(
        call.call,
        Some(pb::os_call::Call::AsyncSystemSleep(pb::os_call::AsyncSleep {
            delay: 10.0
        }))
    );
    let (_, event) = child.resume_return(call.call_id, MontyObject::none());
    assert_eq!(expect_complete(event), MontyObject::string("woken"));
    let (_, event) = child.feed(
        "import random
0 <= random.random() < 1",
    );
    assert_eq!(expect_complete(event), MontyObject::bool(true));
    child.shutdown();
}

#[test]
fn fixed_clock_and_seed_are_answered_in_the_worker() {
    let mut child = ChildProc::spawn();
    child.create_repl_with_os_policy(&OsPolicy {
        datetime: DateTimeSource::Fixed {
            unix_seconds: 1_700_000_000,
            microsecond: 123_456,
        },
        timezone: SandboxTimeZone::Fixed {
            offset_seconds: 7_200,
            name: None,
        },
        random_start: RandomStart::Seed(RandomSeed::Int(42.into())),
        ..OsPolicy::default()
    });

    let (_, event) = child.feed(
        "from datetime import datetime
repr(datetime.now())",
    );
    assert_eq!(
        expect_complete(event),
        MontyObject::string("datetime.datetime(2023, 11, 15, 0, 13, 20, 123456)")
    );
    let (_, event) = child.feed(
        "import time
time.time()",
    );
    assert_eq!(expect_complete(event), MontyObject::float(1_700_000_000.123_456));
    // the zone is also what `astimezone()`, `%Z` and the `time` constants report
    let (_, event) = child.feed(
        "import time
(datetime.now().astimezone().strftime('%H:%M %Z'), time.timezone, time.tzname)",
    );
    assert_eq!(
        expect_complete(event),
        MontyObject::tuple([
            MontyObject::string("00:13 UTC+02:00".to_owned()),
            MontyObject::int(-7_200),
            MontyObject::tuple([
                MontyObject::string("UTC+02:00".to_owned()),
                MontyObject::string("UTC+02:00".to_owned()),
            ]),
        ])
    );
    // CPython: random.seed(42); random.random()
    let (_, event) = child.feed(
        "import random
random.random()",
    );
    assert_eq!(expect_complete(event), MontyObject::float(0.639_426_798_457_883_7));
    child.shutdown();
}

/// Rejecting malformed `OsPolicy` leaves the worker usable.
#[test]
fn invalid_os_policy_is_rejected_on_configure() {
    let mut child = ChildProc::spawn();
    child.send(pb::client_request::Kind::Configure(pb::Configure {
        os_policy: Some(pb::OsPolicy {
            datetime: Some(pb::os_policy::Datetime::Fixed(pb::FixedDateTime {
                unix_seconds: 0,
                microsecond: 1_000_000,
            })),
            ..Default::default()
        }),
        ..configure()
    }));
    assert_eq!(
        expect_refusal(child.recv()),
        "invalid os_policy: invalid value for FixedDateTime.microsecond: 1000000 is not below 1000000"
    );
    child.create_repl();
    child.feed_complete("1 + 1");
    child.shutdown();
}

#[test]
fn clock_calls_bubble_to_client_under_call_host() {
    let mut child = ChildProc::spawn();
    child.create_repl_with_os_policy(&call_host());

    let today = MontyDate {
        year: 2024,
        month: 1,
        day: 15,
    };
    let (_, event) = child.feed("from datetime import date\ndate.today()");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(call.call, Some(pb::os_call::Call::DateToday(pb::Unit {})));
    let (_, event) = child.resume_return(call.call_id, MontyObject::date(today.clone()));
    assert_eq!(expect_complete(event), MontyObject::date(today));

    let now = MontyDateTime {
        year: 2024,
        month: 1,
        day: 15,
        hour: 9,
        minute: 30,
        second: 0,
        microsecond: 0,
        offset_seconds: None,
        timezone_name: None,
    };
    let (_, event) = child.feed("from datetime import datetime\ndatetime.now()");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(
        call.call,
        Some(pb::os_call::Call::DateTimeNow(pb::os_call::DateTimeNow { tz: None }))
    );
    let (_, event) = child.resume_return(call.call_id, MontyObject::datetime(now.clone()));
    assert_eq!(expect_complete(event), MontyObject::datetime(now));

    let (_, event) = child.feed("import time\ntime.time()");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(
        call.call,
        Some(pb::os_call::Call::Time(pb::os_call::TimeCall {
            caller: "time.time".to_owned(),
        }))
    );
    let (_, event) = child.resume_return(call.call_id, MontyObject::float(1_700_000_000.5));
    assert_eq!(expect_complete(event), MontyObject::float(1_700_000_000.5));

    child.shutdown();
}

/// `CallHost` lets the client choose the wait; `time.sleep()` returns `None` regardless of its answer.
#[test]
fn sleep_calls_bubble_to_client_under_call_host() {
    let mut child = ChildProc::spawn();
    child.create_repl_with_os_policy(&call_host());

    let (_, event) = child.feed("import time\ntime.sleep(1.5)");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(
        call.call,
        Some(pb::os_call::Call::Sleep(pb::os_call::Sleep { seconds: 1.5 }))
    );
    let (_, event) = child.resume_return(call.call_id, MontyObject::int(7));
    assert_eq!(expect_complete(event), MontyObject::none());

    let (_, event) = child.feed("import asyncio\nasyncio.run(asyncio.sleep(0.25, 'woken'))");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(
        call.call,
        Some(pb::os_call::Call::AsyncSleep(pb::os_call::AsyncSleep { delay: 0.25 }))
    );
    let (_, event) = child.resume_return(call.call_id, MontyObject::none());
    assert_eq!(expect_complete(event), MontyObject::string("woken"));

    child.shutdown();
}

#[test]
fn os_call_bubbles_to_client_without_mounts() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("from pathlib import Path\nPath('/data.txt').read_text()");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(call.call, Some(pb::os_call::Call::ReadText("/data.txt".to_owned())));

    let (_, event) = child.resume_return(call.call_id, MontyObject::string("hello".to_owned()));
    assert_eq!(expect_complete(event), MontyObject::string("hello".to_owned()));
    child.shutdown();
}

/// A suspension announcement is *lent* its payload rather than given a copy of
/// it, so the worker must have taken it back by the time anything else can see
/// the suspension. Dumping straight after the announcement is what proves it:
/// the dump is built from the stored call, so a payload left behind in the
/// event would come back from `Load` as an argument-less call.
#[test]
fn suspended_call_keeps_its_arguments_for_a_dump() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("ext('hello', 1, key='value')");
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    assert_eq!(
        call_args(&call),
        vec![MontyObject::string("hello".to_owned()), MontyObject::int(1)]
    );

    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
        panic!("expected DumpResult");
    };
    drop(child);

    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let (_, event) = fresh.recv_turn();
    let pb::worker_event::Kind::FunctionCall(restored) = event else {
        panic!("expected re-emitted FunctionCall after Load, got {event:?}");
    };
    assert_eq!(restored.args, call.args);
    assert_eq!(restored.kwargs, call.kwargs);
    assert_eq!(restored.function_name, "ext");
    fresh.shutdown();
}

/// The same loan applies to an `OsCall`'s payload, which is swapped out for a
/// `GetEnviron` placeholder while the announcement is on the wire — a lost
/// payload would come back from `Load` as that placeholder rather than the
/// write.
#[test]
fn suspended_os_call_keeps_its_payload_for_a_dump() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("from pathlib import Path\nPath('/data.txt').write_text('contents')");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };

    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
        panic!("expected DumpResult");
    };
    drop(child);

    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let (_, event) = fresh.recv_turn();
    let pb::worker_event::Kind::OsCall(restored) = event else {
        panic!("expected re-emitted OsCall after Load, got {event:?}");
    };
    assert_eq!(restored.call, call.call);
    assert_eq!(
        restored.call,
        Some(pb::os_call::Call::WriteText(pb::os_call::TextWrite {
            path: "/data.txt".to_owned(),
            data: "contents".to_owned(),
        }))
    );
    fresh.shutdown();
}

#[test]
fn os_call_error_resume_carries_exception() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("from pathlib import Path\nPath('/nope.txt').read_text()");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    let exc = pb::RaisedException {
        exc_type: "FileNotFoundError".to_owned(),
        message: Some("No such file or directory: '/nope.txt'".to_owned()),
        traceback: BudgetVec::new(),
        data: None,
    };
    let (_, event) = child.resume_call(call.call_id, pb::ext_function_result::Kind::Error(exc));
    let error = expect_error(event);
    assert_eq!(error.exc_type, "FileNotFoundError");
    // the worker's VM raised the exception inside the sandbox, so the
    // traceback now includes the sandbox frame
    assert!(!error.traceback.is_empty());
    child.shutdown();
}

// =============================================================================
// Resource limits
// =============================================================================

#[test]
fn worker_enforces_time_limit() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: Some(pb::ResourceLimits {
            max_feed_duration_micros: Some(100_000), // 100ms
            ..Default::default()
        }),
        type_check: false,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        assert_message_annotations: None,
        ..Default::default()
    });
    let (_, event) = child.feed("while True:\n    pass");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "TimeoutError");
    // the feed clock restarts, so the next feed gets the whole budget back —
    // the heap it runs against is what a host should not trust, not the budget
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    // the worker process is reusable too: Reset + Configure starts a session over
    child.send(pb::client_request::Kind::Reset(pb::Reset {}));
    let pb::worker_event::Kind::Ok(_) = child.recv() else {
        panic!("expected Ok for Reset");
    };
    child.create_repl();
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A session's `max_memory` must not disturb work that stays inside it. This
/// small budget includes the real allocations needed to compile and run a feed.
#[test]
fn small_memory_limit_leaves_normal_work_alone() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(64 * 1024));
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// `np.array_equal` compares views where they lie: a copy of either would not fit the limit.
#[test]
fn array_equal_of_views_needs_no_copy() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "import numpy as np\na = np.zeros((300, 300))\nint(np.array_equal(a.T, a[::-1].T))";
    assert_eq!(child.feed_complete(code), MontyObject::int(1));
    child.shutdown();
}

/// Building the indent must reject oversized allocations even for an empty document.
#[test]
fn json_large_indent_preserves_the_worker() {
    for code in [
        "import json\njson.dumps([], indent=10**8)",
        "import json\nclass Writer:\n    def write(self, text):\n        pass\njson.dump([], Writer(), indent=10**8)",
    ] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(10 * 1024 * 1024));
        let (_, event) = child.feed(code);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
        assert_eq!(
            child.feed_complete("json.dumps([1], indent=2)"),
            MontyObject::string("[\n  1\n]"),
        );
        child.shutdown();
    }
}

#[test]
fn json_empty_arrays_do_not_write_indent() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    assert_eq!(
        child.feed_complete("import json\njson.dumps([], indent=700_000)"),
        MontyObject::string("[]"),
    );
    assert_eq!(
        child.feed_complete("json.dumps((), indent=700_000)"),
        MontyObject::string("[]"),
    );
    child.shutdown();
}

#[test]
fn replace_charges_actual_matches() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    for code in [
        "len(('a' + 'b' * 8000).replace('a', 'x' * 60_000))",
        "len((b'a' + b'b' * 8000).replace(b'a', b'x' * 60_000))",
    ] {
        assert_eq!(child.feed_complete(code), MontyObject::int(68_000));
    }
    child.shutdown();
}

/// Crossing the interpreter's soft limit raises an ordinary session error
/// rather than killing the worker, and unwinding releases the incomplete result.
#[test]
fn exceeding_the_soft_memory_limit_preserves_the_worker() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(8 * 1024 * 1024));
    // Strings exceed inline capacity so execution reaches the soft limit.
    // Returning only the length avoids testing the separate export hard limit.
    let (_, event) = child.feed("len([str(i) + 'abcdefghijklmnop' for i in range(131_072)])");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A resource limit hit inside a user `__str__` / `__repr__` that Monty runs to
/// build a message or export a value ends the feed with `MemoryError`, rather
/// than becoming a `KeyError` or a repr string; `except MemoryError` cannot catch it.
#[test]
fn memory_errors_in_user_str_and_repr_are_uncatchable() {
    let cases = [
        // `KeyError` message for a missing dict key and set member
        "class K:\n    def __hash__(self):\n        return 0\n    def __str__(self):\n        return 'x' * 10_000_000\ntry:\n    {}[K()]\nexcept (KeyError, MemoryError):\n    pass\n'caught'",
        "class K:\n    def __hash__(self):\n        return 0\n    def __str__(self):\n        return 'x' * 10_000_000\ntry:\n    set().remove(K())\nexcept (KeyError, MemoryError):\n    pass\n'caught'",
        // a result exported as its repr
        "import functools\nclass R:\n    def __repr__(self):\n        return 'x' * 10_000_000\nfunctools.partial(print, R())",
        // an external call's argument, exported before the call reaches the host
        "import functools\nclass R:\n    def __repr__(self):\n        return 'x' * 10_000_000\ntry:\n    add(functools.partial(print, R()))\nexcept MemoryError:\n    pass\n'caught'",
        // the `os.getenv` default, exported into the `OsCall`
        "import functools, os\nclass R:\n    def __repr__(self):\n        return 'x' * 10_000_000\ntry:\n    os.getenv('KEY', functools.partial(print, R()))\nexcept MemoryError:\n    pass\n'caught'",
    ];
    for code in cases {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(1024 * 1024));
        let (_, event) = child.feed(code);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
        child.shutdown();
    }
}

/// A host that rejects the wait timer call must time the wait out like a fired
/// timer, not raise from the `await`: the timer already decided the wait's fate.
#[test]
fn rejected_wait_timer_completes_as_timeout() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let code = "import asyncio\n\nasync def done():\n    return 1\n\nasync def main():\n    t = asyncio.create_task(done())\n    done_set, pending = await asyncio.wait([t], timeout=1)\n    return len(done_set) + len(pending)\n\nasyncio.run(main())";
    let (_, event) = child.feed(code);
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected timer OsCall, got {event:?}");
    };
    let Some(pb::os_call::Call::AsyncSystemSleep(sleep)) = call.call else {
        panic!("expected async sleep, got {:?}", call.call);
    };
    assert_eq!(sleep.delay.to_bits(), 1.0f64.to_bits());
    let exc = pb::RaisedException {
        exc_type: "RuntimeError".to_owned(),
        message: Some("timer rejected".to_owned()),
        traceback: BudgetVec::new(),
        data: None,
    };
    let (_, event) = child.resume_call(call.call_id, pb::ext_function_result::Kind::Error(exc));
    assert_eq!(expect_complete(event), MontyObject::int(1));
    child.shutdown();
}

/// The wait timer's host answer only signals that the timer fired, so an
/// unconvertible value must not fail the wait. The host may answer it after
/// the wait already has other pending futures, where the value is discarded.
#[test]
fn wait_timer_answer_is_not_converted_after_a_future() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "import asyncio\n\nasync def main():\n    t = asyncio.create_task(asyncio.sleep(3600))\n    done, pending = await asyncio.wait([t], timeout=1)\n    return len(done) + len(pending)\n\nasyncio.run(main())";
    let (_, event) = child.feed(code);
    let first = match event {
        pb::worker_event::Kind::OsCall(call) => call,
        other => panic!("expected OsCall, got {other:?}"),
    };
    let (_, event) = child.resume_future(first.call_id);
    let second = match event {
        pb::worker_event::Kind::OsCall(call) => call,
        other => panic!("expected second OsCall, got {other:?}"),
    };
    let delay = |call: &pb::OsCall| match &call.call {
        Some(pb::os_call::Call::AsyncSystemSleep(sleep)) => sleep.delay,
        other => panic!("expected async sleep, got {other:?}"),
    };
    let second_id = second.call_id;
    let (timer, task) = if delay(&first).to_bits() == 1.0f64.to_bits() {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(delay(&timer).to_bits(), 1.0f64.to_bits());
    assert_eq!(delay(&task).to_bits(), 10.0f64.to_bits());
    let (_, event) = child.resume_future(second_id);
    let pb::worker_event::Kind::ResolveFutures(state) = event else {
        panic!("expected ResolveFutures, got {event:?}");
    };
    assert_eq!(state.pending_call_ids.len(), 2);
    let invalid = MontyObject::repr("discarded timer value".to_owned());
    let (_, event) = child.resume_futures_one(timer.call_id, ExtFunctionResult::Return(invalid));
    assert_eq!(expect_complete(event), MontyObject::int(1));
    child.shutdown();
}

/// Queueing a used coroutine thousands of times makes every task fail at
/// startup. Selecting the successor for each failure must not recurse on the
/// native stack, or a normal program can overflow it before any limit fires.
#[test]
fn used_coroutines_do_not_recurse_while_starting_tasks() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let code = "import asyncio\n\nasync def c():\n    return 1\n\nasync def main():\n    coro = c()\n    await coro\n    tasks = [asyncio.create_task(coro) for _ in range(5000)]\n    return len(tasks)\n\nasyncio.run(main())";
    assert_eq!(child.feed_complete(code), MontyObject::int(5000));
    child.shutdown();
}

/// Async scheduler state is allocator-accounted even though it lives outside
/// Monty's object heap, so recursive gathers reach the soft limit safely.
#[test]
fn async_accumulation_reaches_the_soft_limit() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "import asyncio\nasync def f():\n    return await asyncio.gather(f())\nasyncio.run(f())";
    let (_, event) = child.feed(code);
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A value that already meets its width emits no fill, so a multibyte fill
/// must not be charged as though it were repeated to the full width.
#[test]
fn formatting_without_padding_does_not_charge_fill() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "s = 'x' * 400_000\nlen(f'{s:é<400000}')";
    assert_eq!(child.feed_complete(code), MontyObject::int(400_000));
    child.shutdown();
}

/// Generic string fallback must use the same exact output bound as direct strings.
#[test]
fn formatting_generic_value_without_padding_does_not_charge_fill() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "s = 'x' * 400_000\nclass Value:\n    def __str__(self):\n        return s\nvalue = Value()\nlen(f'{value:é<400000}')";
    assert_eq!(child.feed_complete(code), MontyObject::int(400_000));
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

#[test]
fn impossible_format_capacity_preserves_the_worker() {
    let width = isize::MAX.unsigned_abs() / 'é'.len_utf8() + 2;
    let mut child = ChildProc::spawn();
    child.create_repl();
    for code in [
        format!("'{{0:é<{width}}}'.format('x')"),
        format!("'{{0:é<{width}}}'.format(1)"),
    ] {
        let (_, event) = child.feed(&code);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
    }
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

#[test]
fn large_unnested_format_spec_preserves_the_worker() {
    const SPEC_LEN: usize = 5_500_000;
    let mut template = String::with_capacity(SPEC_LEN + 4);
    template.push_str("{0:");
    template.extend(repeat_n('x', SPEC_LEN));
    template.push('}');

    for junk_len in [5_000_000, 10_000_000] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(16 * 1024 * 1024));
        let inputs = NamedValues::from(vec![("template".to_owned(), MontyObject::string(template.clone()))]);
        // The smaller filler reaches tracked error rendering without room for
        // another spec copy. The larger one requires a preflighted receiver copy.
        let code = format!("junk = 'j' * {junk_len}\ntemplate.format(0)");
        let (_, event) = child.feed_with(&code, inputs);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "junk_len {junk_len}");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
        child.shutdown();
    }
}

#[test]
fn numeric_formatting_peak_memory_preserves_the_worker() {
    for code in [
        "'{:08000000d}'.format(1)",
        "'{:.8000000f}'.format(1.0)",
        // Both parts of a complex expand to the precision.
        "'{:.4000000f}'.format(1 + 1j)",
    ] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(10_000_000));
        let (_, event) = child.feed(code);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
        child.shutdown();
    }
}

/// A complex spec that CPython rejects outright must raise its `ValueError`
/// however large its precision, not the `MemoryError` the precision would cost.
#[test]
fn invalid_complex_spec_is_rejected_before_its_precision_is_charged() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(10_000_000));
    for (code, message) in [
        (
            "'{:=.4000000f}'.format(1 + 1j)",
            "'=' alignment flag is not allowed in complex format specifier",
        ),
        (
            "'{:0.4000000f}'.format(1 + 1j)",
            "Zero padding is not allowed in complex format specifier",
        ),
    ] {
        let (_, event) = child.feed(code);
        let error = expect_error(event);
        assert_eq!(error.exc_type, "ValueError", "{code}");
        assert_eq!(error.message.as_deref(), Some(message), "{code}");
    }
    child.shutdown();
}

/// Gathers nested as *items* of one another (`g = asyncio.gather(g)`) cost no
/// Python frames, so nothing but `max_memory` bounds how deep a nest gets built.
/// Building one too large for the limit must end the run with a `MemoryError`,
/// and the worker must survive it.
#[test]
fn building_a_deep_gather_nest_reaches_the_soft_limit() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    // Built inside a function so unwinding releases the partial nest — a nest
    // left bound at module level keeps the session over its limit.
    let code = "import asyncio\nasync def leaf():\n    return 1\ndef build():\n    g = leaf()\n    for _ in range(50_000):\n        g = asyncio.gather(g)\n    return g\nbuild()";
    let (_, event) = child.feed(code);
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Committing a nest costs a walk frame per level on the way down and a result
/// list per level on the way back up, none of it between bytecode instructions.
/// So a nest that *fits* under `max_memory` can still exceed it when awaited,
/// and that has to arrive as a `MemoryError` rather than as a dead worker: the
/// walk polls the limit as it goes, and preflights its own reallocations.
///
/// Both depths build inside the limit. The small one crosses it during the walk;
/// the large one is where a single `Vec` growth of the walk's stack used to jump
/// clear over the allocator's hard ceiling in one allocation.
#[test]
fn committing_a_deep_gather_nest_reaches_the_soft_limit() {
    for (limit, depth) in [(1024 * 1024, 3_500), (32 * 1024 * 1024, 100_000)] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(limit));
        let build = format!(
            "import asyncio\nasync def leaf():\n    return 1\ng = leaf()\nfor _ in range({depth}):\n    g = asyncio.gather(g)\n1"
        );
        assert_eq!(child.feed_complete(&build), MontyObject::int(1), "depth {depth}");

        let (_, event) = child.feed("await g");
        assert_eq!(expect_error(event).exc_type, "MemoryError", "depth {depth}");
        // Dropping the nest brings the session back under its limit, which it
        // could not do if the worker had died on the hard ceiling instead.
        assert_eq!(
            child.feed_complete("g = None\n1 + 1"),
            MontyObject::int(2),
            "depth {depth}"
        );
        child.shutdown();
    }
}

/// A dict that fits under the soft limit must refuse an oversized copy
/// before allocation can cross the worker's hard ceiling.
#[test]
fn copy_of_a_near_limit_dict_raises_rather_than_dying() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(8 * 1024 * 1024));
    let (_, event) =
        child.feed("import copy\nfrom collections import Counter, defaultdict\nd = {i: i for i in range(100_000)}");
    assert!(
        !matches!(event, pb::worker_event::Kind::Error(_)),
        "the source must fit for this to test the copy, got {event:?}"
    );
    for code in [
        "copy.deepcopy(d)",
        "d.copy()",
        "dict(d)",
        "Counter(d)",
        "defaultdict(None, d)",
    ] {
        let (_, event) = child.feed(code);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
        assert_eq!(child.feed_complete("len(d)"), MontyObject::int(100_000));
    }
    // The session survives, which is the whole point: a hard-limit exit would
    // have taken the worker with it.
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Check that a failed allocation leaves the same worker ready for another feed.
#[track_caller]
fn assert_memory_error(code: &str, max_memory: u64) {
    let mut child = ChildProc::with_memory_limit(max_memory);
    let (_, event) = child.feed(code);
    assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
    child.shutdown();
}

// Enough for one 16 MiB buffer or two 8 MiB buffers, but no extra copy.
const BYTEARRAY_LIMIT: u64 = 24 * 1024 * 1024;

/// A resource failure in __index__ must propagate through membership's buffer fallback.
#[test]
fn bytes_contains_propagates_memory_error() {
    assert_memory_error(
        "class Probe:\n    def __index__(self):\n        return len(bytes(8 * 1024 * 1024))\nProbe() in b'abc'",
        4 * 1024 * 1024,
    );
}

/// The sequence and joined result fit together, but a second array of item references does not.
#[test]
fn bytes_join_borrows_sequence_items() {
    for parts in ["[b'x'] * 100_000", "(b'x',) * 100_000"] {
        let mut child = ChildProc::with_memory_limit(4 * 1024 * 1024);
        child.feed_complete(&format!("parts = {parts}"));
        assert_eq!(child.feed_complete("len(b','.join(parts))"), MontyObject::int(199_999));
        child.shutdown();
    }
}

/// Joining a small result must not require retaining a value for every iterator item.
#[test]
fn bytes_join_streams_iterators() {
    let mut child = ChildProc::with_memory_limit(4 * 1024 * 1024);
    let code = "from itertools import repeat\nlen(b''.join(repeat(b'x', 200_000)))";
    assert_eq!(child.feed_complete(code), MontyObject::int(200_000));
    child.shutdown();
}

#[test]
fn bytearray_hex_respects_memory_limits() {
    for constructor in ["bytes", "bytearray"] {
        let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
        assert_eq!(
            child.feed_complete(&format!("a = {constructor}(4 * 1024 * 1024)\nlen(a.hex())")),
            MontyObject::int(8 * 1024 * 1024),
        );
        assert_eq!(
            child.feed_complete("len(a.hex('-'))"),
            MontyObject::int(12 * 1024 * 1024 - 1),
        );
        let (_, event) = child.feed(&format!("a = None\na = {constructor}(9 * 1024 * 1024)\na.hex()"));
        assert_eq!(expect_error(event).exc_type, "MemoryError");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
        child.shutdown();
    }
}

#[test]
fn bytearray_inplace_repeat_overflow_is_catchable_with_a_memory_limit() {
    let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
    for data in ["b'ab'", "b'abc'"] {
        let code = format!(
            "import sys\na = bytearray({data})\n\
             try:\n    a *= sys.maxsize\nexcept MemoryError:\n    pass\n\
             else:\n    raise AssertionError('expected MemoryError')\na == {data}"
        );
        assert_eq!(child.feed_complete(&code), MontyObject::bool(true));
    }
    child.shutdown();
}

#[test]
fn bytearray_mutation_with_spare_capacity_needs_no_memory() {
    let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
    assert_eq!(
        child.feed_complete(
            "a = bytearray(16 * 1024 * 1024)\nb = a\na *= 1\na += b''\na.extend(b'')\n\
             a.resize(len(a))\na[0:1] = b'x'\na[-1:] = b''\na.resize(15 * 1024 * 1024)\n\
             a.resize(16 * 1024 * 1024)\nassert a is b\nassert a[0] == 120\nlen(a)"
        ),
        MontyObject::int(16 * 1024 * 1024),
    );
    child.shutdown();
}

#[test]
fn bytes_methods_borrow_bytearray_arguments() {
    let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
    child.feed_complete("a = bytearray(16 * 1024 * 1024)");
    // The argument fits once but cannot be copied, even for an empty haystack.
    for code in [
        "b''.find(a) == -1",
        "b''.rfind(a) == -1",
        "b''.count(a) == 0",
        "b''.split(a) == [b'']",
        "b''.rsplit(a) == [b'']",
    ] {
        assert_eq!(child.feed_complete(code), MontyObject::bool(true), "{code}");
    }
    for code in ["b''.replace(a, b'x')", "b''.replace(b'x', a)"] {
        assert_eq!(child.feed_complete(code), MontyObject::bytes(vec![]), "{code}");
    }
    // A match requires a separate result buffer while the replacement is still live.
    let (_, event) = child.feed("b'x'.replace(b'x', a)");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("a.clear()\nlen(a)"), MontyObject::int(0));
    child.shutdown();
}

#[test]
fn bytearray_results_allocate_one_buffer() {
    for operation in [
        "a.lower()",
        "a.upper()",
        "a[:]",
        "a[::-1]",
        "a.strip(b'!')",
        "a.split(b'!')[0]",
        "a.rsplit(b'!')[0]",
        "a.splitlines()[0]",
        "a.partition(b'!')[0]",
        "a.rpartition(b'!')[2]",
        "a.replace(b'!', b'?')",
        "a.ljust(0)",
        "a.rjust(0)",
        "a.center(0)",
        "a.zfill(0)",
        "bytearray().join([a])",
        "bytearray(b'%b') % a",
    ] {
        let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
        assert_eq!(
            child.feed_complete(&format!(
                "a = bytearray(8 * 1024 * 1024)\nb = {operation}\n\
                 assert isinstance(b, bytearray)\nb[0] = 1\nassert a[0] == 0\nlen(b)"
            )),
            MontyObject::int(8 * 1024 * 1024),
            "{operation}",
        );
        child.shutdown();
    }

    let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
    assert_eq!(
        child.feed_complete("text = '00' * (6 * 1024 * 1024)\nlen(bytearray.fromhex(text))"),
        MontyObject::int(6 * 1024 * 1024),
    );
    child.feed_complete("padding = bytearray(7 * 1024 * 1024)");
    let (_, event) = child.feed("bytearray.fromhex(text)");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

#[test]
fn bytearray_path_write_preflights_the_copy() {
    assert_memory_error(
        "from pathlib import Path\na = bytearray(16 * 1024 * 1024)\nPath('/out').write_bytes(a)",
        BYTEARRAY_LIMIT,
    );
}

#[test]
fn bytearray_percent_operands_respect_memory_limits() {
    for constructor in ["bytearray", "bytes"] {
        for template in ["b'%b'", "b'%s'", "bytearray(b'%b')", "bytearray(b'%s')"] {
            let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
            let (_, event) = child.feed(&format!("a = {constructor}(b'x') * (16 * 1024 * 1024)\n{template} % a"));
            assert_eq!(expect_error(event).exc_type, "MemoryError", "{constructor}: {template}");
            assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));

            // Precision limits the copied operand even when the full buffer cannot fit twice.
            for precision in [0, 4] {
                let template = template.replace('%', &format!("%.{precision}"));
                assert_eq!(
                    child.feed_complete(&format!("{template} % a")),
                    MontyObject::bytes(vec![b'x'; precision]),
                    "{constructor}: {template}"
                );
            }
            child.shutdown();
        }
    }
}

#[test]
fn bytes_decoding_respects_memory_limits() {
    for constructor in ["bytes", "bytearray"] {
        for operation in ["a.decode()", "str(a, 'utf-8')", "a.decode('ascii')"] {
            assert_memory_error(
                &format!("a = {constructor}(16 * 1024 * 1024)\n{operation}"),
                BYTEARRAY_LIMIT,
            );
        }

        // The source and initial reservation fit together. Substituting invalid units
        // grows the result beyond the budget while the original buffer is still live.
        let mut child = ChildProc::with_memory_limit(4 * 1024 * 1024);
        child.feed_complete(&format!("a = {constructor}(b'\\xff') * 1_200_000"));
        for code in [
            "a.decode(errors='replace')",
            "str(a, 'ascii', 'backslashreplace')",
            "a.decode('utf-32-le', 'backslashreplace')",
            &format!("a = {constructor}(b'\\x00\\xdc') * 600_000\na.decode('utf-16-le', 'backslashreplace')"),
        ] {
            let (_, event) = child.feed(code);
            assert_eq!(expect_error(event).exc_type, "MemoryError", "{constructor}: {code}");
            assert_eq!(child.feed_complete("len(a)"), MontyObject::int(1_200_000));
        }
        child.shutdown();
    }
}

#[test]
fn bytearray_encoded_text_respects_memory_limits() {
    for (encoding, source_mib) in [
        ("utf-8", 16),
        ("ascii", 16),
        ("utf-16", 10),
        ("utf-16-le", 10),
        ("utf-16-be", 10),
        ("utf-32", 6),
        ("utf-32-le", 6),
        ("utf-32-be", 6),
    ] {
        for operation in [
            format!("bytearray(s, '{encoding}')"),
            format!("bytes(s, '{encoding}')"),
            format!("s.encode('{encoding}')"),
        ] {
            assert_memory_error(
                &format!("s = 'x' * ({source_mib} * 1024 * 1024)\n{operation}"),
                BYTEARRAY_LIMIT,
            );
        }
    }

    // These characters use two bytes in UTF-16 and three in UTF-8; budget the exact output.
    let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
    assert_eq!(
        child.feed_complete("s = '€' * (4 * 1024 * 1024)\nlen(bytearray(s, 'utf-16'))"),
        MontyObject::int(8 * 1024 * 1024 + 2),
    );
    child.shutdown();
}

#[test]
fn bytearray_join_releases_export_after_memory_error() {
    let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
    let (_, event) = child.feed("sep = bytearray(b',')\na = bytearray(16 * 1024 * 1024)\nsep.join([a])");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(
        child.feed_complete("sep.append(120)\nbytes(sep)"),
        MontyObject::bytes(b",x".to_vec())
    );
    child.shutdown();
}

#[test]
fn bytearray_growth_and_copies_preserve_the_session() {
    for operation in [
        "a.lower()",
        "a.upper()",
        "a.capitalize()",
        "a.title()",
        "a.swapcase()",
        "b = bytearray()\nb += a",
        "bytes(a)",
        "a.translate(None)",
        "a.append(0)",
        "a.insert(0, 0)",
        "a.split()",
        "a.split(b'!')",
        "a.rsplit(b'!')",
        "a.splitlines()",
        "a.partition(b'!')",
        "a.rpartition(b'!')",
        "a[:]",
        "a[::-1]",
        "a.ljust(0)",
        "a.rjust(0)",
        "a.center(0)",
        "a.zfill(0)",
        "a.strip()",
        "a.lstrip()",
        "a.rstrip()",
        "a.removeprefix(b'!')",
        "a.removesuffix(b'!')",
        "b''.join([a])",
        "bytearray().join([a])",
        "a",
        "[a, a]",
    ] {
        assert_memory_error(
            &format!("a = bytearray(16 * 1024 * 1024)\n{operation}"),
            BYTEARRAY_LIMIT,
        );
    }

    for code in [
        "import json\na = bytearray(b' ') * (16 * 1024 * 1024)\na[0] = 49\njson.loads(a)",
        "bytearray(b'x').ljust(16 * 1024 * 1024)",
        "padding = bytearray(8 * 1024 * 1024)\na = bytearray(9 * 1024 * 1024)\na[:2] = b'x!'\na.split(b'!')",
        "padding = bytearray(8 * 1024 * 1024)\na = bytearray(9 * 1024 * 1024)\na[:2] = b'x!'\na.partition(b'!')",
        "import itertools\nbytearray(itertools.chain(itertools.repeat(0, 16 * 1024 * 1024 + 1)))",
    ] {
        assert_memory_error(code, BYTEARRAY_LIMIT);
    }

    // Budget only the selected bytes, so a small slice of a large buffer still succeeds.
    let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
    assert_eq!(
        child.feed_complete("a = bytearray(16 * 1024 * 1024)\nlen(a[::8])"),
        MontyObject::int(2 * 1024 * 1024),
    );
    child.shutdown();
}

#[test]
fn bytearray_split_tables_respect_memory_limits() {
    for operation in [
        "a.split()",
        "a.split(b' ')",
        "a.rsplit(b' ', 2_000_000)",
        "a.splitlines()",
    ] {
        assert_memory_error(
            &format!("a = bytearray(b'x \\n') * (2 * 1024 * 1024)\n{operation}"),
            BYTEARRAY_LIMIT,
        );
    }
}

#[test]
fn bytearray_append_avoids_doubling_capacity() {
    // A one-byte suffix must reserve the logical result, not double the eight-MiB prefix.
    for code in [
        "padding = bytearray(7 * 1024 * 1024)\na = bytearray(8 * 1024 * 1024)\nlen(a + b'x')",
        "padding = bytearray(7 * 1024 * 1024)\na = bytearray(8 * 1024 * 1024)\na += b'x'\nlen(a)",
    ] {
        let mut child = ChildProc::with_memory_limit(BYTEARRAY_LIMIT);
        assert_eq!(
            child.feed_complete(code),
            MontyObject::int(8 * 1024 * 1024 + 1),
            "{code}"
        );
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
        child.shutdown();
    }
}

#[test]
fn lazy_import_names_respect_the_memory_limit() {
    let declaration = "exec('lazy from .suffix import value', {'__package__': pkg})";
    for code in [declaration, "sys.lazy_modules"] {
        let mut child = ChildProc::with_memory_limit(1_200_000);
        child.feed_complete("import sys\npkg = 'p' * 300_000");
        child.feed_complete(declaration);
        child.feed_complete("padding = 'p' * 120_000");
        let (_, event) = child.feed(code);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
        child.shutdown();
    }
}

#[test]
fn sys_modules_accounts_for_long_keys() {
    let mut child = ChildProc::with_memory_limit(2_000_000);
    let name = "m".repeat(100_000);
    let (_, event) = child.feed(&format!("import sys\nimport {name} as module"));
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected import, got {event:?}");
    };
    let (_, event) = child.resume_call(
        call.call_id,
        pb::ext_function_result::Kind::ModuleFile(pb::ModuleFile {
            path: "/proj/module.py".into(),
            source: String::new(),
        }),
    );
    expect_complete(event);
    assert_eq!(
        child.feed_complete("sys.modules[module.__name__] is module"),
        MontyObject::bool(true)
    );
    child.feed_complete("padding = 'p' * 1_375_000");
    let (_, event) = child.feed("len(sys.modules)");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    child.shutdown();
}

/// Known large results are rejected against allocator usage before they can
/// jump from below the soft limit past the hard ceiling. The reported figure is
/// what each result really costs, so it pins down that the refusal accounted for
/// the whole allocation rather than tripping on some smaller intermediate.
///
/// Every case here refuses at a one-shot preflight, whose size is deterministic.
/// A refusal that instead depends on where a fill loop's poll lands has no
/// stable figure to pin — test that as a property, as the `batched` case below
/// does.
#[test]
fn large_allocations_are_rejected_before_the_hard_limit() {
    // each case with the allocator usage it should be refused at
    let cases = [
        ("'x' * 10_000_000", 10_044_501),
        // Each formatter builder must fail softly before the worker reaches its hard ceiling.
        ("s = 'x' * 400_000\n'{0}{0}'.format(s)", 1_244_935),
        ("s = 'x' * 400_000\n'{0:>1000000}'.format(s)", 1_444_967),
        ("s = 'é' * 200_000\n'{0!a}'.format(s)", 1_244_972),
        // `%` formatting: padding, float digits, integer zero-extension and output growth.
        ("'%*d' % (2_000_000, 1)", 2_044_533),
        ("'%.*f' % (1_000_000, 1.0)", 1_173_572),
        // A `%` presentation copies its digits into a builder to add the suffix, refused there.
        ("f'{0.5:.700000%}'", 1_444_525),
        ("'%.*d' % (2_000_000, 1)", 2_044_537),
        ("s = 'x' * 400_000\n'%s%s' % (s, s)", 1_244_894),
        ("b'%*d' % (2_000_000, 1)", 2_052_755),
        ("s = b'x' * 400_000\nb'%s%s' % (s, s)", 1_253_085),
        ("b'x' * 10_000_000", 10_052_735),
        ("[None] * 1_000_000", 16_044_535),
        ("2 ** 10_000_000", 10_044_500),
        ("1 << 10_000_000", 1_294_501),
        // `int / int` scales one operand before dividing; both shift directions are
        // preflighted.
        ("x = 1 << 3_000_000\nx / (x - 1)", 1_544_870),
        ("x = 1 << 3_000_000\nx / (x >> 100)", 1_544_853),
        // `math.factorial`, `comb` and `perm` preflight their product's size.
        ("import math\nmath.factorial(2_000_000)", 10_549_606),
        // A binomial is bounded by `2**n`, so `comb` needs a larger `n` to trip the check.
        ("import math\nmath.comb(9_000_000, 4_500_000)", 2_299_748),
        ("import math\nmath.perm(4_000_000, 2_000_000)", 11_049_748),
        // `math.lcm` of two large coprime ints is a product, preflighted like `*`.
        ("import math\nx = 1 << 2_000_000\nmath.lcm(x + 1, x - 1)", 1_300_095),
        ("('a' * 1000).replace('a', 'b' * 2000)", 1_071_770),
        // Every `%Z` copies the zone name into a `StringBuilder`, refused at a
        // capacity doubling like the formatter cases above: fixed-size pushes
        // make that step deterministic. Formatting borrows the receiver's zone name.
        (
            "from datetime import datetime, timezone, timedelta\ntz = timezone(timedelta(0), 'n' * 100_000)\ndatetime(2024, 1, 1, tzinfo=tz).strftime('%Z' * 5_000)",
            1_157_497,
        ),
        // Bulk container clones: `+=` preflights the temp clone plus the target
        // growth, `+` preflights each side's clone.
        ("x = [None] * 40_000\nx += x", 1_964_739),
        ("t = (None,) * 40_000\nt + t", 1_324_867),
        ("x = [None] * 40_000\nx.copy()", 1_324_869),
        // Tuple elements take the index-sort path.
        ("x = [()] * 45_000\nx.sort()", 1_124_869),
        // Container repr preflights output growth.
        ("x = [None] * 50_000\nlen(repr(x))", 1_107_067),
        (
            "s = 'x' * 200\nd = dict.fromkeys(range(5_000), s)\nlen(repr(d))",
            1_286_766,
        ),
        // The mapping copy reserves 4,000 entries instead of retaining the
        // 4,096-entry buffer from incremental insertion, lowering repr's baseline.
        (
            "from collections import Counter\ns = 'x' * 200\nc = Counter({(i, s): 1 for i in range(4_000)})\nlen(repr(c))",
            1_059_369,
        ),
        (
            "import functools\ns = 'x' * 200\np = functools.partial(print, *([s] * 5_000))\nlen(repr(p))",
            1_134_053,
        ),
        (
            "import functools\ns = 'x' * 400\np = functools.partial(print, **{f'k{i}': s for i in range(2_500)})\nlen(repr(p))",
            1_098_680,
        ),
        ("s = 'x' * 200\ng = list[(s,) * 5_000]\nlen(repr(g))", 1_813_070),
        // The suspendable tuple constructor retains its compiled helper in the session.
        (
            "import typing\ns = 'x' * 600\nu = typing.Union[tuple(list[i, s] for i in range(2_000))]\nlen(repr(u))",
            1_109_803,
        ),
        // `dict | dict` snapshots the left pairs and builds the merged dict
        // while that snapshot is live, so both are preflighted together.
        ("d = dict.fromkeys(range(12_000))\nd | {}", 1_807_730),
        // The right operand is snapshotted inside the same call, so that copy is
        // preflighted too. Only the copy: see the overlap test below.
        ("d = dict.fromkeys(range(12_000))\n{} | d", 1_231_730),
        // A partial re-clones its bound arguments on every call, so that clone
        // is preflighted like any other bulk container copy.
        (
            "import functools\ndef f(*a):\n    return 0\np = functools.partial(f, *range(20_000))\njunk = [None] * 40_000\np()",
            1_329_354,
        ),
        // Reading `p.args` / `p.keywords` rebuilds them in full, so both are
        // preflighted like any other bulk container copy.
        (
            "import functools\ndef f(*a):\n    return 0\np = functools.partial(f, *range(20_000))\njunk = [0] * 40_000\np.args",
            1_329_498,
        ),
        (
            "import functools\ndef f(**k):\n    return 0\np = functools.partial(f, **{str(i): i for i in range(6_000)})\njunk = [0] * 30_000\np.keywords",
            1_105_672,
        ),
        // A `typing` alias copies its subscript into its `__args__`.
        ("from typing import Tuple\nTuple[(None,) * 40_000]", 1_328_439),
        // `Literal` copies its values to deduplicate them, `Callable` its
        // parameter list; both copies are preflighted.
        ("from typing import Literal\nLiteral[(None,) * 40_000]", 1_328_451),
        ("from typing import Callable\nCallable[[None] * 40_000, int]", 1_328_489),
        // `__metadata__` copies an `Annotated` alias's metadata, preflighted too.
        (
            "from typing import Annotated\nmeta = (None,) * 12_000\na = Annotated[(int,) + meta]\njunk = [None] * 30_000\na.__metadata__",
            1_175_222,
        ),
        // Flattening a nested `Annotated` copies both aliases' arguments into
        // one buffer, preflighted as a whole.
        (
            "from typing import Annotated\nmeta = (None,) * 12_000\ninner = Annotated[(int,) + meta]\nAnnotated[(inner,) + meta]",
            1_411_475,
        ),
        // Comparing or hashing a `Literal` copies its values again, so an alias
        // that fits is refused when the copy would not.
        (
            "from typing import Literal\nL = Literal[tuple(range(10_000))]\njunk = [None] * 40_000\nL == L",
            1_111_133,
        ),
        (
            "from typing import Literal\nL = Literal[tuple(range(10_000))]\njunk = [None] * 40_000\nhash(L)",
            1_111_134,
        ),
        // `deque.extend` preflights exact-hint iterators up front.
        (
            "from collections import deque\nd = deque()\nd.extend(range(1_000_000))",
            16_046_344,
        ),
        // `re.finditer` preflights the matches it builds from its scanned spans as a whole.
        ("import re\nre.finditer('ab', 'ab ' * 10_000)", 2_719_319),
        ("import re\nre.finditer('(a)(b)', 'ab ' * 10_000)", 3_598_285),
        // A callable `re.sub` preflights its match objects and its copy of the subject together.
        (
            "import re\ns = 'a' * 1_500 + 'b' * 400_000\nre.sub('a', lambda m: '', s)",
            1_415_400,
        ),
        // Splits check the result list's growth directly.
        ("('ab,' * 100_000).split(',')", 1_393_248),
        ("('ab,' * 100_000).rsplit(',')", 1_393_249),
        ("(b'ab ' * 100_000).split()", 1_053_920),
        ("(b'ab,' * 100_000).rsplit(b',')", 1_053_920),
        // Empty lines allocate no heap entry, so only the line buffer's growth check sees them.
        ("('\\n' * 200_000).splitlines()", 1_292_858),
        // `str.translate` grows its output through a builder on lookup misses too, not only for mapped values.
        (
            "s = 'a' + 'b' * 240_000\nlen(s.translate({97: 'x' * 240_000}))",
            1_245_188,
        ),
        // The JSON encoder preflights each doubling of its output buffer.
        ("import json\njson.dumps(['x' * 1000] * 2000)", 1_106_404),
        // A validated JSON array is far larger than its text: the output list
        // preflights each doubling like `List.append`.
        (
            "from pydantic import TypeAdapter\nTypeAdapter(list[int]).validate_json('[' + '1,' * 150_000 + '1]')",
            1_172_300,
        ),
        // `randbytes` charges its word buffer and the byte buffer it fills.
        ("import random\nrandom.seed(0)\nrandom.randbytes(600_000)", 1_250_629),
        // A `range` population can be as long as `i64::MAX` while costing nothing,
        // so `sample` must saturate its size arithmetic and refuse the pick buffer.
        (
            "import random\nrandom.seed(0)\nrandom.sample(range(2**63 - 1), 2**63 - 1)",
            u64::MAX,
        ),
        // `multimode` of distinct data returns every value, so its result is preflighted; `junk` puts
        // that result past the limit while the counter and its pairs still fit.
        (
            "import statistics\njunk = [None] * 12_000\nstatistics.multimode(range(8_000))",
            1_098_102,
        ),
        // An io stream's buffer is preflighted at each doubling, including through `print(file=)`.
        (
            "import _io\ns = 'x' * 300_000\nb = _io.StringIO()\nfor _ in range(3):\n    b.write(s)",
            1_246_590,
        ),
        (
            "import _io\ns = 'x' * 300_000\nb = _io.StringIO()\nfor _ in range(3):\n    print(s, file=b)",
            1_246_742,
        ),
        (
            "import _io\ns = b'x' * 300_000\nb = _io.BytesIO()\nfor _ in range(3):\n    b.write(s)",
            1_254_799,
        ),
        // `readlines` grows its list under the same checks as `splitlines`.
        ("import _io\n_io.StringIO('\\n' * 100_000).readlines()", 1_194_779),
        ("import _io\n_io.BytesIO(b'\\n' * 100_000).readlines()", 1_065_226),
        // A write past the end of an io stream pads the gap, which is preflighted.
        (
            "import _io\ns = _io.StringIO()\ns.seek(10_000_000)\ns.write('x')",
            10_046_477,
        ),
        (
            "import _io\nb = _io.BytesIO()\nb.seek(10_000_000)\nb.write(b'x')",
            10_054_686,
        ),
        // Copying a stream's buffer out is preflighted: the copy can match the whole budget.
        (
            "import _io\nb = _io.BytesIO()\nb.seek(600_000)\nb.write(b'x')\nb.getvalue()",
            1_254_769,
        ),
        (
            "import _io\nb = _io.BytesIO()\nb.seek(600_000)\nb.write(b'x')\nb.seek(0)\nb.read()",
            1_255_908,
        ),
        (
            "import _io, copy\nb = _io.BytesIO()\nb.seek(600_000)\nb.write(b'x')\ncopy.copy(b)",
            1_255_491,
        ),
        (
            "import _io\ns = _io.StringIO()\ns.seek(600_000)\ns.write('x')\ns.getvalue()",
            1_246_560,
        ),
        (
            "import _io\ns = _io.StringIO()\ns.seek(600_000)\ns.write('x')\ns.seek(0)\ns.readline()",
            1_247_711,
        ),
        // `newline='\r\n'` can double the text it translates, so the copy and its translation are preflighted.
        (
            "import _io\nt = '\\n' * 400_000\n_io.StringIO(newline='\\r\\n').write(t)",
            1_646_558,
        ),
        // `itertools.batched` preflights one batch, capped at `n`.
        (
            "import itertools\nnext(itertools.batched(range(1_000_000), 1_000_000))",
            16_047_128,
        ),
        // The two combinatoric iterators whose width is not bounded by their
        // pool preflight that width: `r` repeats of a one-item pool, and
        // `repeat` copies of the argument list.
        (
            "import itertools\nnext(itertools.combinations_with_replacement('a', 1_000_000))",
            24_047_199,
        ),
        (
            "import itertools\nnext(itertools.product('ab', repeat=1_000_000))",
            24_047_261,
        ),
        // A SHAKE digest preflights its output; `hexdigest` also counts the raw
        // digest it keeps live while encoding, so a length whose hex alone
        // would fit is still refused.
        ("import hashlib\nhashlib.shake_128().digest(2_000_000)", 2_049_380),
        ("import hashlib\nhashlib.shake_128().hexdigest(400_000)", 1_249_381),
        // A csv record copies its fields' text into the line, refused at a capacity
        // doubling like the formatter cases above.
        (
            "import csv\nclass S:\n    def write(self, t):\n        pass\ns = 'x' * 400_000\ncsv.writer(S()).writerow([s, s])",
            1_252_826,
        ),
        // A `DictReader` row's dict is sized from `fieldnames` up front, preflighted like a
        // dict copy.
        (
            "import csv\nnames = list(range(30_000))\nnext(csv.DictReader(['x'], fieldnames=names))",
            1_969_315,
        ),
        // A list `fieldnames` is copied per row, and the keys of a row dict are copied for
        // the `extrasaction='raise'` check: both bulk copies are preflighted.
        (
            "import csv\nclass S:\n    def write(self, t):\n        pass\nnames = [None] * 40_000\ncsv.DictWriter(S(), names).writerow({})",
            1_332_863,
        ),
        // Reserve the wide row up front so it fits and the key copy is what fails.
        (
            "import csv\nclass S:\n    def write(self, t):\n        pass\nrow = dict.fromkeys(range(13_000))\ncsv.DictWriter(S(), []).writerow(row)",
            1_063_956,
        ),
        // A key can return an existing repr; copying repeated reprs into the error
        // message must still respect the budget.
        (
            "import csv\nclass S:\n    def write(self, t):\n        pass\ntext = 'x' * 400_000\nclass Key:\n    def __repr__(self):\n        return text\nrow = {Key(): None, Key(): None}\ncsv.DictWriter(S(), []).writerow(row)",
            1_256_846,
        ),
        // `decimal` preflights results whose size scales with an exponent or the
        // precision: an integer conversion, `f` formatting, and division, `sqrt`,
        // `quantize` and the largest finite value (`next_minus` from infinity) under
        // a large `prec`.
        ("import decimal\nint(decimal.Decimal('1e3000000'))", 3_048_794),
        ("import decimal\nf'{decimal.Decimal(\"1e3000000\"):f}'", 3_049_714),
        (
            "import decimal\ndecimal.getcontext().prec = 3_000_000\ndecimal.Decimal(1) / 3",
            3_049_086,
        ),
        (
            "import decimal\ndecimal.getcontext().prec = 3_000_000\ndecimal.Decimal(2).sqrt()",
            6_049_121,
        ),
        (
            "import decimal\ndecimal.getcontext().prec = 3_000_000\ndecimal.Decimal(1).quantize(decimal.Decimal('1e-2500000'))",
            2_549_221,
        ),
        (
            "import decimal\ndecimal.getcontext().prec = 3_000_000\ndecimal.Decimal('Infinity').next_minus()",
            3_049_186,
        ),
        // `numpy`: every element buffer, including temporaries, is preflighted through the tracker.
        ("import numpy as np\nnp.zeros(1_000_000)", 8_066_512),
        ("import numpy as np\nnp.arange(1_000_000)", 8_066_513),
        ("import numpy as np\nnp.linspace(0, 1, 1_000_000)", 8_066_529),
        ("import numpy as np\na = np.zeros(80_000)\na + a", 1_346_647),
        ("import numpy as np\na = np.arange(60_000)\na + 0.5", 1_506_650),
        ("import numpy as np\na = np.zeros(80_000)\na[a == 0]", 1_427_067),
        ("import numpy as np\na = np.zeros(120_000)\na[::2] + 1", 1_507_101),
        ("import numpy as np\na = np.zeros(80_000)\na.copy()", 1_346_650),
        ("import numpy as np\na = np.zeros(80_000)\nnp.sqrt(a)", 1_346_948),
        ("import numpy as np\na = np.zeros(80_000)\na.astype(int)", 1_346_975),
        ("import numpy as np\na = np.zeros(80_000)\na += a", 1_346_680),
        ("import numpy as np\na = np.zeros(100_000)\na.tolist()", 2_466_661),
        ("import numpy as np\nx = [0.5] * 40_000\nnp.array(x)", 1_099_819),
        // An overlapping assignment copies its source, and an in-place operator with no in-place loop
        // builds a temporary.
        ("import numpy as np\na = np.zeros(100_000)\na[1:] = a[:-1]", 1_667_097),
        (
            "import numpy as np\na = np.zeros(100_000)\nv = a[:]\nv **= 3",
            1_667_115,
        ),
        (
            "import numpy as np\na = np.zeros(55_000)\na[:] = np.arange(55_000)[::-1]",
            1_387_256,
        ),
        // Joining, index arrays, sorting and the reductions that build temporaries.
        (
            "import numpy as np\na = np.zeros(60_000)\nnp.concatenate([a, a])",
            1_508_376,
        ),
        (
            "import numpy as np\na = np.zeros(60_000)\na[np.arange(60_000)]",
            1_507_086,
        ),
        (
            "import numpy as np\na = np.zeros(60_000)\na[np.arange(60_000)] = a",
            1_507_090,
        ),
        (
            "import numpy as np\na = np.zeros(60_000)\nnp.where(a == 0, a, 1.0)",
            1_087_138,
        ),
        ("import numpy as np\na = np.zeros(80_000)\nnp.sort(a)", 1_346_948),
        ("import numpy as np\na = np.zeros(80_000)\na.argsort()", 1_986_661),
        ("import numpy as np\na = np.zeros(80_000)\na.cumsum()", 1_346_650),
        ("import numpy as np\na = np.zeros(80_000)\na.std()", 1_346_650),
        ("import numpy as np\na = np.ones(100_000)\na.nonzero()", 1_766_661),
        ("import numpy as np\nnp.eye(400)", 1_346_496),
        // Random draws, and the order a shuffle builds beside its copy.
        (
            "import numpy as np\nnp.random.seed(0)\nnp.random.rand(200_000)",
            1_669_342,
        ),
        (
            "import numpy as np\nnp.random.seed(0)\nnp.random.permutation(100_000)",
            1_669_357,
        ),
        (
            "import numpy as np\na = np.zeros(60_000)\nnp.random.seed(0)\nnp.random.shuffle(a)",
            1_509_496,
        ),
        ("import numpy as np\nnp.repeat(np.zeros(50_000), 4)", 2_066_947),
        ("import numpy as np\nnp.tile(np.zeros(50_000), 4)", 2_066_961),
        ("import numpy as np\nnp.pad(np.zeros(100_000), 50_000)", 2_466_990),
        ("import numpy as np\na = np.zeros((300, 300))\na @ a", 1_506_979),
        (
            "import numpy as np\nnp.meshgrid(np.zeros(400), np.zeros(400))",
            1_357_502,
        ),
        ("import numpy as np\nnp.outer(np.zeros(400), np.zeros(400))", 1_359_883),
        (
            "import numpy as np\nnp.unique(np.zeros(60_000), return_inverse=True)",
            2_946_981,
        ),
        (
            "import numpy as np\nnp.convolve(np.zeros(40_000), np.zeros(40_000))",
            1_347_092,
        ),
        ("import numpy as np\nnp.bincount([500_000])", 4_066_611),
        (
            "import numpy as np\nnp.histogram(np.zeros(10), bins=500_000)",
            4_067_053,
        ),
        ("import numpy as np\nnp.diag(np.zeros(500))", 2_070_643),
        ("import numpy as np\nnp.cumsum(np.zeros((300, 300)), axis=0)", 1_506_996),
        // A reduction over several axes and a sort along one copy the array; index arrays in a tuple
        // list their positions.
        ("import numpy as np\nnp.zeros((40, 40, 40)).sum(axis=(0, 2))", 1_090_932),
        ("import numpy as np\nnp.sort(np.zeros((300, 300)), axis=0)", 1_506_986),
        (
            "import numpy as np\na = np.zeros((300, 300))\na[:, np.arange(300)]",
            1_514_346,
        ),
        (
            "import numpy as np\ni = np.zeros(70_000, dtype=int)\nnp.zeros((10, 10))[i, i]",
            1_188_021,
        ),
        (
            "import numpy as np\ni = np.zeros(70_000, dtype=int)\nnp.zeros((10, 10))[i, i] = 1.0",
            1_188_035,
        ),
    ];

    // A large dataclass exercises repeated growth of the repr buffer.
    let fields = (0..200)
        .map(|i| format!("    f{i}: object\n"))
        .collect::<Vec<_>>()
        .concat();
    let dataclass = format!(
        "from dataclasses import dataclass\ns = 'x' * 6_000\n@dataclass\nclass C:\n{fields}c = C(*([s] * 200))\nlen(repr(c))"
    );
    let cases = cases.map(|(code, expected)| (code.to_owned(), expected));
    for (code, expected) in cases.into_iter().chain([(dataclass, 1_250_823)]) {
        let code = code.as_str();
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(1024 * 1024));
        let (_, event) = child.feed(code);
        let error = expect_error(event);
        assert_eq!(error.exc_type, "MemoryError", "{code}");
        let message = error.message.expect("MemoryError should have a message");
        assert_reported_usage(&message, expected, code);
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
        child.shutdown();
    }

    for (code, max_memory) in [
        // The first comparison retains memory. The ensuing merge compares only native values,
        // so the VM cannot see the temporary scratch allocation at a bytecode checkpoint.
        (
            r"class Allocate:
    def __eq__(self, other):
        global retained
        if retained is None:
            retained = b'x' * 280_000
        return True

retained = None
low = (0, None)
x = [(2, None)] * 40_000
x[0] = (1, Allocate())
x[1] = (1, None)
for i in range(20_000, 40_000):
    x[i] = low
x.sort()",
            1_365_000,
        ),
        ("(0).to_bytes(64 * 1024 * 1024)", 24 * 1024 * 1024),
        ("s = 'x' * (16 * 1024 * 1024)\n'%s' % s", 24 * 1024 * 1024),
        ("s = b'x' * (16 * 1024 * 1024)\nb'%s' % s", 24 * 1024 * 1024),
        ("a = [None] * 1_000_000\na *= 2", 24 * 1024 * 1024),
        ("a = [None] * 1_000_000\na += range(1_000_000)", 24 * 1024 * 1024),
        (
            "from collections import deque\nd = deque([None] * 500_000)\nd *= 4",
            24 * 1024 * 1024,
        ),
        // A few large repr writes can hit the ceiling before the container polls.
        (
            "s = 'x' * (8 * 1024 * 1024)\nclass C:\n    def __repr__(self):\n        return s\nrepr([C(), C(), C()])",
            24 * 1024 * 1024,
        ),
        (
            "from dataclasses import dataclass\ns = 'x' * (8 * 1024 * 1024)\nclass C:\n    def __repr__(self):\n        return s\n@dataclass\nclass D:\n    a: object\n    b: object\n    c: object\nD(C(), C(), C()).__repr__()",
            24 * 1024 * 1024,
        ),
        (
            "from annotationlib import ForwardRef, Format\ns = 'x' * (8 * 1024 * 1024)\nclass C:\n    def __repr__(self):\n        return s\nForwardRef('Missing(a, a, a)').evaluate(globals={'a': C()}, format=Format.FORWARDREF)",
            24 * 1024 * 1024,
        ),
        (
            "from annotationlib import get_annotations, Format\ns = 'x' * (8 * 1024 * 1024)\nclass C:\n    def __repr__(self):\n        return s\nclass D:\n    pass\nD.__annotations__ = {'x': [C(), C(), C()]}\nget_annotations(D, format=Format.STRING)",
            24 * 1024 * 1024,
        ),
        ("s = 'x' * (8 * 1024 * 1024)\n''.join([s, s, s])", 24 * 1024 * 1024),
        ("s = b'x' * (8 * 1024 * 1024)\nb''.join([s, s, s])", 24 * 1024 * 1024),
        ("(b'x' * (8 * 1024 * 1024)).hex()", 24 * 1024 * 1024),
        (
            "from os.path import join\ns = 'x' * (8 * 1024 * 1024)\njoin(s, s, s)",
            24 * 1024 * 1024,
        ),
        (
            "import csv\nclass S:\n    def write(self, t):\n        pass\ns = '\"' * (10 * 1024 * 1024)\ncsv.writer(S()).writerow([s])",
            24 * 1024 * 1024,
        ),
        (
            "s = b'x' * (8 * 1024 * 1024)\nb'aaa'.replace(b'a', s)",
            24 * 1024 * 1024,
        ),
        // The formatted record fits, but the copy passed to write() does not.
        (
            "import csv\nclass S:\n    def write(self, t):\n        pass\ns = 'x' * (1024 * 1024)\ncsv.writer(S()).writerows([[s] * 12])",
            24 * 1024 * 1024,
        ),
        (
            "import csv\nclass S:\n    def write(self, t):\n        pass\ns = 'x' * (1024 * 1024)\nnames = list(range(12))\ncsv.DictWriter(S(), names).writerows([dict.fromkeys(names, s)])",
            24 * 1024 * 1024,
        ),
        // The extra-field diagnostic fits on its own, but not alongside a second copy.
        (
            "import csv\nclass S:\n    def write(self, t):\n        pass\ns = 'x' * (1024 * 1024)\nclass Key:\n    def __repr__(self):\n        return s\ncsv.DictWriter(S(), []).writerow({Key(): None for _ in range(12)})",
            24 * 1024 * 1024,
        ),
        // JSON escaping, even for a single scalar or key, can amplify the input.
        ("import json\njson.dumps('\\0' * (6 * 1024 * 1024))", 24 * 1024 * 1024),
        (
            "import json\njson.dumps({'\\0' * (6 * 1024 * 1024): 1})",
            24 * 1024 * 1024,
        ),
        // Indentation writes also grow the output independently of its values.
        (
            "import json\njson.dumps([[[1]]], indent=6 * 1024 * 1024)",
            24 * 1024 * 1024,
        ),
        // The line buffer's next doubling would land past the hard headroom.
        ("('\\n' * 2_000_000).splitlines()", 24 * 1024 * 1024),
        ("(b'\\n' * 2_000_000).splitlines()", 24 * 1024 * 1024),
        // A split piece can exceed the budget even when the list buffer fits.
        ("s = 'x' * (16 * 1024 * 1024)\ns.split(',')", 24 * 1024 * 1024),
        ("s = b'x' * (16 * 1024 * 1024)\ns.rsplit(b',')", 24 * 1024 * 1024),
        // A single tab can require many chunks of output.
        ("b'\\t'.expandtabs(100_000_000)", 24 * 1024 * 1024),
        // Case methods and `re.escape` check their result before building it; a non-ASCII mapping that
        // outgrows its input (`'ΐ'.upper()` is 6 bytes from 2) is checked as it grows.
        ("s = 'x' * (16 * 1024 * 1024)\ns.lower()", 24 * 1024 * 1024),
        ("s = 'x' * (16 * 1024 * 1024)\ns.title()", 24 * 1024 * 1024),
        ("s = 'é' * (8 * 1024 * 1024)\ns.upper()", 24 * 1024 * 1024),
        ("s = 'ΐ' * (4 * 1024 * 1024)\ns.upper()", 24 * 1024 * 1024),
        ("import re\nre.escape(' ' * (10 * 1024 * 1024))", 24 * 1024 * 1024),
        ("import re\nre.escape(b'#' * (9 * 1024 * 1024))", 24 * 1024 * 1024),
        // The pattern copy and the tokenizer are checked separately.
        (
            "import re\np = b'x' * (15 * 1024 * 1024)\nre.compile(p)",
            24 * 1024 * 1024,
        ),
        (
            "import re\np = b'x' * (7 * 1024 * 1024)\nre.compile(p)",
            24 * 1024 * 1024,
        ),
        // The named-group table's next rehash needs both bucket arrays live at once.
        (
            "import re\np = ''.join([f'(?P<g{i}>)' for i in range(114_689)])\nre.compile(p)",
            24 * 1024 * 1024,
        ),
        // Empty alternatives fit in the translated source but expand into an engine AST.
        (
            "import re\np = b'|' * (2 * 1024 * 1024)\nre.compile(p)",
            24 * 1024 * 1024,
        ),
        // The class members fit but escaping each high byte outgrows the remaining budget.
        (
            "import re\np = b'[' + b'\\xff' * (1024 * 1024) + b']'\nre.compile(p)",
            24 * 1024 * 1024,
        ),
        // A long replacement name can exhaust the budget while scanning or formatting the error.
        (
            "import re\nr = rb'\\g<' + b'\\xff' * (4 * 1024 * 1024)\nre.sub(b'x', r, b'x')",
            24 * 1024 * 1024,
        ),
        (
            "import re\nr = rb'\\g<' + b'\\xff' * (2 * 1024 * 1024) + b'>'\nre.sub(b'x', r, b'x')",
            24 * 1024 * 1024,
        ),
        (
            "import re\nre.sub(b'(.*)', rb'\\1' * 8, b'x' * (6 * 1024 * 1024))",
            24 * 1024 * 1024,
        ),
        // Overlapping groups copy the same input bytes once per capture.
        (
            "import re\nre.findall(b'((.*))', b'x' * (10 * 1024 * 1024))",
            24 * 1024 * 1024,
        ),
        (
            "import re\nre.split(b'((.*))', b'x' * (10 * 1024 * 1024))",
            24 * 1024 * 1024,
        ),
        // The match fits, but materializing a capture would copy too much of the subject.
        (
            "import re\nm = re.match(b'.*x', b'xy' * (13 * 512 * 1024))\nm.group()",
            24 * 1024 * 1024,
        ),
        (
            "import re\nm = re.match('.*x', 'xy' * (13 * 512 * 1024))\nm[0]",
            24 * 1024 * 1024,
        ),
        (
            "import re\nm = re.fullmatch(b'(x{16})(.*)', b'x' * (13 * 1024 * 1024))\nm.groups()",
            24 * 1024 * 1024,
        ),
        (
            "import re\nm = re.fullmatch(b'(?P<small>x{16})(?P<large>.*)', b'x' * (13 * 1024 * 1024))\nm.groupdict()",
            24 * 1024 * 1024,
        ),
        (
            "('Ā' * (2 * 1024 * 1024)).encode('latin-1', 'namereplace')",
            24 * 1024 * 1024,
        ),
        // Both single-byte encoders copy all-ASCII input while it is still live.
        ("s = 'x' * (15 * 1024 * 1024)\ns.encode('ascii')", 24 * 1024 * 1024),
        ("s = 'x' * (15 * 1024 * 1024)\ns.encode('latin-1')", 24 * 1024 * 1024),
        // Latin-1 can double the size of the input when decoded to UTF-8.
        (
            "src = b'\\xff' * (11 * 1024 * 1024)\nsrc.decode('latin-1')",
            24 * 1024 * 1024,
        ),
        (
            "src = b'\\xff' * (11 * 1024 * 1024)\nstr(src, 'latin-1')",
            24 * 1024 * 1024,
        ),
        // Each line error materializes the shared Literal expectation in its message and context.
        (
            "from pydantic import TypeAdapter\nfrom typing import Literal\nexpected = 'x' * (512 * 1024)\nTypeAdapter(list[Literal[expected]]).validate_python([None] * 128)",
            24 * 1024 * 1024,
        ),
        // A union member label also needs a separate copy in every stored error location.
        (
            "from pydantic import TypeAdapter\nfrom typing import Literal\nexpected = 'x' * (512 * 1024)\nTypeAdapter(list[list[Literal[expected]] | int]).validate_python([None] * 128)",
            24 * 1024 * 1024,
        ),
        // The input and pending steps fit; materializing the integer-only location does not.
        (
            "from pydantic import ValidationError\nloc = [0] * 1_000_000\ntry:\n    ValidationError.from_exception_data('T', [{'type': 'missing', 'loc': loc}])\nexcept ValidationError:\n    pass",
            55 * 1024 * 1024,
        ),
        // Location parsing copies text before the final error is built.
        (
            "from pydantic import ValidationError\nkey = 'x' * (11 * 1024 * 1024)\nValidationError.from_exception_data('T', [{'type': 'missing', 'loc': [key]}])",
            17 * 1024 * 1024,
        ),
        (
            "from pydantic import ValidationError\nkey = 'x' * (16 * 1024)\nValidationError.from_exception_data('T', [{'type': 'missing', 'loc': [key] * 2048}])",
            17 * 1024 * 1024,
        ),
        (
            r"from pydantic import ValidationError
key = 'x' * (16 * 1024)

class Key:
    def __repr__(self):
        return key

ValidationError.from_exception_data('T', [{'type': 'missing', 'loc': [Key()] * 2048}])",
            17 * 1024 * 1024,
        ),
        // Async cases carry storage the guest never sees: the wait input list,
        // one wait slot per input, fanned-out exception copies and timer
        // storage. Their payload is sized against their own budget so the
        // preflight is what refuses, not the allocator's hard ceiling.
        (
            r"import asyncio

async def immediate():
    return 1

async def main():
    tasks = [asyncio.create_task(immediate()) for _ in range(10_000)]
    await asyncio.wait(tasks, timeout=0)

asyncio.run(main())",
            9 * 1024 * 1024,
        ),
        (
            r"import asyncio

async def coro():
    return 1

async def main():
    await asyncio.create_task(coro(), name='x' * (24 * 1024 * 1024))

asyncio.run(main())",
            32 * 1024 * 1024,
        ),
        (
            r"import asyncio

async def coro():
    return 1

async def main():
    task = asyncio.create_task(coro(), name='x' * (12 * 1024 * 1024))
    junk = 'y' * (2 * 1024 * 1024)
    return task.get_name()

asyncio.run(main())",
            26 * 1024 * 1024,
        ),
        (
            r"import asyncio

async def fail():
    raise ValueError('x' * (12 * 1024 * 1024))

async def main():
    task = asyncio.create_task(fail())
    try:
        await task
    except ValueError:
        pass
    junk = 'y' * (32 * 1024 * 1024)
    task.exception()
    return 1

asyncio.run(main())",
            64 * 1024 * 1024,
        ),
        (
            r"import asyncio

async def main():
    done = asyncio.create_task(asyncio.sleep(0))
    await done
    await asyncio.wait([done], return_when='x' * (24 * 1024 * 1024))

asyncio.run(main())",
            32 * 1024 * 1024,
        ),
        // A terminal error while committing `wait(...)` cannot be cached on the
        // task `create_task` would return; it must abort the feed.
        (
            r"import asyncio

class Alloc:
    def __eq__(self, other):
        'x' * 2_000_000
        return False

async def f():
    return 1

async def main():
    t = asyncio.create_task(f())
    w = asyncio.wait([t], return_when=Alloc())
    asyncio.create_task(w)
    return 'continued'

asyncio.run(main())",
            1024 * 1024,
        ),
    ] {
        assert_memory_error(code, max_memory);
    }

    // A failed task fans its exception out to every waiter in one batch, so the
    // copies must be preflighted together. This case needs a host error to take
    // that path: a sandbox `raise` hands the failure to one waiter at a time, so
    // the copies are never live together.
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(8 * 1024 * 1024));
    let code = r"import asyncio

async def waiter(task):
    try:
        await task
    except ValueError:
        pass

async def main():
    task = asyncio.create_task(external())
    waiters = [asyncio.create_task(waiter(task)) for _ in range(1_000)]
    await asyncio.gather(*waiters)

asyncio.run(main())";
    let (_, event) = child.feed(code);
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected external FunctionCall, got {event:?}");
    };
    let call_id = call.call_id;
    let (_, event) = child.resume_future(call_id);
    let pb::worker_event::Kind::ResolveFutures(state) = event else {
        panic!("expected ResolveFutures, got {event:?}");
    };
    assert!(state.pending_call_ids.contains(&call_id));
    let exc = MontyException::new(ExcType::ValueError, Some("x".repeat(500_000)));
    let (_, event) = child.resume_futures_one(call_id, ExtFunctionResult::Error(exc));
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();

    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
    assert_eq!(
        child.feed_complete("a = [None] * 1_000_000\nalias = a\na += [None]\nlen(alias)"),
        MontyObject::int(1_000_001),
    );
    child.shutdown();

    // A result `finditer` preflights as fitting must build within that estimate: a
    // named group's table once took 4 slots per match, killing the worker here.
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024 + 256 * 1024));
    assert_eq!(
        child.feed_complete("import re\nlen(re.finditer('(?P<x>)', 'a' * 60_000))"),
        MontyObject::int(60_001),
    );
    child.shutdown();
}

/// Building overlapping captures and accessing a whole-subject capture do not copy the subject.
#[test]
fn regex_matches_store_spans_without_copying_the_subject() {
    const LEN: i64 = 13 * 1024 * 1024;
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
    child.feed_complete(&format!("import re\ns = b'x' * {LEN}"));
    assert_eq!(
        child.feed_complete("re.fullmatch(b'((((.*))))', s).group(4) is s"),
        MontyObject::bool(true),
    );
    assert_eq!(
        child.feed_complete("re.finditer(b'((.+))', s)[0].end(2)"),
        MontyObject::int(LEN),
    );
    child.shutdown();
}

/// A named replacement needs a temporary capture-name index; a numbered one does not.
#[test]
fn regex_replacement_budgets_capture_names() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
    child.feed_complete("import re\np = re.compile(''.join([f'(?P<g{i}>)' for i in range(8192)]))");
    let named = r"p.sub(r'\g<g0>', 'untouched', -1)";
    assert_eq!(child.feed_complete(named), MontyObject::string("untouched"));

    child.feed_complete("pad = bytes(23_000_000)");
    let numbered = r"p.sub(r'\g<1>', 'untouched', -1)";
    assert_eq!(child.feed_complete(numbered), MontyObject::string("untouched"));
    let (_, event) = child.feed(named);
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Reading annotations preflights a copy of the populated class namespace.
#[test]
fn class_annotations_preflight_namespace_copy() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    child.feed_complete("class C:\n    x: int\nfor i in range(8_000):\n    setattr(C, str(i), i)");
    let code = "C.__annotations__";
    let (_, event) = child.feed(code);
    let error = expect_error(event);
    assert_eq!(error.exc_type, "MemoryError");
    assert_reported_usage(&error.message.unwrap(), 1_246_602, code);
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// The input plus the Latin-1 output fits; reserving the input's UTF-8 size would fail.
#[test]
fn latin1_encoding_reserves_one_byte_per_character() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
    assert_eq!(
        child.feed_complete("len(('é' * (7 * 1024 * 1024)).encode('latin-1'))"),
        MontyObject::int(7 * 1024 * 1024),
    );
    child.shutdown();
}

/// The mostly ASCII input and its decoded UTF-8 fit, but a 2x reservation would not.
#[test]
fn latin1_decoding_reserves_one_extra_byte_per_non_ascii_character() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
    child.feed_complete("src = b'abcdefg\\xff' * (1280 * 1024)");
    for code in ["len(src.decode('latin-1'))", "len(str(src, 'latin-1'))"] {
        assert_eq!(child.feed_complete(code), MontyObject::int(10 * 1024 * 1024));
    }
    child.shutdown();
}

/// `DictWriter.writerows()` on a file keeps one list per row until its single
/// write, so wide `fieldnames` over many sparse dicts amplify the input: each
/// row's list is preflighted against the usage so far.
#[test]
fn dict_writer_rows_are_rejected_before_the_hard_limit() {
    let code = "import csv\nf = open('/out.csv', 'w')\ncsv.DictWriter(f, range(20_000)).writerows([{}] * 100)";
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let (_, event) = child.feed(code);
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    let handle = MontyFileHandle {
        path: "/out.csv".to_owned(),
        mode: "w".parse::<FileMode>().unwrap(),
        position: 0,
    };
    let (_, event) = child.resume_return(call.call_id, MontyObject::file_handle(handle));
    let error = expect_error(event);
    assert_eq!(error.exc_type, "MemoryError", "{code}");
    let message = error.message.expect("MemoryError should have a message");
    assert_reported_usage(&message, 1_209_676, code);
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
    child.shutdown();
}

#[test]
fn csv_file_writes_check_memory_before_dispatch() {
    // The row fits in memory, but the payload copy, translation, or frame does not.
    for (newline, fill, fields) in [("", "x", 15), ("\\r\\n", "\\n", 8), ("\\r\\n", "\\n", 7)] {
        let code = format!(
            "import csv\nf = open('/out.csv', 'w', newline='{newline}')\ns = '{fill}' * (1024 * 1024)\ncsv.writer(f).writerows([[s] * {fields}])"
        );
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
        let (_, event) = child.feed(&code);
        let pb::worker_event::Kind::OsCall(call) = event else {
            panic!("expected Open, got {event:?}");
        };
        let handle = MontyFileHandle {
            path: "/out.csv".to_owned(),
            mode: FileMode::Write(false),
            position: 0,
        };
        let (_, event) = child.resume_return(call.call_id, MontyObject::file_handle(handle));
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
        assert_eq!(child.feed_complete("f.tell()"), MontyObject::int(0));
        child.shutdown();
    }
}

#[test]
fn percent_format_precision_copies_only_the_retained_prefix() {
    for (code, expected) in [
        ("s = 'é' * (8 * 1024 * 1024)\n'%.1s' % s", MontyObject::string("é")),
        (
            "s = b'x' * (16 * 1024 * 1024)\nb'%.1s' % s",
            MontyObject::bytes(vec![b'x']),
        ),
    ] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
        assert_eq!(child.feed_complete(code), expected);
        child.shutdown();
    }
}

/// Refuse `os.path.expandvars` output growth before it reaches the hard ceiling.
#[test]
fn expandvars_growth_is_rejected_before_the_hard_limit() {
    let code = "import os\nos.path.expandvars('$V' * 20_000)";
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let (_, event) = child.feed(code);
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    let environ = MontyObject::dict([(MontyObject::string("V"), MontyObject::string("x".repeat(1000)))]);
    let (_, event) = child.resume_return(call.call_id, environ);
    let error = expect_error(event);
    assert_eq!(error.exc_type, "MemoryError", "{code}");
    let message = error.message.expect("MemoryError should have a message");
    assert_reported_usage(&message, 1_118_207, code);
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
    child.shutdown();
}

/// Results built from a `Path.scan` reply are charged before they can grow
/// past the hard ceiling: a walk's `dirnames` repeating one long name, and a
/// glob whose matches dwarf the tree they are drawn from.
#[test]
fn scan_results_are_charged_before_the_hard_limit() {
    let entry = |path: &str, is_dir: bool| ScanEntry {
        path: path.to_owned(),
        info: EntryInfo {
            is_dir,
            is_file: !is_dir,
            is_symlink: false,
        },
    };
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let (_, event) = child.feed("import os\nwalk = os.walk('/d')");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    let (_, event) = child.resume_return(call.call_id, scan_reply([entry("", true), entry("sub", true)]));
    expect_complete(event);
    // every name is copied and joined before the next step; charged as one allocation
    let (_, event) = child.feed(
        "dirpath, dirnames, filenames = next(walk)\ndirnames.clear()\ndirnames.extend(['x' * 10_000] * 10_000)\nnext(walk)",
    );
    let error = expect_error(event);
    assert_eq!(error.exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();

    // `**/*/**` yields every entry once per ancestor: a chain of 200 directories
    // is a few hundred reply entries but tens of thousands of matches
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let (_, event) = child.feed("from pathlib import Path\nmatches = Path('/d').glob('**/*/**')");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    let mut entries = vec![entry("", true)];
    let mut path = String::new();
    for _ in 0..200 {
        path = if path.is_empty() {
            "d".to_owned()
        } else {
            format!("{path}/d")
        };
        entries.push(entry(&path, true));
        entries.push(entry(&format!("{path}/f"), false));
    }
    let (_, event) = child.resume_return(call.call_id, scan_reply(entries));
    let error = expect_error(event);
    assert_eq!(error.exc_type, "MemoryError");
    // raised as the matches grew, not by a preflight of the finished list
    let message = error.message.expect("MemoryError should have a message");
    assert!(
        reported_usage(&message, "glob") < 1_300_000,
        "usage reported after collecting every match: {message}"
    );
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A merge charges the pairs it copies out, but not room for every one of them
/// in the target: `a | b` over keys `a` already holds grows the result by
/// nothing, so charging per source pair refused merges that comfortably fit.
/// This limit sits between the two, so it only passes if the growth is left out.
#[test]
fn overlapping_dict_merges_are_not_charged_for_absent_growth() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(23 * 1024 * 1024));
    child.feed_complete("a = dict.fromkeys(range(100_000))\nb = dict.fromkeys(range(100_000))");
    assert_eq!(child.feed_complete("x = a | b\nlen(x)"), MontyObject::int(100_000));
    child.shutdown();
}

/// A rejected `eval()` / `exec()` snippet leaves nothing behind: the filename,
/// source and anything the failed parse interned are dropped again, so a loop
/// of failing calls stays inside a budget that all their leftovers would blow.
#[test]
fn rejected_snippets_are_not_retained() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "for _ in range(20_000):\n    try:\n        eval('(')\n    except SyntaxError:\n        pass\n    try:\n        exec('(')\n    except SyntaxError:\n        pass\n    try:\n        exec('def transient():\\n    return (b\"pending\", 123456789012345678901234567890)\\n__name__ = 1')\n    except NotImplementedError:\n        pass\n1 + 1";
    assert_eq!(child.feed_complete(code), MontyObject::int(2));
    child.shutdown();
}

/// A snippet that compiles but is refused its frame — the recursion limit
/// trips on the push — is dropped like one that failed to parse. `deep` is
/// sized so the snippet's frame, not one of its own, is the one over the limit.
#[test]
fn snippets_refused_a_frame_are_not_retained() {
    let mut child = ChildProc::spawn();
    let mut configure = configure_with_max_memory(1024 * 1024);
    configure.limits.as_mut().expect("limits are set").max_recursion_depth = Some(20);
    child.create_repl_with(configure);
    let code = "\
src = '0' + ' ' * 4000
def plain(n):
    return plain(n - 1) if n else 0
def deep(n):
    return deep(n - 1) if n else eval(src)
tip = 0
while True:
    try:
        plain(tip + 1)
    except RecursionError:
        break
    tip += 1
for _ in range(2000):
    try:
        deep(tip)
    except RecursionError:
        pass
1 + 1";
    assert_eq!(child.feed_complete(code), MontyObject::int(2));
    child.shutdown();
}

/// Full set copies preflight entry and index storage while the source remains live.
#[test]
fn copying_a_large_set_fails_softly() {
    for expr in [
        "set(s)",
        "frozenset(s)",
        "s.copy()",
        "copy.copy(s)",
        "s | set()",
        "s.issubset(s)",
    ] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(20 * 1024 * 1024));
        // the source fits; its copy is what crosses the limit
        child.feed_complete("import copy\ns = set(range(400_000))");

        let (_, event) = child.feed(expr);
        let error = expect_error(event);
        assert_eq!(error.exc_type, "MemoryError", "{expr}");

        // the session survives, i.e. the copy never reached the hard ceiling
        assert_eq!(child.feed_complete("len(s)"), MontyObject::int(400_000), "{expr}");
        child.shutdown();
    }
}

/// Large set/frozenset updates preflight their snapshot and leave the worker usable after MemoryError.
#[test]
fn set_update_snapshot_fails_softly() {
    for kind in ["set", "frozenset"] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(20 * 1024 * 1024));
        child.feed_complete(&format!("s = {kind}(range(400_000))"));
        let (_, event) = child.feed("set().update(s)");
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{kind}");
        assert_eq!(child.feed_complete("len(s)"), MontyObject::int(400_000), "{kind}");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
        child.shutdown();
    }
}

/// A set keeps the index table it grew to when its elements go, so copying one
/// must index the copy afresh rather than reproduce that table: twenty copies
/// of an emptied set hold nothing and must cost nothing.
#[test]
fn copying_an_emptied_set_costs_nothing() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(20 * 1024 * 1024));
    // grown, then emptied: the entries are gone, the table that indexed them is not
    child.feed_complete("import copy\ns = set(range(200_000))\nfor i in range(200_000):\n    s.remove(i)");

    for expr in ["set(s)", "frozenset(s)", "s.copy()", "copy.copy(s)"] {
        assert_eq!(
            child.feed_complete(&format!("copies = [{expr} for _ in range(20)]\nlen(copies)")),
            MontyObject::int(20),
            "{expr}"
        );
        assert_eq!(child.feed_complete("len(copies[0])"), MontyObject::int(0));
    }
    child.shutdown();
}

/// `set(s)` owns the argument it is handed, so a copy the limit refuses has to
/// release it on the way out. Retained, it pins the source for the rest of the
/// session: rebinding the name would free nothing.
#[test]
fn refused_set_copy_releases_its_source() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(20 * 1024 * 1024));
    child.feed_complete("s = set(range(400_000))");

    // the source fits, its copy does not
    let (_, event) = child.feed("set(s)");
    assert_eq!(expect_error(event).exc_type, "MemoryError");

    // so the name still holds the only reference, and rebinding it makes room again
    child.feed_complete("s = None");
    assert_eq!(
        child.feed_complete("len(set(range(400_000)))"),
        MontyObject::int(400_000)
    );
    child.shutdown();
}

/// `inf` and `nan` print as they are, so a huge float precision costs nothing
/// and must not be charged against the limit.
#[test]
fn non_finite_float_precision_is_not_charged() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(64 * 1024));
    assert_eq!(
        child.feed_complete("'%.2000000000f' % float('inf')"),
        MontyObject::string("inf".to_owned())
    );
}

/// `Path.iterdir()` repeats the receiver in every joined entry, so the joins
/// are preflighted in one shot before any is built.
#[test]
fn iterdir_joins_are_preflighted() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "from pathlib import Path\nlist(Path('/' + 'd' * 100_000).iterdir())";
    let (_, event) = child.feed(code);
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    let entries = MontyObject::list(vec![MontyObject::string("x".to_owned()); 20]);
    let (_, event) = child.resume_return(call.call_id, entries);
    let error = expect_error(event);
    assert_eq!(error.exc_type, "MemoryError");
    let message = error.message.expect("MemoryError should have a message");
    assert_reported_usage(&message, 2_248_059, code);
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Announcing a suspension must not cost extra copies of the value being
/// announced. A host-call argument sized as a *fraction of the limit* is what
/// makes this a regression test for that amplification rather than for one
/// absolute number: at three copies (interpreter value, converted args, encode
/// buffer) a 3/8 argument fits, at four it crossed the allocator's hard ceiling
/// and the worker was killed mid-announcement.
#[test]
fn large_host_call_arguments_survive_being_announced() {
    const LIMIT: usize = 8 * 1024 * 1024;
    const ARG: usize = LIMIT * 3 / 8;

    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(LIMIT as u64));
    let (_, event) = child.feed(&format!("s = 'A' * {ARG}\nfoobar(s)"));
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    assert_eq!(call_args(&call), vec![MontyObject::string("A".repeat(ARG))]);

    // the session is still usable afterwards, i.e. nothing overshot into a
    // soft-limit `MemoryError` on the next checkpoint either
    let (_, event) = child.resume_return(call.call_id, MontyObject::int(7));
    assert_eq!(expect_complete(event), MontyObject::int(7));
    assert_eq!(
        child.feed_complete("len(s)"),
        MontyObject::int(i64::try_from(ARG).unwrap())
    );
    child.shutdown();
}

/// The asymmetry the amplification produced: a value small enough to *return*
/// to the host was not necessarily small enough to *pass* to a host function,
/// because only the announcement path cloned it. Both directions now cost the
/// same, so one limit governs both.
#[test]
fn a_returnable_value_can_also_be_passed_to_a_host_function() {
    const LIMIT: usize = 8 * 1024 * 1024;
    const ARG: usize = LIMIT * 3 / 8;

    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(LIMIT as u64));
    child.feed_complete(&format!("s = 'A' * {ARG}"));
    // the same binding, first returned to the host...
    assert_eq!(string_len(&child.feed_complete("s")), ARG);

    // ...then passed to a host function, which must cost no more
    let (_, event) = child.feed("foobar(s)");
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    assert_eq!(string_len(&call_args(&call)[0]), ARG);
    child.shutdown();
}

// =============================================================================
// Value arenas
// =============================================================================

/// 36 lists that a tree export expands to 753,663 nodes; the arena is one
/// node per list plus the `0`, so it completes under a small memory limit
/// and leaves the session usable.
#[test]
fn exporting_a_shared_graph_is_linear_in_heap_objects() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(4 * 1024 * 1024));
    let code = "x = [0]\nfor _ in range(20):\n    x = [x]\nfor _ in range(15):\n    x = [x, x]\nx";
    let (_, event) = child.feed(code);
    let value = expect_complete(event);
    assert_eq!(unstable::graph_parts(&value).0.len(), 37);
    // the session survives: nothing overshot into a soft-limit `MemoryError`
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A small shared graph is one node per object, and expands to the tree a
/// host expects.
#[test]
fn exporting_a_small_shared_graph_round_trips() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("x = [0]\nx = [x, x]\nx = [x, x]\nx");
    let value = expect_complete(event);
    // `0`, `[0]`, `[[0], [0]]` and the outer list: sharing costs nothing
    assert_eq!(unstable::graph_parts(&value).0.len(), 4);
    let leaf = MontyObject::list([MontyObject::int(0)]);
    let pair = MontyObject::list([leaf.clone(), leaf]);
    assert_eq!(value, MontyObject::list([pair.clone(), pair]));
    child.shutdown();
}

/// Export recurses once per nesting level, so a value this deep overflows a
/// 1 MiB stack (Windows' main-thread default) in a debug build; the worker
/// thread's fixed stack size covers it on every OS.
#[test]
fn exporting_a_deeply_nested_value_does_not_overflow_the_stack() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("x = [1]\nfor _ in range(300):\n    x = [x]\nx");
    let value = expect_complete(event);
    // one node per list plus the leaf
    assert_eq!(unstable::graph_parts(&value).0.len(), 302);
    let expected = (0..301).fold(MontyObject::int(1), |inner, _| MontyObject::list([inner]));
    assert_eq!(value, expected);
    child.shutdown();
}

/// Export runs under the interpreter's recursion guard: past 1000 levels the
/// rest of the value becomes a `<deeply nested>` repr, and the session stays
/// usable.
#[test]
fn exporting_past_the_recursion_guard_degrades_to_a_repr() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("x = [1]\nfor _ in range(2000):\n    x = [x]\nx");
    let value = expect_complete(event);
    // post-order: the innermost node comes first; the guard trips at the
    // 1000th level, so 1000 lists wrap the repr
    let (graph, _) = unstable::graph_parts(&value);
    assert_eq!(graph.nodes()[0], MontyNode::Repr("<deeply nested>".to_owned()));
    assert_eq!(graph.len(), 1001);
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Many references to one object are many ids and one node: the arena costs
/// four bytes a reference, so a list of 200,000 references to one list
/// crosses under an 8 MiB limit and leaves the session usable.
#[test]
fn many_references_to_one_object_cost_one_node() {
    const REFS: usize = 200_000;
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(8 * 1024 * 1024));
    let (_, event) = child.feed(&format!("x = [1]\n[x] * {REFS}"));
    let value = expect_complete(event);
    // `1`, `[1]` and the outer list
    assert_eq!(unstable::graph_parts(&value).0.len(), 3);
    let MontyNode::List(ids) = unstable::root_node(&value) else {
        panic!("expected a list, got {value:?}");
    };
    assert_eq!(ids.len(), REFS);
    assert!(ids.iter().all(|id| *id == ids[0]));
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A cycle is one `Cycle` leaf per back-reference, so 10,000 self-referential
/// lists are 20,001 nodes: linear, with nothing re-exported.
#[test]
fn cycles_export_one_placeholder_each() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(8 * 1024 * 1024));
    let (_, event) = child.feed("xs = [[] for _ in range(10_000)]\nfor x in xs:\n    x.append(x)\nxs");
    let value = expect_complete(event);
    let (graph, _) = unstable::graph_parts(&value);
    assert_eq!(graph.len(), 20_001);
    let cycles = graph
        .nodes()
        .iter()
        .filter(|node| matches!(node, MontyNode::Cycle(_)))
        .count();
    assert_eq!(cycles, 10_000);
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Export is not checkpointed against the soft limit. A value that fits the
/// heap but whose arena (72 bytes a node against 16 for a heap value) crosses
/// the hard ceiling exits the worker with the OOM code, which the client
/// classifies as a crash.
#[test]
fn an_export_that_outgrows_the_hard_limit_exits_with_the_oom_code() {
    let mut child = ChildProc::spawn_stderr_piped();
    child.create_repl_with(configure_with_max_memory(8 * 1024 * 1024));
    // 100,000 ints: 2 MB in the heap, 7.2 MB as nodes plus the frame, past
    // the 4 MiB headroom; `len(...)` of the same list completes
    child.feed_expecting_death("list(range(100_000))");
    let (status, stderr) = child.reap_with_stderr();
    assert_eq!(status.code(), Some(monty_types::OOM_EXIT_CODE), "got {status:?}");
    assert!(stderr.contains("exceeds the memory limit"), "{stderr}");
}

/// A call's arguments share one arena: an object passed twice (positionally
/// and by keyword) is one node, so the host receives one object.
#[test]
fn call_arguments_share_one_arena() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("x = [1, 2]\nf(x, x, y=x)");
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    assert_eq!(call.args.len(), 2);
    assert_eq!(call.args[0], call.args[1]);
    assert_eq!(call.kwargs.len(), 1);
    assert_eq!(call.kwargs[0].1, call.args[0]);
    // `1`, `2`, the list and the keyword name
    assert_eq!(call.values.0.len(), 4);
    child.shutdown();
}

/// Inputs naming the same node arrive as one sandbox object.
#[test]
fn shared_inputs_are_one_sandbox_object() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let mut inputs = NamedValues::new();
    let id = unstable::push_named(&mut inputs, "a", MontyObject::list([MontyObject::int(1)]));
    let (graph, mut names) = unstable::into_named_values_parts(inputs);
    names.push(("b".to_owned(), id));
    let inputs = unstable::named_values_from_parts(graph, names).unwrap();
    let (_, event) = child.feed_with("a is b and a == [1]", inputs);
    assert_eq!(expect_complete(event), MontyObject::bool(true));
    child.shutdown();
}

/// The length of a `str` value, for assertions that care only about its size —
/// printing a multi-megabyte string on failure helps nobody.
#[track_caller]
fn string_len(value: &MontyObject) -> usize {
    value
        .as_ref()
        .as_str()
        .unwrap_or_else(|| panic!("expected a string, got {value:?}"))
        .len()
}

/// The fix must not have quietly stopped enforcing: an argument that genuinely
/// does not fit still fails as a recoverable session error rather than taking
/// the worker with it.
#[test]
fn host_call_arguments_over_the_limit_still_fail_gracefully() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(8 * 1024 * 1024));
    let (_, event) = child.feed("foobar('A' * (16 * 1024 * 1024))");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Reading `p.args` off a widely bound partial must raise `MemoryError` and
/// leave the session usable, not kill the worker.
///
/// The materialization is a single 16 MiB burst, four times the allocator's
/// hard-limit headroom, so before the preflight in `check_clone_slots` this
/// exited with `OOM_EXIT_CODE` mid-turn and the pool had to replace the worker.
#[test]
fn reading_partial_args_cannot_kill_the_worker() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(64 * 1024 * 1024));
    // Sized to sit just under the soft limit, so the burst would cross the hard
    // ceiling rather than merely exceeding what a checkpoint would have caught.
    let build = "import functools\n\
                 def f(*a):\n    return 0\n\
                 p = functools.partial(f, *range(1_000_000))\n\
                 junk = [0] * 2_800_000";
    assert_eq!(child.feed_complete(build), MontyObject::none());

    let (_, event) = child.feed("p.args");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// A hint-less source gets no preflight, so only the fill loop's own memory
/// poll can stop `batched` short of the hard limit. Where that poll lands
/// depends on how far the batch's `Vec` has doubled, so this pins the property
/// — refused above the soft limit, well short of the hard ceiling — rather than
/// a byte figure a single reallocation would move by ~1 MiB.
#[test]
fn batched_without_a_size_hint_is_refused_before_the_hard_limit() {
    const SOFT_LIMIT: u64 = 1024 * 1024;
    // `monty-alloc`'s headroom above the soft limit, without type checking
    const HARD_CEILING: u64 = SOFT_LIMIT + 4 * 1024 * 1024;

    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(SOFT_LIMIT));
    let code = "import itertools\nnext(itertools.batched(itertools.count(), 1_000_000_000))";
    let (_, event) = child.feed(code);
    let error = expect_error(event);
    assert_eq!(error.exc_type, "MemoryError");
    let message = error.message.expect("MemoryError should have a message");
    let used = reported_usage(&message, code);
    assert!(
        (SOFT_LIMIT..HARD_CEILING).contains(&used),
        "{code}: reported {used} bytes, expected a refusal between {SOFT_LIMIT} and {HARD_CEILING}"
    );
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// `tomllib` turns a couple of source bytes into a tree node (`[[a]]` into a
/// whole table), so a document that fits can build a tree that does not. Only
/// the parser's per-element / per-statement poll stops it, and where that
/// lands depends on the tree's growth, so this pins the property rather than
/// a byte figure.
#[test]
fn tomllib_documents_are_refused_before_the_hard_limit() {
    const SOFT_LIMIT: u64 = 1024 * 1024;
    const HARD_CEILING: u64 = SOFT_LIMIT + 4 * 1024 * 1024;

    for code in [
        "import tomllib\ntomllib.loads('x = [' + '1,' * 200_000 + ']')",
        "import tomllib\ntomllib.loads('[[a]]\\n' * 100_000)",
    ] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(SOFT_LIMIT));
        let (_, event) = child.feed(code);
        let error = expect_error(event);
        assert_eq!(error.exc_type, "MemoryError", "{code}");
        let message = error.message.expect("MemoryError should have a message");
        let used = reported_usage(&message, code);
        assert!(
            (SOFT_LIMIT..HARD_CEILING).contains(&used),
            "{code}: reported {used} bytes, expected a refusal between {SOFT_LIMIT} and {HARD_CEILING}"
        );
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
        child.shutdown();
    }
}

/// A wide expression fits as source but its tokens and AST exceed the worker budget.
#[test]
fn literal_eval_refuses_wide_input_before_parsing() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(8 * 1024 * 1024));
    let setup = "from ast import literal_eval\nsource = '[' + '0,' * 500_000 + ']'\nlen(source)";
    assert_eq!(child.feed_complete(setup), MontyObject::int(1_000_002));

    let (_, event) = child.feed("literal_eval(source)");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("literal_eval('[1, 2]')[1]"), MontyObject::int(2));
    child.shutdown();
}

/// A document of many keys or tables fits under these soft limits until one
/// insertion doubles a table's (or its namespace flags') buffers by more than
/// the 4 MiB headroom, which only a growth preflight can refuse softly.
#[test]
fn tomllib_table_growth_is_refused_before_the_hard_limit() {
    for (mib, source) in [
        (16, "'\\n'.join(f'k{i} = 1' for i in range(100_000))"),
        (16, "'x = {' + ', '.join(f'k{i} = 1' for i in range(100_000)) + '}'"),
        (24, "'\\n'.join(f'[t{i}]' for i in range(100_000))"),
        // Refused deep into a wide table, whose cleanup must not allocate in proportion to it.
        (64, "'\\n'.join(f'k{i} = 1' for i in range(400_000))"),
        // Each dotted part queues a namespace flag until the next header.
        (96, "'\\n'.join(f'a.b.c.d.e.k{i} = 1' for i in range(200_000))"),
    ] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(mib * 1024 * 1024));
        // Built in its own feed so a `MemoryError` can only come from parsing.
        let (_, event) = child.feed(&format!("import tomllib\ns = {source}\nNone"));
        assert!(
            matches!(event, pb::worker_event::Kind::Complete(_)),
            "{source}: {event:?}"
        );
        let (_, event) = child.feed("tomllib.loads(s)");
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{source}");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{source}");
        child.shutdown();
    }
}

/// A small `n` caps a batch however long the source, so batching a huge
/// exact-hint iterable must not trip the `batched` preflight — the memory
/// really is bounded by `n`, not by the source.
#[test]
fn small_batched_n_is_not_preflighted() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "import itertools\nlen(next(itertools.batched(range(500_000), 8)))";
    assert_eq!(child.feed_complete(code), MontyObject::int(8));
    child.shutdown();
}

/// A `tee` group costs a heap entry and a buffer slot per consumer, all built
/// inside one builtin call, so the whole group is charged before any of it
/// exists. Charging only the positions and the result tuple under-counted it
/// by about four times, and an `n` in that window killed the worker rather
/// than raising.
#[test]
fn tee_group_is_charged_before_it_is_built() {
    for n in ["20_000", "200_000"] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(1024 * 1024));
        let code = format!("import itertools\nlen(itertools.tee([1], {n}))");
        let (_, event) = child.feed(&code);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
        // The session survives, which is what charging early buys.
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
        child.shutdown();
    }
}

/// Containers grown one element at a time must raise `MemoryError` and leave
/// the session usable, whatever the limit.
///
/// A `Vec` doubling charges its whole increment in one allocation, so a push
/// straddling the soft limit used to land past the hard ceiling with no
/// checkpoint in between. The limits here catch both halves: at 24 MB (the
/// limit reported in #700) the doubling cleared the headroom, killing the
/// worker; at 6 MB it fits, so the worker survived but the session was left
/// over its limit with the next statement failing too.
#[test]
fn incremental_container_growth_stays_graceful() {
    let cases = [
        "[x for x in range(10_000_000)]",
        "l = []\nfor x in range(10_000_000):\n    l.append(x)",
        "l = []\nfor x in range(10_000_000):\n    l.insert(len(l), x)",
        "s = set()\nfor x in range(10_000_000):\n    s.add(x)",
        "d = {}\nfor x in range(10_000_000):\n    d[x] = x",
        "from collections import deque\nd = deque()\nfor x in range(10_000_000):\n    d.append(x)",
        "from collections import deque\nd = deque()\nfor x in range(10_000_000):\n    d.appendleft(x)",
    ];

    for limit_mb in [6, 12, 24] {
        for code in cases {
            let mut child = ChildProc::spawn();
            child.create_repl_with(configure_with_max_memory(limit_mb * 1024 * 1024));
            let (_, event) = child.feed(code);
            let error = expect_error(event);
            assert_eq!(error.exc_type, "MemoryError", "{limit_mb}MB: {code}");
            // The session outliving the error is the whole point: a worker
            // that hit the hard limit would be gone by now.
            assert_eq!(
                child.feed_complete("1 + 1"),
                MontyObject::int(2),
                "{limit_mb}MB: {code}"
            );
            child.shutdown();
        }
    }
}

/// Buffers of interpreter values that native code fills in one call must raise
/// `MemoryError` rather than kill the worker.
///
/// Each result here is a constant multiple of an already-tracked input, which
/// used to be reason enough to skip the preflight. It is not: the increment
/// still clears the allocator's fixed headroom in one allocation, and every
/// case below killed the worker at the limit named.
#[test]
fn native_value_buffers_stay_graceful() {
    let cases = [
        // The `*args` clone, then the `SmallVec` the varargs are packed into.
        ("def f(*a):\n    return len(a)\nt = tuple(range(700_000))\nf(*t)", 48),
        // The same clone reached through an attribute call rather than a plain one.
        (
            "class C:\n    def m(self, *a):\n        return len(a)\nc = C()\nt = tuple(range(700_000))\nc.m(*t)",
            48,
        ),
        // `findall`'s no-capture and one-capture arms build their result lists
        // differently.
        ("import re\nlen(re.findall('a', 'a' * 2_000_000))", 24),
        ("import re\nlen(re.findall('(a)', 'a' * 2_000_000))", 24),
        ("import json\nlen(json.loads('[' + '0,' * 1_500_000 + '0]'))", 24),
        // Elements costing more on the heap than in the source: `[],` is three
        // bytes of JSON but a whole heap entry, so one doubling clears the headroom.
        ("import json\nlen(json.loads('[' + '[],' * 700_000 + '[]]'))", 24),
        ("import json\nlen(json.loads('[' + '{},' * 700_000 + '{}]'))", 24),
        (
            "import json\nlen(json.loads('[' + '\"aaaaaaaa\",' * 900_000 + '\"a\"]'))",
            24,
        ),
    ];

    for (code, limit_mb) in cases {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(limit_mb * 1024 * 1024));
        let (_, event) = child.feed(code);
        let error = expect_error(event);
        assert_eq!(error.exc_type, "MemoryError", "{code}");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{code}");
        child.shutdown();
    }
}

#[test]
fn string_splits_fit_without_a_temporary_slice_buffer() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(22 * 1024 * 1024));
    assert_eq!(
        child.feed_complete("len(('a,' * 900_000).split(','))"),
        MontyObject::int(900_001)
    );
    assert_eq!(
        child.feed_complete("len(('a,' * 900_000).rsplit(','))"),
        MontyObject::int(900_001)
    );
    child.shutdown();
}

#[test]
fn file_readlines_checks_memory_before_advancing_the_file() {
    for binary in [false, true] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
        let mode = if binary { "rb" } else { "r" };
        let (_, event) = child.feed(&format!("f = open('/file', '{mode}')\nf.readlines()"));
        let pb::worker_event::Kind::OsCall(call) = event else {
            panic!("expected Open, got {event:?}");
        };
        assert!(matches!(&call.call, Some(pb::os_call::Call::Open(args)) if args.mode == mode));
        let (_, event) = child.resume_return(
            call.call_id,
            MontyObject::file_handle(MontyFileHandle {
                path: "/file".to_owned(),
                mode: FileMode::Read(binary),
                position: 0,
            }),
        );
        let pb::worker_event::Kind::OsCall(call) = event else {
            panic!("expected a buffered read, got {event:?}");
        };
        let (read, data, first_line) = if binary {
            (
                pb::os_call::Call::ReadBytes("/file".to_owned()),
                MontyObject::bytes(vec![b'\n'; 2_000_000]),
                MontyObject::bytes(vec![b'\n']),
            )
        } else {
            (
                pb::os_call::Call::ReadText("/file".to_owned()),
                MontyObject::string("\n".repeat(2_000_000)),
                MontyObject::string("\n"),
            )
        };
        assert_eq!(call.call, Some(read));
        let (_, event) = child.resume_return(call.call_id, data);
        assert_eq!(expect_error(event).exc_type, "MemoryError");
        assert_eq!(child.feed_complete("f.tell()"), MontyObject::int(0));
        assert_eq!(child.feed_complete("f.readline()"), first_line);
        child.shutdown();
    }
}

#[test]
fn memory_stream_readlines_checks_memory_before_advancing() {
    for (stream, first_line) in [
        (
            "BytesIO(b'ax\\n' + b'\\n' * 2_000_000)",
            MontyObject::bytes(b"x\n".to_vec()),
        ),
        ("StringIO('éx\\n' + '\\n' * 2_000_000)", MontyObject::string("x\n")),
    ] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
        assert_eq!(
            child.feed_complete(&format!("from io import BytesIO, StringIO\nf = {stream}\nf.seek(1)")),
            MontyObject::int(1)
        );
        let (_, event) = child.feed("f.readlines()");
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{stream}");
        assert_eq!(child.feed_complete("f.tell()"), MontyObject::int(1));
        assert_eq!(child.feed_complete("f.readline()"), first_line);
        child.shutdown();
    }
}

/// A consumer that is dropped stops holding the read-ahead back: the blocks it
/// would have read are freed as the surviving consumer moves past them, so a
/// long source costs a block at a time rather than all of it.
#[test]
fn a_dropped_tee_consumer_does_not_pin_the_read_ahead() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    // Buffering all 2M items would need ~32 MB against a 1 MiB limit.
    let code = "import itertools\na, b = itertools.tee(range(2_000_000))\na = None\nsum(b)";
    assert_eq!(child.feed_complete(code), MontyObject::int(1_999_999_000_000));
    child.shutdown();
}

/// A group small enough to fit is untouched by that charge.
#[test]
fn small_tee_group_is_not_preflighted() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "import itertools\nlen(list(itertools.tee(range(1000), 8)[0]))";
    assert_eq!(child.feed_complete(code), MontyObject::int(1000));
    child.shutdown();
}

/// An empty pool empties the whole product, so `itertools.product` allocates no
/// index vector however large `repeat` is — the `repeat`-sized preflight must
/// not refuse a call that costs nothing.
#[test]
fn empty_product_pool_is_not_preflighted() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "import itertools\nlen(list(itertools.product([1], [], repeat=1_000_000)))";
    assert_eq!(child.feed_complete(code), MontyObject::int(0));
    child.shutdown();
}

/// Importing under memory pressure must raise `MemoryError` like any other
/// statement, not kill the worker.
///
/// `import` rebuilds a module namespace on every execution, and module
/// construction has no error channel — `StandardLib::create` and
/// `VM::load_module` are infallible, so a refusal inside `Module::set_attr`
/// could only panic. That is why those inserts skip the growth check.
#[test]
fn importing_under_memory_pressure_stays_graceful() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(6 * 1024 * 1024));
    // Grows past the limit in small steps, re-importing each time so an import
    // lands in the window after usage crosses it but before the next checkpoint.
    let code = "def f():\n    xs = []\n    for _ in range(1_000_000):\n        xs.append('x' * 1000)\n        import functools\nf()";
    let (_, event) = child.feed(code);
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    // The session outliving the error is the whole point: a panicking
    // `set_attr` would have taken the worker with it.
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// The growth preflights must leave ordinary work alone.
///
/// Everything here fits the limit several times over, so a check that charged
/// a growth the buffer never performs — or ran on every push rather than at a
/// capacity boundary — would turn a working program into a `MemoryError`. The
/// refusal tests above only assert that a refusal happens, so they cannot
/// catch that.
#[test]
fn container_growth_preflight_leaves_ordinary_work_alone() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(32 * 1024 * 1024));
    let code = "from collections import deque\nl = []\nd = {}\ns = set()\nq = deque()\nfor x in range(50_000):\n    l.append(x)\n    l.insert(len(l), x)\n    d[x] = x\n    s.add(x)\n    q.append(x)\n    q.appendleft(x)\nlen(l) + len(d) + len(s) + len(q)";
    assert_eq!(child.feed_complete(code), MontyObject::int(300_000));
    // The JSON array loop polls memory per element as well as checking its
    // buffer, so ordinary parsing has two ways to be refused, not one.
    let json_code = "import json\nlen(json.loads('[' + '0,' * 50_000 + '0]'))";
    assert_eq!(child.feed_complete(json_code), MontyObject::int(50_001));
    child.shutdown();
}

/// A bounded deque retains at most `maxlen` items, so extending it from a huge
/// exact-hint iterator (the sliding-window pattern) must not trip the
/// `deque.extend` preflight — the memory really is capped at `maxlen`.
#[test]
fn bounded_deque_extend_is_not_preflighted() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let code = "from collections import deque\nd = deque(maxlen=8)\nd.extend(range(500_000))\nlen(d)";
    assert_eq!(child.feed_complete(code), MontyObject::int(8));
    child.shutdown();
}

/// A deque that has reached `maxlen` is not exempt from the growth preflight.
///
/// `append` and `appendleft` push before they evict, so a deque whose ring is
/// exactly full still reallocates on that push — once, by its whole length.
/// Unchecked, that one allocation cleared the hard-limit headroom and killed
/// the worker.
#[test]
fn full_bounded_deque_growth_stays_graceful() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(12 * 1024 * 1024));
    // 2^19 items fill the ring exactly, so the append after them doubles it.
    let code = "from collections import deque\nd = deque(maxlen=524_288)\nd.extend(range(524_288))\nd.append(0)";
    let (_, event) = child.feed(code);
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    // The session outliving the error is the whole point.
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// `re.split` must preflight the pieces it collects, not only the list it
/// builds from them.
///
/// The number of piece offsets is bounded only by the subject.
#[test]
fn oversized_split_stays_graceful() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
    let (_, event) = child.feed("import re\nlen(re.split(',', ',' * 1_500_000))");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Wide capture rows fit only if their backing buffers reserve the exact width.
#[test]
fn findall_reserves_exact_tuple_capacity() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(22 * 1024 * 1024));
    assert_eq!(
        child.feed_complete("import re\nrows = re.findall('()' * 257 + 'a', 'a' * 2_000)\n(len(rows), len(rows[0]))"),
        MontyObject::tuple([MontyObject::int(2_000), MontyObject::int(257)]),
    );
    child.shutdown();
}

/// A refused `findall` must leave nothing of its partial result behind.
///
/// The scan collects spans, then preflights the whole output before building it.
/// The allocation afterwards fits only if the session got its memory back.
#[test]
fn refused_findall_leaves_no_partial_result() {
    for pattern in ["'ab'", "'(a)(b)'"] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(24 * 1024 * 1024));
        assert_eq!(
            child.feed_complete("import re\ns = 'ab' * 1_000_000\nlen(s)"),
            MontyObject::int(2_000_000)
        );
        let (_, event) = child.feed(&format!("len(re.findall({pattern}, s))"));
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{pattern}");
        assert_eq!(
            child.feed_complete("len([0] * 500_000)"),
            MontyObject::int(500_000),
            "{pattern}"
        );
        child.shutdown();
    }
}

/// `str.translate` validates its arguments before copying the receiver, so an
/// invalid call on a string too large to copy raises `TypeError`, not `MemoryError`.
#[test]
fn translate_checks_args_before_copying_receiver() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    assert_eq!(
        child.feed_complete("s = 'x' * 600_000\nlen(s)"),
        MontyObject::int(600_000)
    );
    for (code, message) in [
        ("s.translate()", "str.translate() takes exactly one argument (0 given)"),
        ("s.translate(table={})", "str.translate() takes no keyword arguments"),
    ] {
        let (_, event) = child.feed(code);
        let error = expect_error(event);
        assert_eq!(
            (error.exc_type.as_str(), error.message.as_deref()),
            ("TypeError", Some(message)),
            "{code}"
        );
    }
    child.shutdown();
}

/// A write to a closed `BytesIO` reports the closure even when copying its payload would cross
/// `max_memory`, as CPython checks closure before it copies.
#[test]
fn closed_bytes_io_write_reports_closure_before_memory() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(1024 * 1024));
    let (_, event) = child.feed("import io\nb = io.BytesIO()\nb.close()\nb.write(b'x' * 600_000)");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "ValueError");
    assert_eq!(error.message.as_deref(), Some("I/O operation on closed file."));
    child.shutdown();
}

/// Assert a `memory limit exceeded` message reports roughly `expected` bytes
/// used against a 1 MiB limit.
///
/// Exact equality is not usable: the figure is real allocator bytes, so the
/// baseline the session starts from varies by a few dozen bytes between
/// platforms (macOS runs consistently below Linux and Windows). The tolerance is
/// far below what a mis-accounted allocation would move the number by.
fn assert_reported_usage(message: &str, expected: u64, code: &str) {
    const TOLERANCE: u64 = 1024;

    let used = reported_usage(message, code);
    assert!(
        used.abs_diff(expected) <= TOLERANCE,
        "{code}: reported {used} bytes, expected within {TOLERANCE} of {expected}"
    );
}

/// Parse the bytes-used figure out of a `memory limit exceeded` message raised
/// against a 1 MiB limit, panicking with `code` if the message is not one.
fn reported_usage(message: &str, code: &str) -> u64 {
    message
        .strip_prefix("memory limit exceeded: ")
        .and_then(|rest| rest.strip_suffix(" bytes > 1048576 bytes"))
        .unwrap_or_else(|| panic!("{code}: unexpected message {message:?}"))
        .parse()
        .unwrap_or_else(|_| panic!("{code}: unexpected message {message:?}"))
}

/// A refused allocation must leave the client something it can classify: the
/// dedicated exit code, not the `SIGABRT` Rust's allocation-error handler would
/// raise (which a stack overflow also produces). Needs no limit: 1 EiB is
/// thousands of times the usable address space on any 64-bit host, so `mmap`
/// fails on the address-space check before overcommit policy is consulted —
/// deterministic, and no page is ever touched.
#[test]
fn refused_allocation_exits_with_the_oom_code() {
    let mut child = ChildProc::spawn_stderr_piped();
    child.create_repl();
    // no `max_memory`, so the sandbox tracker permits this outright
    child.feed_expecting_death("x = ' ' * (1 << 60)");
    let (status, stderr) = child.reap_with_stderr();
    assert_eq!(status.code(), Some(monty_types::OOM_EXIT_CODE), "got {status:?}");
    assert!(
        stderr.contains("allocation of 1152921504606846976 bytes failed"),
        "{stderr}"
    );
}

/// Memory allocated outside interpreter checkpoints must still hit the hard
/// ceiling rather than grow the host without bound. The allocation here comes
/// from the frame reader — a bare length
/// prefix, under the wire cap and over the limit, buys a 200 MiB buffer with
/// four bytes. Same exit code as a refused allocation; the limit only changes
/// *where* refusal starts.
#[test]
fn exceeding_the_memory_limit_exits_with_the_oom_code() {
    let mut child = ChildProc::spawn_stderr_piped();
    child.create_repl_with(configure_with_max_memory(1024));
    child.oversized_prefix_expecting_death();
    let (status, stderr) = child.reap_with_stderr();
    assert_eq!(status.code(), Some(monty_types::OOM_EXIT_CODE), "got {status:?}");
    assert!(
        stderr.contains("allocation of 209715200 bytes exceeds the memory limit"),
        "{stderr}"
    );
}

/// An opening `Configure` is decoded before its session's ceiling is armed,
/// yet its first request must still count against `max_memory`: a snippet
/// padded with a comment buys itself no headroom.
#[test]
fn a_first_request_counts_against_the_memory_limit() {
    let mut child = ChildProc::spawn();
    // the allocation fits the 3 MiB limit only if the 1.5 MiB comment is not charged
    let code = format!("x = bytes(700_000)\n#{}", "x".repeat(1536 * 1024));
    let (_, event) = child.send_opening(first_feed(&code), configure_with_max_memory(3 * 1024 * 1024));
    assert_eq!(expect_error(event.kind.expect("event kind")).exc_type, "MemoryError");
    child.shutdown();
}

/// A dump carries its own limits, so restoring one must re-apply them: this
/// `Load` lands on a worker that was never configured with a limit, and the
/// restored session's `max_memory` is all there is to bound it.
#[test]
fn loading_a_dump_applies_its_own_memory_limit() {
    let mut source = ChildProc::spawn();
    source.create_repl_with(configure_with_max_memory(64 * 1024));
    assert_eq!(source.feed_complete("x = 1"), MontyObject::none());
    source.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = source.recv() else {
        panic!("expected DumpResult");
    };
    source.shutdown();

    let mut restored = ChildProc::spawn_stderr_piped();
    restored.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let pb::worker_event::Kind::Ok(_) = restored.recv() else {
        panic!("expected Ok for Load");
    };
    restored.oversized_prefix_expecting_death();
    let (status, stderr) = restored.reap_with_stderr();
    assert_eq!(status.code(), Some(monty_types::OOM_EXIT_CODE), "got {status:?}");
    assert!(
        stderr.contains("allocation of 209715200 bytes exceeds the memory limit"),
        "{stderr}"
    );
}

/// Every `binascii`/`base64` conversion whose output is larger than its input
/// can be handed a buffer that fits under the soft limit and encodes to one
/// that clears the allocator's hard ceiling, which kills the worker rather
/// than raising. Each preflights its output, so the session survives.
///
/// The sizes matter: the input must fit under the soft limit while the
/// expansion clears soft + `BASE_HEADROOM`, which needs a limit above 2 MiB.
/// `a85decode` is here rather than among the decoders because Ascii85's `z`
/// stands for a whole zero word, so a buffer of them quadruples.
#[test]
fn expanding_codecs_fail_softly() {
    const LIMIT: u64 = 8 * 1024 * 1024;
    // smallest expansion here is base64's 4/3, so 5 MB covers every case
    const SETUP: &str = "import binascii, base64\nsrc = {FILL} * 5_000_000\n";
    let cases = [
        ("b'\\xff'", "binascii.hexlify(src)"),
        ("b'\\xff'", "binascii.b2a_base64(src)"),
        ("b'\\xff'", "binascii.b2a_qp(src)"),
        ("b'\\xff'", "base64.b64encode(src)"),
        ("b'\\xff'", "base64.b32encode(src)"),
        ("b'\\xff'", "base64.b16encode(src)"),
        ("b'\\xff'", "base64.b85encode(src)"),
        ("b'\\xff'", "base64.a85encode(src)"),
        ("b'\\xff'", "base64.encodebytes(src)"),
        ("b'z'", "base64.a85decode(src)"),
    ];

    for (fill, call) in cases {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(LIMIT));
        let (_, event) = child.feed(&format!("{}{call}", SETUP.replace("{FILL}", fill)));
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{call}");
        // the worker raised rather than exiting, so it is still serving
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2), "{call}");
        child.shutdown();
    }
}

/// The input and output fit under the soft limit, but a second full input buffer would not.
#[test]
fn a85decode_custom_ignorechars_does_not_copy_input() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_max_memory(2_400_000));
    assert_eq!(
        child.feed_complete("import base64\nsrc = b'!!!!!|' * 166_666\nlen(base64.a85decode(src, ignorechars=b'|'))"),
        MontyObject::int(666_664)
    );
    child.shutdown();
}

/// A conversion that appends to, or frames, a buffer it filled exactly must
/// reserve that room before filling it. `Vec` doubles when it grows, so one
/// appended byte charges the session a second copy of the encoded output —
/// a burst the preflight never accounted for, and past the allocator's hard
/// ceiling with it.
///
/// Each size sits in the window where the preflight passes but the doubling
/// would not, so before the reservations every case exited the worker and the
/// client saw EOF instead of a turn-ending event.
#[test]
fn expanding_codecs_reserve_what_they_preflight() {
    // (max_memory, code, the length CPython gives for the same call)
    let cases = [
        // the Ascii85 `z` word, which is sized from the input's content
        (
            30 * 1024 * 1024,
            "import base64\nsrc = b'z' * 5_000_000\nlen(base64.a85decode(src))",
            20_000_000,
        ),
        // the trailing newline appended to an exactly filled base64 buffer
        (
            32 * 1024 * 1024,
            "import binascii\nsrc = b'\\xff' * 12_000_000\nlen(binascii.b2a_base64(src))",
            16_000_001,
        ),
        // quoted-printable, whose bound is not a fixed ratio of its input
        (
            48 * 1024 * 1024,
            "import binascii\nsrc = b'\\xff' * 11_000_000\nlen(binascii.b2a_qp(src))",
            33_879_998,
        ),
        // the `<~` / `~>` framing spliced onto both ends of the encoded output
        (
            32 * 1024 * 1024,
            "import base64\nsrc = b'\\xff' * 9_000_000\nlen(base64.a85encode(src, adobe=True))",
            11_250_004,
        ),
    ];

    for (limit, code, encoded_len) in cases {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(limit));
        assert_eq!(child.feed_complete(code), MontyObject::int(encoded_len), "{code}");
        child.shutdown();
    }
}

/// `b2a_qp`'s buffer is sized from what the input actually quotes, not from
/// the worst case every byte escaping.
///
/// Plain text encodes to a little over its own length, so bounding it at the
/// 3.125 bytes per byte that `b'\xff'` reaches would reject, at a third of the
/// budget it needs, an input the session has ample room for. Dots and newlines
/// expand only in position, so text full of them must not be charged as if
/// every one did.
#[test]
fn quoted_printable_is_sized_from_what_it_quotes() {
    let cases = [
        ("b'a' * 10_000_000", 10_266_666),
        // every dot starts a line and escapes; no newline expands
        ("b'.\\n' * 4_000_000", 16_000_000),
    ];
    for (src, encoded_len) in cases {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(32 * 1024 * 1024));
        let code = format!("import binascii\nsrc = {src}\nlen(binascii.b2a_qp(src))");
        assert_eq!(child.feed_complete(&code), MontyObject::int(encoded_len), "{src}");
        child.shutdown();
    }
}

/// A `Configure` carrying `max_memory`, which is what limits the worker.
fn configure_with_max_memory(bytes: u64) -> pb::Configure {
    pb::Configure {
        script_name: "main.py".to_owned(),
        limits: Some(pb::ResourceLimits {
            max_memory_bytes: Some(bytes),
            ..Default::default()
        }),
        type_check: false,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        assert_message_annotations: None,
        ..Default::default()
    }
}

#[test]
fn install_dependencies_is_rejected_but_session_survives() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    // The Monty sandbox has no host interpreter to install packages for, so it
    // refuses `InstallDependencies` with a recoverable error.
    child.send(pb::client_request::Kind::InstallDependencies(pb::InstallDependencies {
        requirements: vec!["numpy".to_owned()].into(),
    }));
    let error = expect_error(child.recv());
    assert_eq!(error.exc_type, "RuntimeError");
    assert_eq!(
        error.message.as_deref(),
        Some("dependency installation is only supported by the CPython worker")
    );
    // The session is intact: subsequent feeds still work.
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

// =============================================================================
// Type checking
// =============================================================================

/// Stubs reach ty with every feed and nothing else scans them, so a
/// `Configure` carrying deeply nested stubs is refused up front — whether the
/// parser would recurse on them or they merely build a deep AST.
#[test]
fn deeply_nested_type_check_stubs_are_rejected_on_configure() {
    let mut child = ChildProc::spawn();
    for stubs in [
        format!("x: '{}1{}'", "(".repeat(5000), ")".repeat(5000)),
        format!("x: {}", vec!["int"; 5000].join(" | ")),
    ] {
        child.send(pb::client_request::Kind::Configure(pb::Configure {
            type_check: true,
            type_check_stubs: Some(stubs),
            ..configure()
        }));
        assert_eq!(
            expect_refusal(child.recv()),
            "invalid type_check_stubs: Source is too deeply nested"
        );
    }
    child.create_repl();
    child.feed_complete("1 + 1");
    child.shutdown();
}

/// A script named like the worker's stubs file used to overwrite them and crash
/// the worker on a span underflow (#717); the feed now ends in an error instead.
#[test]
fn type_checked_script_named_like_stubs_file_is_rejected() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "repl_type_stubs.pyi".to_owned(),
        type_check: true,
        type_check_stubs: Some("x: int\n".to_owned()),
        ..configure()
    });
    let (_, event) = child.feed("from typing import TypeVar\nT = TypeVar('T");
    let error = expect_error(event);
    assert_eq!(
        error.message.as_deref(),
        Some(
            "protocol violation: type checker failed: \
             script `repl_type_stubs.pyi` collides with the type stubs file `repl_type_stubs.pyi`"
        )
    );
    child.shutdown();
}

/// The type checker parses with no nesting limit, so a source the compiler
/// will reject as too deeply nested must bypass it: the feed ends in the
/// compiler's SyntaxError, not a crash, and the session survives.
#[test]
fn type_checked_session_skips_the_checker_for_deeply_nested_source() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: None,
        type_check: true,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        assert_message_annotations: None,
        ..Default::default()
    });

    let (_, event) = child.feed(&format!("{}1{}", "(".repeat(200_000), ")".repeat(200_000)));
    let error = expect_error(event);
    assert_eq!(error.exc_type, "SyntaxError");
    assert_eq!(error.message.as_deref(), Some("Source is too deeply nested"));

    assert_eq!(child.feed_complete("1"), MontyObject::int(1));
    child.shutdown();
}

/// ty recurses once per AST level, and ruff builds arbitrarily deep ASTs from
/// flat source without recursing itself — annotations the compiler drops and
/// string annotations included. Each such feed ends in a SyntaxError before ty
/// runs, and the session survives.
#[test]
fn type_checked_session_rejects_deep_asts_from_flat_source() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        type_check: true,
        ..configure()
    });

    for source in [
        format!("x = {}", vec!["1"; 20_000].join("+")),
        format!("y = a{}", ".x".repeat(20_000)),
        format!("def f(a: {}) -> None: ...", vec!["int"; 5000].join(" | ")),
        format!("x: '{}' = 1", vec!["int"; 5000].join(" | ")),
    ] {
        let (_, event) = child.feed(&source);
        let error = expect_error(event);
        assert_eq!(error.exc_type, "SyntaxError");
        assert_eq!(error.message.as_deref(), Some("Source is too deeply nested"));
    }

    assert_eq!(child.feed_complete("1"), MontyObject::int(1));
    child.shutdown();
}

/// ruff parses a flat chain, or source it recovers from a syntax error in, to
/// an AST one level deeper per link. Dropping that AST recursed once per level
/// and overflowed the worker's stack; each feed now ends in a SyntaxError and
/// the session survives, whether or not the import scan and ty also parse it.
#[test]
fn session_survives_asts_too_deep_to_drop() {
    for type_check in [false, true] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(pb::Configure {
            type_check,
            ..configure()
        });

        for (source, message) in [
            (
                format!("import os\nx = 1{}", " + 1".repeat(400_000)),
                "Source is too deeply nested",
            ),
            (
                format!("{}a", "not a < ".repeat(400_000)),
                "Source is too deeply nested",
            ),
            (
                "eval('1' + '+1' * 400_000)".to_owned(),
                "Source is too deeply nested (<string>, line 1)",
            ),
        ] {
            let (_, event) = child.feed(&source);
            let error = expect_error(event);
            assert_eq!(error.exc_type, "SyntaxError");
            assert_eq!(error.message.as_deref(), Some(message));
        }

        assert_eq!(child.feed_complete("1"), MontyObject::int(1));
        child.shutdown();
    }
}

#[test]
fn type_checked_session_rejects_bad_snippets_and_remembers_good_ones() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: None,
        type_check: true,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        assert_message_annotations: None,
        ..Default::default()
    });

    let (_, event) = child.feed("x: int = 'not an int'");
    let pb::worker_event::Kind::TypingError(typing) = event else {
        panic!("expected TypingError, got {event:?}");
    };
    assert!(
        typing.diagnostics.contains("invalid-assignment"),
        "{}",
        typing.diagnostics
    );

    // a committed snippet becomes visible to later type checks
    assert_eq!(child.feed_complete("y = 1"), MontyObject::none());
    assert_eq!(child.feed_complete("y + 1"), MontyObject::int(2));

    // ... and the rejected snippet was never committed
    let (_, event) = child.feed("x");
    let pb::worker_event::Kind::TypingError(_) = event else {
        panic!("expected TypingError for undefined x, got {event:?}");
    };
    child.shutdown();
}

/// The format is chosen on `Configure` because rendering happens in the worker
/// — only the rendered text crosses the wire, so a client that wants anything
/// other than `full` has to ask before the check runs.
#[test]
fn type_check_format_selects_the_rendering() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        type_check: true,
        type_check_format: pb::TypeCheckFormat::Concise.into(),
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        ..Default::default()
    });

    let (_, event) = child.feed("x: int = 'not an int'");
    let pb::worker_event::Kind::TypingError(typing) = event else {
        panic!("expected TypingError, got {event:?}");
    };
    // one line per diagnostic, with no `-->` source snippet as `full` has
    assert_eq!(
        typing.diagnostics,
        "main.py:1:10: error[invalid-assignment] Object of type `Literal[\"not an int\"]` is not assignable to `int`\n"
    );
    child.shutdown();
}

#[test]
fn reset_releases_type_checker_memory() {
    assert_reset_releases_type_checker_memory(ChildProc::spawn());
}

/// The warm checker is charged to the worker baseline, and rebuilt after each
/// type-checked session, without ever counting against a session's `max_memory`.
#[test]
fn reset_releases_prewarm_type_checker_memory() {
    assert_reset_releases_type_checker_memory(ChildProc::spawn_warm());
}

/// Alternates small-budget sessions with a type-checked one in a single child.
fn assert_reset_releases_type_checker_memory(mut child: ChildProc) {
    let program = format!("def f(a: int, b: int) -> None:\n    pass\n{}", "f(1, 2)\n".repeat(900));

    for _ in 0..3 {
        child.create_repl_with(configure_with_max_memory(4_000_000));
        assert_eq!(child.feed_complete("x = 1"), MontyObject::none());

        child.send(pb::client_request::Kind::Reset(pb::Reset {}));
        assert!(matches!(child.recv(), pb::worker_event::Kind::Ok(_)));

        child.create_repl_with(pb::Configure {
            type_check: true,
            ..configure()
        });
        assert_eq!(child.feed_complete(&program), MontyObject::none());

        child.send(pb::client_request::Kind::Reset(pb::Reset {}));
        assert!(matches!(child.recv(), pb::worker_event::Kind::Ok(_)));

        child.create_repl_with(configure_with_max_memory(4_000_000));
        assert_eq!(child.feed_complete("x = 1"), MontyObject::none());

        child.send(pb::client_request::Kind::Reset(pb::Reset {}));
        assert!(matches!(child.recv(), pb::worker_event::Kind::Ok(_)));

        // A small allocation budget must still reject Python allocations after each reset.
        child.create_repl_with(configure_with_max_memory(1_000_000));
        assert_eq!(child.feed_complete("x = 1"), MontyObject::none());
        let (_, event) = child.feed("'x' * 2_000_000");
        assert_eq!(expect_error(event).exc_type, "MemoryError");

        child.send(pb::client_request::Kind::Reset(pb::Reset {}));
        assert!(matches!(child.recv(), pb::worker_event::Kind::Ok(_)));
    }

    child.shutdown();
}

/// Security-critical: after `Reset`, the next session must not resolve the previous
/// session's script or stubs, including nested and normalized script paths.
/// Both sessions use the same worker so a fresh worker cannot hide retained state.
#[test]
fn reset_isolates_type_check_state_from_the_next_session() {
    assert_reset_isolates_type_check_state(ChildProc::spawn());
}

/// A warm worker hands its checker to the first type-checked session and builds a fresh one
/// after it, so the same isolation holds.
#[test]
fn reset_isolates_warm_type_check_state_from_the_next_session() {
    assert_reset_isolates_type_check_state(ChildProc::spawn_warm());
}

/// A warm checker's builtins are charged to the worker baseline, so a type-checked
/// session runs within a 2 MB budget, which still rejects a large allocation, for
/// the rebuilt checker too.
#[test]
fn prewarm_type_checker_is_outside_session_memory() {
    let mut child = ChildProc::spawn_warm();
    for _ in 0..2 {
        child.create_repl_with(pb::Configure {
            type_check: true,
            ..configure_with_max_memory(2_000_000)
        });
        assert_eq!(
            child.feed_complete("x = 'a b'.split()\ny = 'x' * 500_000\nlen(x)"),
            MontyObject::int(2)
        );
        let (_, event) = child.feed("z = 'x' * 3_000_000");
        assert_eq!(expect_error(event).exc_type, "MemoryError");
        child.send(pb::client_request::Kind::Reset(pb::Reset {}));
        assert!(matches!(child.recv(), pb::worker_event::Kind::Ok(_)));
    }
    child.shutdown();
}

/// Probes, in one child, that each session's script and stubs are gone after `Reset`.
fn assert_reset_isolates_type_check_state(mut child: ChildProc) {
    // (script_name of session A, module path session B tries to import)
    let cases = [
        ("a.py", "a"),
        ("sub/nested.py", "sub.nested"),
        ("../escape.py", "escape"),
        ("/abs.py", "abs"),
    ];
    for (script_name, module) in cases {
        // Session A: commits one snippet and carries stubs.
        child.create_repl_with(pb::Configure {
            script_name: script_name.to_owned(),
            type_check: true,
            type_check_stubs: Some("STUB_SECRET: int = 0".to_owned()),
            type_check_format: pb::TypeCheckFormat::Concise.into(),
            monty_version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol_version: PROTOCOL_VERSION,
            ..Default::default()
        });
        assert_eq!(child.feed_complete("LEAKY = 'hunter2'"), MontyObject::none());

        child.send(pb::client_request::Kind::Reset(pb::Reset {}));
        let pb::worker_event::Kind::Ok(_) = child.recv() else {
            panic!("expected Ok for Reset");
        };

        // An untyped session in between: a warm worker keeps its checker across one,
        // which must not carry session A's files along.
        child.create_repl();
        assert_eq!(child.feed_complete("x = 1"), MontyObject::none());
        child.send(pb::client_request::Kind::Reset(pb::Reset {}));
        let pb::worker_event::Kind::Ok(_) = child.recv() else {
            panic!("expected Ok for Reset");
        };

        // Session B, same process: everything session A wrote must be gone.
        child.create_repl_with(pb::Configure {
            script_name: "b.py".to_owned(),
            type_check: true,
            type_check_format: pb::TypeCheckFormat::Concise.into(),
            monty_version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol_version: PROTOCOL_VERSION,
            ..Default::default()
        });
        let mut probe = |code: String| {
            let (_, mut event) = child.feed(&code);
            // a host module name is asked about once; the stubs are declined here
            if matches!(&event, pb::worker_event::Kind::OsCall(call) if call.call_id == IMPORT_STUBS_CALL_ID) {
                let reply = pb::ext_function_result::Kind::NotHandled(pb::Unit {});
                event = child.resume_call(IMPORT_STUBS_CALL_ID, reply).1;
            }
            let pb::worker_event::Kind::TypingError(typing) = event else {
                panic!("expected TypingError for {code:?} after {script_name:?}, got {event:?}");
            };
            typing.diagnostics
        };
        assert_eq!(
            probe(format!("from {module} import LEAKY")),
            format!("b.py:1:6: error[import-not-found] Cannot resolve imported module `{module}`\n"),
        );
        assert_eq!(
            probe("from repl_type_stubs import STUB_SECRET".to_owned()),
            "b.py:1:6: error[import-not-found] Cannot resolve imported module `repl_type_stubs`\n",
        );
        // The new session can still check and execute valid code.
        assert_eq!(child.feed_complete("x: int = 1\nx"), MontyObject::int(1));

        // back to unconfigured for the next case
        child.send(pb::client_request::Kind::Reset(pb::Reset {}));
        let pb::worker_event::Kind::Ok(_) = child.recv() else {
            panic!("expected Ok for the trailing Reset");
        };
    }
    child.shutdown();
}

/// The rendering choice lives in the dump envelope, so a session restored into
/// a fresh worker keeps reporting diagnostics the way its client asked for.
#[test]
fn type_check_format_survives_dump_and_load() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        type_check: true,
        type_check_format: pb::TypeCheckFormat::Concise.into(),
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        ..Default::default()
    });
    assert_eq!(child.feed_complete("y = 1"), MontyObject::none());
    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
        panic!("expected DumpResult");
    };
    drop(child);

    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let pb::worker_event::Kind::Ok(_) = fresh.recv() else {
        panic!("expected Ok for Load");
    };
    let (_, event) = fresh.feed("x: int = 'not an int'");
    let pb::worker_event::Kind::TypingError(typing) = event else {
        panic!("expected TypingError after Load, got {event:?}");
    };
    assert_eq!(
        typing.diagnostics,
        "main.py:1:10: error[invalid-assignment] Object of type `Literal[\"not an int\"]` is not assignable to `int`\n"
    );
    fresh.shutdown();
}

// =============================================================================
// Dump / Load (cross-process resume)
// =============================================================================

#[test]
fn dump_then_load_into_fresh_worker_resumes() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    assert_eq!(child.feed_complete("base = 40"), MontyObject::none());

    // suspend at an external function call
    let (_, event) = child.feed("ext()");
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    assert_eq!(call.function_name, "ext");

    // dump the suspended state, then kill this worker outright
    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
        panic!("expected DumpResult");
    };
    assert!(!dump.state.is_empty());
    drop(child); // SIGKILL via Drop

    // a fresh worker restores the dump and re-announces the suspension
    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let (_, event) = fresh.recv_turn();
    let pb::worker_event::Kind::FunctionCall(restored) = event else {
        panic!("expected re-emitted FunctionCall after Load, got {event:?}");
    };
    assert_eq!(restored.function_name, "ext");
    assert_eq!(restored.call_id, call.call_id);

    let (_, event) = fresh.resume_return(restored.call_id, MontyObject::int(2));
    assert_eq!(expect_complete(event), MontyObject::int(2));
    // session globals survived the round trip through the dump
    assert_eq!(fresh.feed_complete("base + 2"), MontyObject::int(42));
    fresh.shutdown();
}

#[test]
fn type_check_state_survives_dump_and_load() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: None,
        type_check: true,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        assert_message_annotations: None,
        ..Default::default()
    });
    // a committed snippet that later feeds must see through the dump
    assert_eq!(child.feed_complete("y = 1"), MontyObject::none());
    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
        panic!("expected DumpResult");
    };
    drop(child);

    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let pb::worker_event::Kind::Ok(_) = fresh.recv() else {
        panic!("expected Ok for Load");
    };
    // type-check enforcement survived the dump...
    let (_, event) = fresh.feed("x: int = 'not an int'");
    let pb::worker_event::Kind::TypingError(_) = event else {
        panic!("expected TypingError after Load, got {event:?}");
    };
    // ... and so did the stubs committed before it
    assert_eq!(fresh.feed_complete("y + 1"), MontyObject::int(2));
    fresh.shutdown();
}

#[test]
fn assert_annotation_option_survives_dump_and_load() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: None,
        type_check: false,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        // 0 = annotations off on the wire.
        assert_message_annotations: Some(0),
        ..Default::default()
    });
    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
        panic!("expected DumpResult");
    };
    drop(child);

    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let pb::worker_event::Kind::Ok(_) = fresh.recv() else {
        panic!("expected Ok for Load");
    };

    let (_, event) = fresh.feed("assert 1 == 2");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "AssertionError");
    assert_eq!(error.message, None);
    fresh.shutdown();
}

#[test]
fn assert_annotation_custom_limit_survives_dump_and_load() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: None,
        type_check: false,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        // Non-zero = annotations on, truncating operand reprs to N chars.
        assert_message_annotations: Some(6),
        ..Default::default()
    });
    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
        panic!("expected DumpResult");
    };
    drop(child);

    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let pb::worker_event::Kind::Ok(_) = fresh.recv() else {
        panic!("expected Ok for Load");
    };

    let (_, event) = fresh.feed("assert 'abcdefghij' == ''");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "AssertionError");
    assert_eq!(error.message.as_deref(), Some("assert 'abcde… == ''"));
    fresh.shutdown();
}

// =============================================================================
// Protocol violations and crashes
// =============================================================================

#[test]
fn protocol_violations_keep_the_worker_alive() {
    let mut child = ChildProc::spawn();

    // feed without a session
    let (_, event) = child.feed("1 + 1");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "RuntimeError");
    assert!(error.message.unwrap().starts_with("protocol violation"));

    // the worker is still usable
    child.create_repl();

    // double create
    child.send(pb::client_request::Kind::Configure(pb::Configure {
        script_name: "again.py".to_owned(),
        limits: None,
        type_check: false,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        assert_message_annotations: None,
        ..Default::default()
    }));
    let error = expect_error(child.recv());
    assert!(error.message.unwrap().contains("already exists"));

    // resume with a bogus call id while suspended
    let (_, event) = child.feed("missing()");
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    let (_, event) = child.resume_return(call.call_id + 1, MontyObject::int(0));
    let error = expect_error(event);
    assert!(error.message.unwrap().starts_with("protocol violation"));

    // ... and the suspension is still resumable correctly
    let (_, event) = child.resume_call(
        call.call_id,
        pb::ext_function_result::Kind::NotFound("missing".to_owned()),
    );
    assert_eq!(expect_error(event).exc_type, "NameError");
    child.shutdown();
}

/// Builds a `Configure` with an explicit protocol version, for the version
/// checks below.
fn configure_with_protocol_version(protocol_version: u32, monty_version: &str) -> pb::Configure {
    pb::Configure {
        script_name: "main.py".to_owned(),
        limits: None,
        type_check: false,
        type_check_stubs: None,
        monty_version: monty_version.to_owned(),
        protocol_version,
        assert_message_annotations: None,
        ..Default::default()
    }
}

/// Asserts the worker rejected the session and exited non-zero, returning the
/// fatal message.
fn expect_fatal_exit(mut child: ChildProc) -> String {
    let message = match child.recv() {
        pb::worker_event::Kind::FatalError(fatal) => fatal.message,
        other => panic!("expected FatalError, got {other:?}"),
    };
    let status = child.child.wait().expect("wait");
    assert_eq!(status.code(), Some(4));
    // disarm Drop's kill — already exited
    let _ = child.child.kill();
    message
}

/// A client speaking a protocol this build does not serve must be rejected
/// before any session exists, and told the range so it can downgrade — there
/// is no handshake to discover it from.
#[test]
fn unsupported_protocol_version_on_create_is_a_fatal_error() {
    let mut child = ChildProc::spawn();
    child.send(pb::client_request::Kind::Configure(configure_with_protocol_version(
        PROTOCOL_VERSION + 1,
        env!("CARGO_PKG_VERSION"),
    )));
    let message = expect_fatal_exit(child);
    assert!(
        message.contains(&format!("unsupported protocol version {}", PROTOCOL_VERSION + 1)),
        "message should name the rejected version: {message}"
    );
    // Spelled out rather than taken from `check_protocol_version`, so rewording
    // the refusal a client actually reads fails here.
    let supported = if MIN_SUPPORTED_PROTOCOL_VERSION == PROTOCOL_VERSION {
        format!("server supports protocol version {PROTOCOL_VERSION}")
    } else {
        format!("server supports protocol versions {MIN_SUPPORTED_PROTOCOL_VERSION} to {PROTOCOL_VERSION}")
    };
    assert!(
        message.contains(&supported),
        "message should name the supported range: {message}"
    );
    // Ahead of the range, so the client is on the wrong version rather than behind.
    assert!(
        message.contains("make sure you are using the correct client version"),
        "message should point at the client version: {message}"
    );
}

/// Zero means the client declared nothing — it predates the field, or is not a
/// monty client. Without in-band negotiation it cannot be assumed compatible.
#[test]
fn undeclared_protocol_version_is_a_fatal_error() {
    let mut child = ChildProc::spawn();
    child.send(pb::client_request::Kind::Configure(configure_with_protocol_version(
        0,
        env!("CARGO_PKG_VERSION"),
    )));
    let message = expect_fatal_exit(child);
    assert!(
        message.contains("unsupported protocol version 0"),
        "message should name the rejected version: {message}"
    );
    // Below the range, so the client needs to move forward.
    assert!(
        message.contains("try updating to a newer client version"),
        "message should tell the client to update: {message}"
    );
}

/// Clients below protocol 9 receive only the original sequential byte-write operations.
#[test]
fn legacy_binary_writes_remain_sequential() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_protocol_version(8, env!("CARGO_PKG_VERSION")));
    let (_, event) = child.feed("f = open('/file', 'wb')\nf.write(b'abc')\nf.write(b'def')\nf.tell()");
    let event = resume_binary_open(&mut child, event);
    let event = resume_legacy_append(&mut child, event, b"abc");
    let event = resume_legacy_append(&mut child, event, b"def");
    assert_eq!(expect_complete(event), MontyObject::int(6));
    child.shutdown();
}

/// Unsupported binary update mode fails before the host receives an opening call.
#[test]
fn legacy_binary_update_is_rejected_before_open() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_protocol_version(8, env!("CARGO_PKG_VERSION")));
    for mode in ["w+b", "wb+"] {
        let (_, event) = child.feed(&format!("open('/file', '{mode}')"));
        let error = expect_error(event);
        assert_eq!(error.exc_type, "NotImplementedError");
        assert_eq!(
            error.message.as_deref(),
            Some("binary update mode requires positional filesystem writes")
        );
    }
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
    child.shutdown();
}

/// Rejected overwrites and gaps leave the tracked EOF available for a later append.
#[test]
fn legacy_binary_writes_away_from_eof_are_rejected() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_protocol_version(8, env!("CARGO_PKG_VERSION")));
    let (_, event) = child.feed("f = open('/file', 'wb')\nf.write(b'abc')");
    let event = resume_binary_open(&mut child, event);
    let event = resume_legacy_append(&mut child, event, b"abc");
    assert_eq!(expect_complete(event), MontyObject::int(3));
    for offset in [0, 100] {
        let (_, event) = child.feed(&format!("f.seek({offset})\nf.write(b'x')"));
        let error = expect_error(event);
        assert_eq!(error.exc_type, "NotImplementedError");
        assert_eq!(
            error.message.as_deref(),
            Some("writing away from EOF requires positional filesystem writes")
        );
        assert_eq!(child.feed_complete("f.tell()"), MontyObject::int(offset));
        assert_eq!(child.feed_complete("f.write(b'')"), MontyObject::int(0));
        assert_eq!(child.feed_complete("f.tell()"), MontyObject::int(offset));
    }
    let (_, event) = child.feed("f.seek(3)\nf.write(b'd')");
    let event = resume_legacy_append(&mut child, event, b"d");
    assert_eq!(expect_complete(event), MontyObject::int(1));
    child.shutdown();
}

#[test]
fn legacy_binary_write_capability_overrides_loaded_snapshots() {
    assert_restored_binary_write(9, 8, false);
    assert_restored_binary_write(9, 8, true);
}

#[test]
fn modern_binary_write_capability_overrides_loaded_snapshots() {
    assert_restored_binary_write(8, 9, false);
    assert_restored_binary_write(8, 9, true);
}

/// A legacy client must never receive a new operation re-emitted by Load.
#[test]
fn legacy_hosts_refuse_snapshots_pending_positional_file_io() {
    for code in ["open('/file', 'w+b')", "open('/file', 'wb').write(b'x')"] {
        let mut child = ChildProc::spawn();
        child.create_repl();
        let (_, mut event) = child.feed(code);
        if code.contains("'wb'") {
            event = resume_binary_open(&mut child, event);
        }
        assert!(matches!(event, pb::worker_event::Kind::OsCall(_)));
        child.send(pb::client_request::Kind::Dump(pb::Dump {}));
        let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
            panic!("expected DumpResult");
        };
        child.shutdown();
        let mut fresh = ChildProc::spawn();
        fresh.create_repl_with(configure_with_protocol_version(8, env!("CARGO_PKG_VERSION")));
        fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
        let error = expect_error(fresh.recv());
        assert!(
            error
                .message
                .unwrap()
                .contains("snapshot requires positional filesystem writes")
        );
        assert_eq!(fresh.feed_complete("1 + 1"), MontyObject::int(2));
        fresh.shutdown();
    }
}

/// Services only the legacy Open request; the host returns no native descriptor.
fn resume_binary_open(child: &mut ChildProc, event: pb::worker_event::Kind) -> pb::worker_event::Kind {
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected Open, got {event:?}");
    };
    assert!(matches!(&call.call, Some(pb::os_call::Call::Open(args)) if args.mode == "wb"));
    let (_, event) = child.resume_return(
        call.call_id,
        MontyObject::file_handle(MontyFileHandle {
            path: "/file".to_owned(),
            mode: FileMode::Write(true),
            position: 0,
        }),
    );
    event
}

/// A legacy-only host rejects every operation other than AppendBytes here.
fn resume_legacy_append(
    child: &mut ChildProc,
    event: pb::worker_event::Kind,
    expected: &[u8],
) -> pb::worker_event::Kind {
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected AppendBytes, got {event:?}");
    };
    let Some(pb::os_call::Call::AppendBytes(args)) = &call.call else {
        panic!("expected AppendBytes, got {call:?}");
    };
    assert_eq!(args.path, "/file");
    assert_eq!(args.data.as_slice(), expected);
    child
        .resume_return(call.call_id, MontyObject::int(i64::try_from(expected.len()).unwrap()))
        .1
}

/// Both idle sessions and suspended executors adopt the restoring host's capability.
fn assert_restored_binary_write(producer: u32, consumer: u32, suspended: bool) {
    let mut child = ChildProc::spawn();
    child.create_repl_with(configure_with_protocol_version(producer, env!("CARGO_PKG_VERSION")));
    let code = if suspended {
        "f = open('/file', 'wb')\ncheckpoint()\nf.write(b'abc')"
    } else {
        "f = open('/file', 'wb')"
    };
    let (_, event) = child.feed(code);
    let event = resume_binary_open(&mut child, event);
    assert!(if suspended {
        matches!(event, pb::worker_event::Kind::FunctionCall(_))
    } else {
        matches!(event, pb::worker_event::Kind::Complete(_))
    });
    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    let pb::worker_event::Kind::DumpResult(dump) = child.recv() else {
        panic!("expected DumpResult");
    };
    child.shutdown();
    let mut fresh = ChildProc::spawn();
    fresh.create_repl_with(configure_with_protocol_version(consumer, env!("CARGO_PKG_VERSION")));
    fresh.send(pb::client_request::Kind::Load(pb::Load { state: dump.state }));
    let event = fresh.recv();
    let event = if suspended {
        let pb::worker_event::Kind::FunctionCall(call) = event else {
            panic!("expected checkpoint")
        };
        fresh.resume_return(call.call_id, MontyObject::none()).1
    } else {
        assert!(matches!(event, pb::worker_event::Kind::Ok(_)));
        fresh.feed("f.write(b'abc')").1
    };
    let event = if consumer < 9 {
        resume_legacy_append(&mut fresh, event, b"abc")
    } else {
        let pb::worker_event::Kind::OsCall(call) = event else {
            panic!("expected WriteBytesAt")
        };
        let Some(pb::os_call::Call::WriteBytesAt(args)) = &call.call else {
            panic!("expected WriteBytesAt")
        };
        assert_eq!(args.offset, 0);
        assert_eq!(args.data.as_slice(), b"abc");
        fresh.resume_return(call.call_id, MontyObject::int(3)).1
    };
    assert_eq!(expect_complete(event), MontyObject::int(3));
    fresh.shutdown();
}

/// The oldest served version still works: the point of a bump is to refuse a
/// peer that would silently drop a field, not to close the migration window on
/// clients that never send one.
#[test]
fn oldest_supported_protocol_version_is_accepted() {
    let mut child = ChildProc::spawn();
    child.send(pb::client_request::Kind::Configure(configure_with_protocol_version(
        MIN_SUPPORTED_PROTOCOL_VERSION,
        env!("CARGO_PKG_VERSION"),
    )));
    assert!(
        matches!(child.recv(), pb::worker_event::Kind::Ok(_)),
        "a client one version behind must still be served"
    );
    child.shutdown();
}

/// The package version is informational: a client from a different build is
/// served as long as its protocol version is one this build speaks.
#[test]
fn differing_package_version_is_accepted() {
    let mut child = ChildProc::spawn();
    child.send(pb::client_request::Kind::Configure(configure_with_protocol_version(
        PROTOCOL_VERSION,
        "0.0.0-not-a-real-version",
    )));
    assert!(
        matches!(child.recv(), pb::worker_event::Kind::Ok(_)),
        "a mismatched package version must not end the session"
    );
    child.shutdown();
}

#[test]
fn garbage_stdin_is_a_fatal_error() {
    let mut child = ChildProc::spawn();
    // valid length prefix followed by a truncated stream: the worker reads a
    // mangled frame and must bail out with FatalError + EX_PROTOCOL
    let raw = &mut child.writer;
    raw.write_all(&[0xFF, 0xFF, 0xFF, 0x7F]).unwrap();
    raw.flush().unwrap();
    drop_stdin(&mut child);

    match child.recv() {
        pb::worker_event::Kind::FatalError(fatal) => assert!(fatal.message.contains("malformed request frame")),
        other => panic!("expected FatalError, got {other:?}"),
    }
    let status = child.child.wait().expect("wait");
    assert_eq!(status.code(), Some(76)); // EX_PROTOCOL
    // disarm Drop's kill — already exited
    let _ = child.child.kill();
}

#[test]
fn killed_worker_is_detected_as_eof() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    // run forever (no limits), then kill the worker mid-execution
    child.send(pb::client_request::Kind::Feed(pb::Feed {
        code: "while True:\n    pass".to_owned(),
        inputs: vec![].into(),
        values: None,
        skip_type_check: false,
        cwd: "/".to_owned(),
        async_functions: Vec::new().into(),
        stream_async_calls: false,
        resolve_type_check_imports: false,
    }));
    thread::sleep(Duration::from_millis(200));
    child.child.kill().expect("kill");

    // the client observes EOF (or a truncated frame), never a hang
    match child.reader.read::<pb::WorkerEvent>() {
        Ok(None) | Err(FrameError::Truncated | FrameError::Io(_)) => {}
        other => panic!("expected EOF after kill, got {other:?}"),
    }
    let status = child.child.wait().expect("wait");
    assert!(!status.success());
}

#[test]
fn reset_returns_worker_to_idle_for_reuse() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    assert_eq!(child.feed_complete("x = 1"), MontyObject::none());
    child.send(pb::client_request::Kind::Reset(pb::Reset {}));
    let pb::worker_event::Kind::Ok(_) = child.recv() else {
        panic!("expected Ok for Reset");
    };
    // a fresh session has none of the previous session's state
    child.create_repl();
    let (_, event) = child.feed("x");
    let pb::worker_event::Kind::NameLookup(lookup) = event else {
        panic!("expected NameLookup for undefined x, got {event:?}");
    };
    assert_eq!(lookup.name, "x");
    child.shutdown();
}

/// Closes the child's stdin without dropping the rest of the harness.
fn drop_stdin(_child: &mut ChildProc) {
    // ChildProc owns ChildStdin; nothing to do — the test just stops
    // writing. Present for readability at call sites.
}

#[test]
fn slice_assignment_rejects_large_replacement_without_killing_worker() {
    for code in ["a = []\na[:] = range(1_000_000)", "a = [None] * 40_000\na[:0] = a"] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(1024 * 1024));
        let (_, event) = child.feed(code);
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{code}");
        assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
        child.shutdown();
    }
}

/// A suspended generator's saved locals stay charged to `max_memory`, directly
/// or behind a `yield from`, so holding many of them raises `MemoryError`.
#[test]
fn suspended_generators_remain_charged_to_memory_limit() {
    for definition in [
        "def generate(arg):\n    yield arg",
        "def inner(arg):\n    yield arg\ndef generate(arg):\n    yield from inner(arg)",
    ] {
        let mut child = ChildProc::spawn();
        child.create_repl_with(configure_with_max_memory(1024 * 1024));
        let (_, event) = child.feed(&format!(
            "{definition}\ngenerators = []\nfor _ in range(1000):\n    g = generate([None] * 10000)\n    next(g)\n    generators.append(g)"
        ));
        assert_eq!(expect_error(event).exc_type, "MemoryError", "{definition}");
        assert_eq!(
            child.feed_complete("generators = None\ng = None\n1 + 1"),
            MontyObject::int(2)
        );
        child.shutdown();
    }
}
