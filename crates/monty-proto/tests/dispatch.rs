//! In-process tests of the buffered per-turn entry point [`dispatch_frame`].
//!
//! This is the exact path a wasm Web Worker drives — framed request in, framed
//! events out — minus the FFI memory marshalling, so it round-trips the whole
//! `Worker` state machine over the message-based transport without any wasm
//! toolchain.

use monty::{Dump, MIN_SUPPORTED_DUMP_VERSION, MontyRepl, ReplProgress, SessionRef, dump};
use monty_proto::{
    FrameReader, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, WireArena, WireFunctionCall, named_values_to_proto,
    pb::{
        self,
        worker_event::Kind::{DumpResult, ResolveFutures, StreamedCalls},
    },
    worker::{HandleOutcome, Worker, dispatch_frame},
    write_frame,
};
use monty_types::{
    CompileOptions, ExcType, ExecutionClock, IMPORT_STUBS_CALL_ID, MONTY_VERSION, MontyException, MontyObject,
    MontyUuid, NamedValues, PrintWriter, ResourceLimits, ResourceTracker, unstable,
};

/// Starts a feed with `f` already bound, leaving the worker at its first external call.
fn start_external_call(worker: &mut Worker, code: &str) -> WireFunctionCall {
    create_repl(worker);
    let inputs = NamedValues::from(vec![("f".to_owned(), MontyObject::function("f".to_owned(), None))]);
    let (inputs, values) = named_values_to_proto(inputs);
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: code.to_owned(),
        inputs,
        values: Some(values),
        skip_type_check: false,
        cwd: "/".to_owned(),
        async_functions: Vec::new().into(),
        stream_async_calls: false,
        resolve_type_check_imports: false,
    }));
    let (bytes, _) = dispatch_frame(worker, &request);
    let (_, event) = split_turn(&bytes);
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected call, got {event:?}")
    };
    call
}

/// Constructs one settled or malformed future reply without bypassing wire validation.
fn future_reply(call_id: u32, kind: pb::ext_function_result::Kind) -> pb::FutureResult {
    pb::FutureResult {
        call_id,
        result: Some(pb::ExtFunctionResult { kind: Some(kind) }),
    }
}

#[test]
fn error_replies_report_the_remaining_suspension() {
    let mut worker = Worker::default();
    let call = start_external_call(&mut worker, "f(); 1 / 0");
    let resume = |call_id| {
        frame_request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id,
            result: Some(pb::ExtFunctionResult {
                kind: Some(pb::ext_function_result::Kind::ReturnValue(0)),
            }),
            values: Some(arena(MontyObject::none())),
        }))
    };
    for (call_id, suspended) in [(call.call_id + 1, true), (call.call_id, false)] {
        let (bytes, outcome) = dispatch_frame(&mut worker, &resume(call_id));
        assert_eq!(outcome, HandleOutcome::Continue);
        let event = FrameReader::new(bytes.as_slice())
            .read::<pb::WorkerEvent>()
            .unwrap()
            .unwrap();
        assert!(matches!(event.kind, Some(pb::worker_event::Kind::Error(_))));
        assert_eq!(event.feed_suspended, Some(suspended));
    }
    let (_, event) = feed(&mut worker, "1 + 1");
    assert_eq!(expect_complete(event), MontyObject::int(2));
}

/// A `ResumeFutures` whose arena holds `value` at index 0, the root every
/// `ReturnValue(0)` reply names.
fn resume_futures(results: Vec<pb::FutureResult>, value: MontyObject) -> pb::ResumeFutures {
    pb::ResumeFutures {
        native_cancel: None,
        results: results.into(),
        values: Some(WireArena::new(unstable::into_graph_parts(value).0)),
    }
}

/// A one-node arena holding `value` at index 0.
fn arena(value: MontyObject) -> WireArena {
    WireArena::new(unstable::into_graph_parts(value).0)
}

/// Each eager reply advances directly to the next call or completion.
#[test]
fn allow_eager_await_uses_one_reply_per_call() {
    let mut worker = Worker::default();
    let mut call = start_external_call(&mut worker, "a = await f()\nb = await f()\na + b");
    for n in [10, 20] {
        assert!(call.allow_eager_await);
        let request = frame_request(pb::client_request::Kind::ResumeFutures(resume_futures(
            vec![future_reply(
                call.call_id,
                pb::ext_function_result::Kind::ReturnValue(0),
            )],
            MontyObject::int(n),
        )));
        let (bytes, outcome) = dispatch_frame(&mut worker, &request);
        assert_eq!(outcome, HandleOutcome::Continue);
        let (_, event) = split_turn(&bytes);
        if n == 10 {
            let pb::worker_event::Kind::FunctionCall(next) = event else {
                panic!("expected next call, got {event:?}")
            };
            call = next;
        } else {
            assert_eq!(expect_complete(event), MontyObject::int(30));
        }
    }
}

/// Invalid eager replies leave the suspension available for a valid retry.
#[test]
fn allow_eager_await_rejects_malformed_replies() {
    let mut worker = Worker::default();
    let call = start_external_call(&mut worker, "await f()");
    assert!(call.allow_eager_await);
    let value = pb::ext_function_result::Kind::ReturnValue(0);
    for results in [
        vec![],
        vec![future_reply(call.call_id + 1, value.clone())],
        vec![
            future_reply(call.call_id, value.clone()),
            future_reply(call.call_id, value.clone()),
        ],
        vec![future_reply(
            call.call_id,
            pb::ext_function_result::Kind::Future(call.call_id),
        )],
        vec![future_reply(
            call.call_id,
            pb::ext_function_result::Kind::NotFound("f".to_owned()),
        )],
        vec![pb::FutureResult {
            call_id: call.call_id,
            result: None,
        }],
    ] {
        let request = frame_request(pb::client_request::Kind::ResumeFutures(resume_futures(
            results,
            MontyObject::int(42),
        )));
        let (bytes, outcome) = dispatch_frame(&mut worker, &request);
        assert_eq!(outcome, HandleOutcome::Continue);
        assert!(matches!(split_turn(&bytes).1, pb::worker_event::Kind::Error(_)));
    }
    let request = frame_request(pb::client_request::Kind::ResumeFutures(resume_futures(
        vec![future_reply(call.call_id, value)],
        MontyObject::int(42),
    )));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert_eq!(expect_complete(split_turn(&bytes).1), MontyObject::int(42));
}

/// Older hosts can ignore the hint; calls without the hint reject the new reply sequence.
#[test]
fn allow_eager_await_preserves_legacy_replies() {
    let mut worker = Worker::default();
    let call = start_external_call(&mut worker, "await f()");
    let request = frame_request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
        call_id: call.call_id,
        result: Some(pb::ExtFunctionResult {
            kind: Some(pb::ext_function_result::Kind::Future(call.call_id)),
        }),
        values: None,
    }));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert!(matches!(
        split_turn(&bytes).1,
        pb::worker_event::Kind::ResolveFutures(_)
    ));
    let value = pb::ext_function_result::Kind::ReturnValue(0);
    let request = frame_request(pb::client_request::Kind::ResumeFutures(resume_futures(
        vec![future_reply(call.call_id, value.clone())],
        MontyObject::int(42),
    )));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert_eq!(expect_complete(split_turn(&bytes).1), MontyObject::int(42));

    let mut worker = Worker::default();
    let call = start_external_call(&mut worker, "f()");
    assert!(!call.allow_eager_await);
    let request = frame_request(pb::client_request::Kind::ResumeFutures(resume_futures(
        vec![future_reply(call.call_id, value.clone())],
        MontyObject::int(42),
    )));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert!(matches!(split_turn(&bytes).1, pb::worker_event::Kind::Error(_)));
    let request = frame_request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
        call_id: call.call_id,
        result: Some(pb::ExtFunctionResult { kind: Some(value) }),
        values: Some(arena(MontyObject::int(42))),
    }));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert_eq!(expect_complete(split_turn(&bytes).1), MontyObject::int(42));
}

/// Frames one request the way a host transport would before posting it.
fn frame_request(kind: pb::client_request::Kind) -> Vec<u8> {
    let mut buf = Vec::new();
    write_frame(
        &mut buf,
        &pb::ClientRequest {
            kind: Some(kind),
            traceparent: None,
        },
    )
    .expect("framing a request never fails");
    buf
}

/// Decodes every framed event in a turn's reply buffer.
fn decode_events(bytes: &[u8]) -> Vec<pb::worker_event::Kind> {
    let mut reader = FrameReader::new(bytes);
    let mut events = Vec::new();
    while let Some(event) = reader.read::<pb::WorkerEvent>().expect("reply frames decode") {
        if matches!(event.kind, Some(pb::worker_event::Kind::TypingError(_))) {
            assert_eq!(event.feed_suspended, Some(false));
        }
        events.push(event.kind.expect("event has a kind"));
    }
    events
}

/// Splits a turn's events into the streamed `Print`s and the single
/// turn-ending event.
fn split_turn(bytes: &[u8]) -> (Vec<pb::Print>, pb::worker_event::Kind) {
    let mut prints = Vec::new();
    let mut events = decode_events(bytes);
    let last = events.pop().expect("a turn always ends with one event");
    for event in events {
        match event {
            pb::worker_event::Kind::Print(print) => prints.push(print),
            other => panic!("expected only Print events before the terminator, got {other:?}"),
        }
    }
    (prints, last)
}

fn create_repl(worker: &mut Worker) {
    create_repl_with_flush_interval(worker, None);
}

/// `create_repl`, naming the print flush interval the session runs with.
fn create_repl_with_flush_interval(worker: &mut Worker, print_flush_interval_ms: Option<u32>) {
    let request = frame_request(pb::client_request::Kind::Configure(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: None,
        type_check: false,
        type_check_stubs: None,
        assert_message_annotations: None,
        monty_version: MONTY_VERSION.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        print_flush_interval_ms,
        accepts_streamed_calls: true,
        ..Default::default()
    }));
    let (bytes, outcome) = dispatch_frame(worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    assert!(
        matches!(decode_events(&bytes).as_slice(), [pb::worker_event::Kind::Ok(_)]),
        "Configure should answer with a single Ok"
    );
}

fn feed(worker: &mut Worker, code: &str) -> (Vec<pb::Print>, pb::worker_event::Kind) {
    feed_with_cwd(worker, code, "/")
}

/// [`feed`] with the wire `cwd`, where `""` keeps the session's working directory.
fn feed_with_cwd(worker: &mut Worker, code: &str, cwd: &str) -> (Vec<pb::Print>, pb::worker_event::Kind) {
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: code.to_owned(),
        inputs: vec![].into(),
        values: None,
        skip_type_check: false,
        cwd: cwd.to_owned(),
        async_functions: Vec::new().into(),
        stream_async_calls: false,
        resolve_type_check_imports: false,
    }));
    let (bytes, outcome) = dispatch_frame(worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    split_turn(&bytes)
}

/// The runs each `Print` event carried, as `(stream, text)` per event, so a
/// test can assert both what was batched together and in what order.
fn segments_per_event(prints: &[pb::Print]) -> Vec<Vec<(pb::PrintStream, &str)>> {
    prints
        .iter()
        .map(|print| {
            print
                .segments
                .iter()
                .map(|segment| (segment.stream(), segment.text.as_str()))
                .collect()
        })
        .collect()
}

fn expect_complete(event: pb::worker_event::Kind) -> MontyObject {
    match event {
        pb::worker_event::Kind::Complete(complete) => {
            MontyObject::try_from(complete).expect("the complete value decodes")
        }
        other => panic!("expected Complete, got {other:?}"),
    }
}

#[test]
fn feed_round_trips_a_value() {
    let mut worker = Worker::default();
    create_repl(&mut worker);

    let (_, event) = feed(&mut worker, "1 + 2");
    assert_eq!(expect_complete(event), MontyObject::int(3));
}

#[test]
fn session_state_persists_across_feeds() {
    let mut worker = Worker::default();
    create_repl(&mut worker);

    let (_, first) = feed(&mut worker, "x = 21");
    assert_eq!(expect_complete(first), MontyObject::none());

    let (_, second) = feed(&mut worker, "x * 2");
    assert_eq!(expect_complete(second), MontyObject::int(42));
}

#[test]
fn print_output_is_streamed_before_the_terminator() {
    let mut worker = Worker::default();
    create_repl(&mut worker);

    let (prints, event) = feed(&mut worker, "print('hello'); print('world')");
    let streamed: String = prints
        .into_iter()
        .flat_map(|print| print.segments)
        .map(|segment| segment.text)
        .collect();
    assert_eq!(streamed, "hello\nworld\n");
    assert_eq!(expect_complete(event), MontyObject::none());
}

/// Output alternating between the streams batches into one event, holding a
/// segment per run: the worker never has to flush to change stream, so the
/// debounce applies to mixed output as much as to plain stdout.
#[test]
fn alternating_streams_batch_into_one_event() {
    let mut worker = Worker::default();
    // an interval no test will wait out leaves the flush to `drain`, so this
    // asserts how output is segmented rather than how the timer fires
    create_repl_with_flush_interval(&mut worker, Some(60_000));

    let (prints, event) = feed(
        &mut worker,
        "import sys\nprint('a')\nprint('b', file=sys.stderr)\nprint('c')",
    );
    assert_eq!(expect_complete(event), MontyObject::none());
    assert_eq!(
        segments_per_event(&prints),
        vec![vec![
            (pb::PrintStream::Stdout, "a\n"),
            (pb::PrintStream::Stderr, "b\n"),
            (pb::PrintStream::Stdout, "c\n"),
        ]]
    );
}

/// With the timer off, a completed line still ends the event whichever stream
/// wrote it, so a host that asked for line buffering gets one event per line.
#[test]
fn line_buffering_gives_each_line_its_own_event() {
    let mut worker = Worker::default();
    create_repl_with_flush_interval(&mut worker, Some(0));

    let (prints, event) = feed(&mut worker, "import sys\nprint('a')\nprint('b', file=sys.stderr)");
    assert_eq!(expect_complete(event), MontyObject::none());
    assert_eq!(
        segments_per_event(&prints),
        vec![
            vec![(pb::PrintStream::Stdout, "a\n")],
            vec![(pb::PrintStream::Stderr, "b\n")],
        ]
    );
}

/// A line the sandbox wrote across both streams is one line, so line buffering
/// ships the runs it spans in one event rather than cutting at the switch. The
/// trailing partial line waits for the drain at the end of the turn.
#[test]
fn line_buffering_keeps_a_line_spanning_the_streams_together() {
    let mut worker = Worker::default();
    create_repl_with_flush_interval(&mut worker, Some(0));

    let (prints, event) = feed(
        &mut worker,
        "import sys\nprint('out', end='')\nprint('err', file=sys.stderr)\nprint('next', end='')",
    );
    assert_eq!(expect_complete(event), MontyObject::none());
    assert_eq!(
        segments_per_event(&prints),
        vec![
            vec![(pb::PrintStream::Stdout, "out"), (pb::PrintStream::Stderr, "err\n")],
            vec![(pb::PrintStream::Stdout, "next")],
        ]
    );
}

#[test]
fn inputs_are_injected() {
    let mut worker = Worker::default();
    create_repl(&mut worker);

    let (inputs, values) = named_values_to_proto(NamedValues::from(vec![("n".to_owned(), MontyObject::int(41))]));
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: "n + 1".to_owned(),
        inputs,
        values: Some(values),
        skip_type_check: false,
        cwd: "/".to_owned(),
        async_functions: Vec::new().into(),
        stream_async_calls: false,
        resolve_type_check_imports: false,
    }));
    let (bytes, outcome) = dispatch_frame(&mut worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    let (_, event) = split_turn(&bytes);
    assert_eq!(expect_complete(event), MontyObject::int(42));
}

#[test]
fn malformed_request_frame_is_recoverable() {
    let mut worker = Worker::default();
    // a length prefix claiming bytes that aren't there: structurally broken
    // framing, not a decode error
    let (bytes, outcome) = dispatch_frame(&mut worker, &[0xff, 0xff, 0xff, 0x7f]);
    assert_eq!(outcome, HandleOutcome::Shutdown);
    assert!(
        matches!(
            decode_events(&bytes).as_slice(),
            [pb::worker_event::Kind::FatalError(_)]
        ),
        "a framing desync ends the worker with a FatalError"
    );
}

#[test]
fn shutdown_request_reports_shutdown() {
    let mut worker = Worker::default();
    create_repl(&mut worker);

    let request = frame_request(pb::client_request::Kind::Shutdown(pb::Shutdown {}));
    let (bytes, outcome) = dispatch_frame(&mut worker, &request);
    assert_eq!(outcome, HandleOutcome::Shutdown);
    assert!(
        matches!(decode_events(&bytes).as_slice(), [pb::worker_event::Kind::Ok(_)]),
        "Shutdown answers with a single Ok"
    );
}

/// A dump below `MIN_SUPPORTED_DUMP_VERSION` is rejected, and the error names
/// the bound it missed so a host can tell a stale snapshot from a corrupt one.
#[test]
fn load_rejects_old_dump_version() {
    // a real dump rewound to the previous version, so only the version is wrong
    let repl = MontyRepl::new("main.py", ResourceTracker::default(), CompileOptions::default());
    let mut state = dump("main.py", None, &[], SessionRef::Idle(&repl)).expect("dumping an idle repl succeeds");
    state[6..8].copy_from_slice(&(MIN_SUPPORTED_DUMP_VERSION - 1).to_le_bytes());

    let mut worker = Worker::default();
    create_repl(&mut worker);
    let request = frame_request(pb::client_request::Kind::Load(pb::Load { state: state.into() }));
    let (bytes, outcome) = dispatch_frame(&mut worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    let (_, event) = split_turn(&bytes);
    let pb::worker_event::Kind::Error(error) = event else {
        panic!("expected an Error event, got {event:?}");
    };
    assert_eq!(
        error.exception.unwrap().message.unwrap(),
        format!(
            "protocol violation: failed to load session: dump format version {} is older than \
             {MIN_SUPPORTED_DUMP_VERSION}, the oldest this build reads",
            MIN_SUPPORTED_DUMP_VERSION - 1
        )
    );
}

/// A suspended dump whose call argument nests deeply is re-announced as-is on
/// `Load`: the arena carries any depth, so nothing bounds it on the wire.
#[test]
fn load_re_announces_deep_suspension_args() {
    let repl = MontyRepl::new("main.py", ResourceTracker::default(), CompileOptions::default());
    // nested 100 lists deep; the arena is flat, so decoding never recurses
    let code = "x = []\nfor _ in range(100):\n    x = [x]\nf(x)";
    let progress = repl
        .feed_start(code, vec![], PrintWriter::Stdout)
        .expect("feed_start suspends");
    assert!(
        matches!(progress, ReplProgress::FunctionCall(_)),
        "expected a FunctionCall suspension"
    );
    let state = dump("main.py", None, &[], SessionRef::Suspended(&progress)).expect("suspended dump");

    let mut worker = Worker::default();
    create_repl(&mut worker);
    let request = frame_request(pb::client_request::Kind::Load(pb::Load { state: state.into() }));
    let (bytes, outcome) = dispatch_frame(&mut worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    let (_, event) = split_turn(&bytes);
    let pb::worker_event::Kind::FunctionCall(call) = event else {
        panic!("expected the re-announced FunctionCall, got {event:?}");
    };
    assert_eq!(call.function_name, "f");
    // the empty innermost list, 100 wrappers, and nothing else
    assert_eq!(call.values.0.len(), 101);
}

/// Restore caps both idle and suspended trackers before reporting the session budget.
#[test]
fn restore_caps_idle_and_suspended_resource_limits() {
    for suspended in [false, true] {
        let repl = MontyRepl::new(
            "saved.py",
            ResourceTracker::new(
                ResourceLimits::default()
                    .max_memory(64 * 1024 * 1024)
                    .max_suspensions(20),
            ),
            CompileOptions::default(),
        );
        let progress = repl
            .feed_start(
                if suspended { "x = 42\nf(x)" } else { "x = 42" },
                vec![("f".to_owned(), MontyObject::function("f".to_owned(), None))],
                PrintWriter::Stdout,
            )
            .unwrap();
        let session = match &progress {
            ReplProgress::Complete { repl, .. } => SessionRef::Idle(repl),
            progress => SessionRef::Suspended(progress),
        };
        let state = dump("saved.py", None, &[], session).unwrap();
        let mut worker = Worker::default();
        let configure = frame_request(pb::client_request::Kind::Configure(pb::Configure {
            protocol_version: PROTOCOL_VERSION,
            monty_version: MONTY_VERSION.to_owned(),
            limits: Some(
                (&ResourceLimits::default()
                    .max_memory(10 * 1024 * 1024)
                    .max_suspensions(3))
                    .into(),
            ),
            ..Default::default()
        }));
        dispatch_frame(&mut worker, &configure);
        let request = frame_request(pb::client_request::Kind::Load(pb::Load { state: state.into() }));
        let (bytes, outcome) = dispatch_frame(&mut worker, &request);
        assert_eq!(outcome, HandleOutcome::Continue);
        let events = decode_full_events(&bytes);
        assert_eq!(worker.session_budget().max_memory, Some(10 * 1024 * 1024));
        assert_eq!(worker.session_budget().max_suspensions, Some(3));
        assert_eq!(events.last().unwrap().max_suspensions, Some(3));
        assert_eq!(events.last().unwrap().restored_script_name.as_deref(), Some("saved.py"));
        if suspended {
            assert!(matches!(
                events.last().unwrap().kind,
                Some(pb::worker_event::Kind::FunctionCall(_))
            ));
        } else {
            assert_eq!(expect_complete(feed(&mut worker, "x").1), MontyObject::int(42));
        }
    }
}

/// Decodes complete events, including their session budget fields.
fn decode_full_events(bytes: &[u8]) -> Vec<pb::WorkerEvent> {
    let mut reader = FrameReader::new(bytes);
    let mut events = Vec::new();
    while let Some(event) = reader.read::<pb::WorkerEvent>().expect("reply frames decode") {
        events.push(event);
    }
    events
}

/// `AbortFeed` raises the supplied error uncatchably and leaves the session usable.
#[test]
fn abort_feed_ends_a_suspended_feed_uncatchably() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let (_, event) = feed(
        &mut worker,
        "x = 41\ntry:\n    fetch('x')\nexcept Exception:\n    x = 0\n",
    );
    let pb::worker_event::Kind::FunctionCall(_) = event else {
        panic!("expected FunctionCall, got {event:?}");
    };
    let request = frame_request(pb::client_request::Kind::AbortFeed(pb::AbortFeed {
        exception: Some(pb::RaisedException {
            exc_type: "RuntimeError".to_owned(),
            message: Some("suspension limit 3 exceeded".to_owned()),
            traceback: vec![].into(),
            data: None,
        }),
    }));
    let (bytes, outcome) = dispatch_frame(&mut worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    let (_, event) = split_turn(&bytes);
    let pb::worker_event::Kind::Error(error) = event else {
        panic!("expected Error, got {event:?}");
    };
    let exception = error.exception.expect("error carries the exception");
    assert_eq!(exception.exc_type, "RuntimeError");
    assert_eq!(exception.message.as_deref(), Some("suspension limit 3 exceeded"));
    // raised where the feed stopped: the traceback names the call's line
    assert_eq!(exception.traceback.len(), 1);
    assert_eq!(exception.traceback[0].start.map(|loc| loc.line), Some(3));
    // the session survives with the globals from before the suspension
    let (_, event) = feed(&mut worker, "x");
    assert_eq!(expect_complete(event), MontyObject::int(41));
}

/// `AbortFeed` is only meaningful while a feed is suspended.
#[test]
fn abort_feed_without_a_suspension_is_a_protocol_violation() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let request = frame_request(pb::client_request::Kind::AbortFeed(pb::AbortFeed {
        exception: Some(pb::RaisedException {
            exc_type: "RuntimeError".to_owned(),
            message: None,
            traceback: vec![].into(),
            data: None,
        }),
    }));
    let (bytes, outcome) = dispatch_frame(&mut worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    let (_, event) = split_turn(&bytes);
    let pb::worker_event::Kind::Error(error) = event else {
        panic!("expected Error, got {event:?}");
    };
    let exception = error.exception.expect("error carries the exception");
    assert_eq!(
        exception.message.as_deref(),
        Some("protocol violation: AbortFeed without a suspended feed")
    );
    // the session is untouched
    let (_, event) = feed(&mut worker, "1 + 1");
    assert_eq!(expect_complete(event), MontyObject::int(2));
}

/// The worker echoes the session's `max_suspensions` on every turn-ending
/// event, so a client restoring a dump learns the budget it must enforce.
#[test]
fn turn_events_carry_the_suspension_budget() {
    let mut worker = Worker::default();
    let request = frame_request(pb::client_request::Kind::Configure(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: Some(pb::ResourceLimits {
            max_suspensions: Some(3),
            ..Default::default()
        }),
        monty_version: MONTY_VERSION.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        ..Default::default()
    }));
    let (_, outcome) = dispatch_frame(&mut worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: "1 + 1".to_owned(),
        inputs: vec![].into(),
        values: None,
        skip_type_check: false,
        cwd: "/".to_owned(),
        async_functions: Vec::new().into(),
        stream_async_calls: false,
        resolve_type_check_imports: false,
    }));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    let events = decode_full_events(&bytes);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].max_suspensions, Some(3));
}

// ---------------------------------------------------------------------------
// Host modules: `import` and `import_stubs`
// ---------------------------------------------------------------------------

fn configure(worker: &mut Worker, type_check: bool) {
    let request = frame_request(pb::client_request::Kind::Configure(pb::Configure {
        script_name: "main.py".to_owned(),
        type_check,
        type_check_format: pb::TypeCheckFormat::Concise.into(),
        monty_version: MONTY_VERSION.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        ..Default::default()
    }));
    let (bytes, outcome) = dispatch_frame(worker, &request);
    assert_eq!(outcome, HandleOutcome::Continue);
    assert!(matches!(split_turn(&bytes).1, pb::worker_event::Kind::Ok(_)));
}

fn expect_error_message(event: pb::worker_event::Kind) -> String {
    let pb::worker_event::Kind::Error(error) = event else {
        panic!("expected an Error event, got {event:?}");
    };
    error.exception.unwrap().message.unwrap()
}

fn expect_refusal(event: pb::worker_event::Kind) -> String {
    let pb::worker_event::Kind::SessionRefused(refused) = event else {
        panic!("expected a SessionRefused event, got {event:?}");
    };
    refused.message
}

fn expect_typing_error(event: pb::worker_event::Kind) -> String {
    let pb::worker_event::Kind::TypingError(typing) = event else {
        panic!("expected a TypingError event, got {event:?}");
    };
    typing.diagnostics
}

fn expect_import_stubs(event: pb::worker_event::Kind, position: (&str, u32, u32)) -> Vec<String> {
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected an import_stubs ask, got {event:?}");
    };
    assert_eq!(call.call_id, IMPORT_STUBS_CALL_ID);
    assert!(!call.allow_eager_await);
    let range = call.position.expect("the ask names the first import");
    assert_eq!((range.filename.as_str(), range.start, range.end), position);
    let Some(pb::os_call::Call::ImportStubs(ask)) = call.call else {
        panic!("expected an import_stubs ask, got {:?}", call.call);
    };
    ask.modules.into_iter().collect()
}

fn expect_import(event: pb::worker_event::Kind) -> String {
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected an import, got {event:?}");
    };
    let Some(pb::os_call::Call::Import(import)) = call.call else {
        panic!("expected an import, got {:?}", call.call);
    };
    import.module
}

fn answer_stubs(
    worker: &mut Worker,
    result: pb::ext_function_result::Kind,
    values: Option<WireArena>,
) -> pb::worker_event::Kind {
    let request = frame_request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
        call_id: IMPORT_STUBS_CALL_ID,
        result: Some(pb::ExtFunctionResult { kind: Some(result) }),
        values,
    }));
    let (bytes, _) = dispatch_frame(worker, &request);
    split_turn(&bytes).1
}

fn answer_stubs_with(worker: &mut Worker, stubs: &[(&str, Option<&str>)]) -> pb::worker_event::Kind {
    let answer = MontyObject::dict(stubs.iter().map(|(module, source)| {
        (
            MontyObject::string(*module),
            source.map_or_else(MontyObject::none, MontyObject::string),
        )
    }));
    let (graph, root) = unstable::into_graph_parts(answer);
    answer_stubs(
        worker,
        pb::ext_function_result::Kind::ReturnValue(root.0),
        Some(WireArena::new(graph)),
    )
}

/// The request names the first import; dotted answer keys define package stubs.
#[test]
fn a_type_checked_feed_asks_for_module_stubs_once() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    let (_, event) = feed(
        &mut worker,
        "x = 1\nimport tools\nfrom tools.sub import add, VERSION\nadd('x', 2)",
    );
    assert_eq!(
        expect_import_stubs(event, ("<python-input-0>", 6, 18)),
        vec!["tools".to_owned()]
    );
    let event = answer_stubs_with(
        &mut worker,
        &[
            ("tools", Some("x: int\n")),
            ("tools.sub", Some("VERSION: int\ndef add(a: int, b: int) -> int: ...\n")),
        ],
    );
    insta::assert_snapshot!(expect_typing_error(event), @r#"main.py:4:5: error[invalid-argument-type] Argument to function `add` is incorrect: Expected `int`, found `Literal["x"]`"#);
    // the stubs are kept, so the retry asks nothing and the import suspends
    let (_, event) = feed(&mut worker, "import tools\ntools.x");
    assert_eq!(expect_import(event), "tools");
}

/// Missing stubs leave imports unresolved for the rest of the session.
#[test]
fn a_module_without_a_stub_is_asked_for_once() {
    for answer in [
        None,
        Some(pb::ext_function_result::Kind::NotFound("import_stubs".to_owned())),
        Some(pb::ext_function_result::Kind::NotHandled(pb::Unit {})),
    ] {
        let mut worker = Worker::default();
        configure(&mut worker, true);
        let (_, event) = feed(&mut worker, "import tools, other");
        assert_eq!(
            expect_import_stubs(event, ("<python-input-0>", 0, 19)),
            vec!["tools".to_owned(), "other".to_owned()]
        );
        let event = match answer {
            None => answer_stubs_with(&mut worker, &[("tools", None)]),
            Some(kind) => answer_stubs(&mut worker, kind, None),
        };
        assert_eq!(
            expect_typing_error(event),
            "main.py:1:8: error[import-not-found] Cannot resolve imported module `tools`\n\
             main.py:1:15: error[import-not-found] Cannot resolve imported module `other`\n"
        );
        let (_, event) = feed(&mut worker, "import tools");
        assert_eq!(
            expect_typing_error(event),
            "main.py:1:8: error[import-not-found] Cannot resolve imported module `tools`\n"
        );
    }
}

/// Built-in and checker-provided modules need no host stubs; unchecked feeds request none.
#[test]
fn only_host_modules_of_a_type_checked_feed_are_asked_for() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    let (_, event) = feed(&mut worker, "import json, abc\nimport tools");
    assert_eq!(
        expect_import_stubs(event, ("<python-input-0>", 17, 29)),
        vec!["tools".to_owned()]
    );
    let event = answer_stubs_with(&mut worker, &[("tools", Some(""))]);
    assert_eq!(expect_import(event), "abc");

    let mut worker = Worker::default();
    configure(&mut worker, true);
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: "import tools".to_owned(),
        inputs: vec![].into(),
        values: None,
        skip_type_check: true,
        cwd: String::new(),
        async_functions: Vec::new().into(),
        stream_async_calls: false,
        resolve_type_check_imports: false,
    }));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert_eq!(expect_import(split_turn(&bytes).1), "tools");

    let mut worker = Worker::default();
    configure(&mut worker, false);
    let (_, event) = feed(&mut worker, "import tools");
    assert_eq!(expect_import(event), "tools");
}

/// The client counts a sent directory as adopted, so the worker must switch
/// before the stubs ask, even when the resumed check then rejects the feed.
#[test]
fn a_directory_switch_survives_a_typing_rejection_after_the_stubs_ask() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    let (_, event) = feed_with_cwd(&mut worker, "import tools\ntools.add('x', 2)", "/work");
    assert_eq!(
        expect_import_stubs(event, ("<python-input-0>", 0, 12)),
        vec!["tools".to_owned()]
    );
    let event = answer_stubs_with(&mut worker, &[("tools", Some("def add(a: int, b: int) -> int: ...\n"))]);
    insta::assert_snapshot!(expect_typing_error(event), @r#"main.py:2:11: error[invalid-argument-type] Argument to function `add` is incorrect: Expected `int`, found `Literal["x"]`"#);
    let (_, event) = feed_with_cwd(&mut worker, "import os\nos.getcwd()", "");
    assert_eq!(expect_complete(event), MontyObject::string("/work"));
}

/// Malformed answers leave the request pending; exception answers end it before execution.
#[test]
fn a_bad_stubs_answer_is_refused_and_an_exception_ends_the_feed() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    let (_, event) = feed(&mut worker, "import tools");
    assert_eq!(
        expect_import_stubs(event, ("<python-input-0>", 0, 12)),
        vec!["tools".to_owned()]
    );
    let (graph, root) = unstable::into_graph_parts(MontyObject::int(1));
    let event = answer_stubs(
        &mut worker,
        pb::ext_function_result::Kind::ReturnValue(root.0),
        Some(WireArena::new(graph)),
    );
    insta::assert_snapshot!(expect_error_message(event), @"protocol violation: import_stubs must be answered with a dict of module to stub source");
    let event = answer_stubs_with(&mut worker, &[("other", Some(""))]);
    insta::assert_snapshot!(expect_error_message(event), @r#"protocol violation: import_stubs answered for "other", which was not asked for"#);
    let event = answer_stubs_with(&mut worker, &[("tools.1sub", Some(""))]);
    insta::assert_snapshot!(expect_error_message(event), @r#"protocol violation: import_stubs: module name "tools.1sub" is not a valid identifier"#);
    let event = answer_stubs(
        &mut worker,
        pb::ext_function_result::Kind::Future(IMPORT_STUBS_CALL_ID),
        None,
    );
    insta::assert_snapshot!(expect_error_message(event), @"protocol violation: import_stubs cannot be answered with a future");
    // a dump cannot carry the held feed
    let request = frame_request(pb::client_request::Kind::Dump(pb::Dump {}));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    insta::assert_snapshot!(expect_error_message(split_turn(&bytes).1), @"cannot dump while a feed awaits its module stubs");
    let boom = MontyException::new(ExcType::ImportError, Some("boom".to_owned()));
    let event = answer_stubs(&mut worker, pb::ext_function_result::Kind::Error((&boom).into()), None);
    insta::assert_snapshot!(expect_error_message(event), @"boom");
    // the session is ready, and the feed never became type-check context
    let (_, event) = feed(&mut worker, "import tools");
    assert_eq!(
        expect_import_stubs(event, ("<python-input-0>", 0, 12)),
        vec!["tools".to_owned()]
    );
}

#[test]
fn abort_during_the_stubs_ask_ends_the_feed() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    let (_, event) = feed(&mut worker, "import tools");
    assert_eq!(
        expect_import_stubs(event, ("<python-input-0>", 0, 12)),
        vec!["tools".to_owned()]
    );
    let stop = MontyException::new(ExcType::RuntimeError, Some("stopped".to_owned()));
    let request = frame_request(pb::client_request::Kind::AbortFeed(pb::AbortFeed {
        exception: Some((&stop).into()),
    }));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    insta::assert_snapshot!(expect_error_message(split_turn(&bytes).1), @"stopped");
    let (_, event) = feed(&mut worker, "1 + 1");
    assert_eq!(expect_complete(event), MontyObject::int(2));
}

/// Restoring a suspended import re-announces it and accepts a module value.
#[test]
fn load_restores_a_suspended_import() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let (_, event) = feed(&mut worker, "import tools\ntools.x");
    assert_eq!(expect_import(event), "tools");
    let request = frame_request(pb::client_request::Kind::Dump(pb::Dump {}));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    let pb::worker_event::Kind::DumpResult(result) = split_turn(&bytes).1 else {
        panic!("expected DumpResult");
    };

    let mut worker = Worker::default();
    create_repl(&mut worker);
    let request = frame_request(pb::client_request::Kind::Load(pb::Load { state: result.state }));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    let pb::worker_event::Kind::OsCall(call) = split_turn(&bytes).1 else {
        panic!("expected the re-announced import");
    };
    let call_id = call.call_id;
    let Some(pb::os_call::Call::Import(import)) = call.call else {
        panic!("expected the re-announced import, got {:?}", call.call);
    };
    // the search path survives the dump: the working directory at the import
    assert_eq!(
        (
            import.module.as_str(),
            import.search_path.into_iter().collect::<Vec<_>>()
        ),
        ("tools", vec!["/".to_owned()])
    );

    let tools = MontyObject::class_instance(
        MontyObject::class_type("tools", MontyUuid::from_u128(1), true, true, []),
        MontyUuid::from_u128(2),
        [(MontyObject::string("x"), MontyObject::int(41))],
    );
    // post-order: the root is the last node, not index 0
    let (graph, root) = unstable::into_graph_parts(tools);
    let request = frame_request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
        call_id,
        result: Some(pb::ExtFunctionResult {
            kind: Some(pb::ext_function_result::Kind::ReturnValue(root.0)),
        }),
        values: Some(WireArena::new(graph)),
    }));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert_eq!(expect_complete(split_turn(&bytes).1), MontyObject::int(41));
}

/// Dumps preserve both received stubs and modules answered without stubs.
#[test]
fn load_restores_the_received_module_stubs() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    let (_, event) = feed(&mut worker, "import tools, other");
    assert_eq!(
        expect_import_stubs(event, ("<python-input-0>", 0, 19)),
        vec!["tools".to_owned(), "other".to_owned()]
    );
    let event = answer_stubs_with(&mut worker, &[("tools", Some("x: int\n"))]);
    insta::assert_snapshot!(expect_typing_error(event), @"main.py:1:15: error[import-not-found] Cannot resolve imported module `other`");
    let request = frame_request(pb::client_request::Kind::Dump(pb::Dump {}));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    let pb::worker_event::Kind::DumpResult(result) = split_turn(&bytes).1 else {
        panic!("expected DumpResult");
    };

    let mut worker = Worker::default();
    configure(&mut worker, true);
    let request = frame_request(pb::client_request::Kind::Load(pb::Load { state: result.state }));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert!(matches!(split_turn(&bytes).1, pb::worker_event::Kind::Ok(_)));
    let (_, event) = feed(&mut worker, "import other");
    insta::assert_snapshot!(expect_typing_error(event), @"main.py:1:8: error[import-not-found] Cannot resolve imported module `other`");
    let (_, event) = feed(&mut worker, "import tools\ntools.x");
    assert_eq!(expect_import(event), "tools");
}

/// Deduplication bounds the prelude across repeated feeds while preserving import order.
#[test]
fn a_repeated_import_is_carried_once() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    for code in ["import math", "import math\nimport json", "import math"] {
        let (_, event) = feed(&mut worker, code);
        assert!(matches!(event, pb::worker_event::Kind::Complete(_)), "{event:?}");
    }
    let request = frame_request(pb::client_request::Kind::Dump(pb::Dump {}));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    let pb::worker_event::Kind::DumpResult(result) = split_turn(&bytes).1 else {
        panic!("expected DumpResult");
    };
    let state = Dump::load(&result.state.into_inner()).expect("a dump this build wrote loads");
    assert_eq!(
        state.type_check.unwrap().committed_imports,
        "import json\nimport math\n"
    );
}

/// The latest import binding determines the type seen by later feeds.
#[test]
fn a_repeated_import_rebinds_its_name() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    for code in ["import math as m", "import json as m", "import math as m"] {
        let (_, event) = feed(&mut worker, code);
        assert!(matches!(event, pb::worker_event::Kind::Complete(_)), "{event:?}");
    }
    let (_, event) = feed(&mut worker, "m.sqrt(4)");
    assert!(matches!(event, pb::worker_event::Kind::Complete(_)), "{event:?}");
    let (_, event) = feed(&mut worker, "m.loads('4')");
    insta::assert_snapshot!(expect_typing_error(event), @"main.py:1:1: error[missing-attribute] Module `math` has no member `loads`");
}

#[test]
fn a_committed_import_carries_into_the_next_feed() {
    let mut worker = Worker::default();
    configure(&mut worker, true);
    let (_, event) = feed(&mut worker, "import math as m");
    assert!(matches!(event, pb::worker_event::Kind::Complete(_)), "{event:?}");
    let (_, event) = feed(&mut worker, "m.sqrt('4')");
    insta::assert_snapshot!(expect_typing_error(event), @r#"main.py:1:8: error[invalid-argument-type] Argument to function `sqrt` is incorrect: Expected `SupportsFloat | SupportsIndex`, found `Literal["4"]`"#);
}

/// Cancellation is a BaseException signal; broad ordinary handlers must not consume it.
#[test]
fn protocol_native_cancel_dispatch_preserves_presence() {
    for reason in [None, Some(""), Some("HOST")] {
        let mut child = Worker::default();
        let call = start_external_call(
            &mut child,
            "from __monty_host__ import host_coroutines\nimport asyncio\ndef body():\n    try:\n        return (yield f())\n    except Exception:\n        return 'wrong handler'\n    except asyncio.CancelledError as error:\n        return str(error)\nbody()._native1()",
        );
        let request = frame_request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id: call.call_id,
            result: Some(pb::ExtFunctionResult {
                kind: Some(pb::ext_function_result::Kind::Future(call.call_id)),
            }),
            values: None,
        }));
        let (bytes, _) = dispatch_frame(&mut child, &request);
        assert!(matches!(
            split_turn(&bytes).1,
            pb::worker_event::Kind::ResolveFutures(_)
        ));
        let mut resume = resume_futures(
            vec![future_reply(
                call.call_id,
                pb::ext_function_result::Kind::ReturnValue(0),
            )],
            MontyObject::int(42),
        );
        resume.native_cancel = reason.map(str::to_owned);
        let (bytes, outcome) = dispatch_frame(
            &mut child,
            &frame_request(pb::client_request::Kind::ResumeFutures(resume)),
        );
        assert_eq!(outcome, HandleOutcome::Continue);
        let expected = reason.map_or_else(
            || MontyObject::int(42),
            |reason| {
                MontyObject::dict([
                    (MontyObject::string("status"), MontyObject::string("cancelled")),
                    (MontyObject::string("reason"), MontyObject::string(reason)),
                    (MontyObject::string("value"), MontyObject::string(reason)),
                    (MontyObject::string("error"), MontyObject::none()),
                    (MontyObject::string("interrupted_error"), MontyObject::none()),
                    (MontyObject::string("value_export_error"), MontyObject::none()),
                ])
            },
        );
        assert_eq!(expect_complete(split_turn(&bytes).1), expected);
    }
}

#[test]
fn protocol_supported_clients_can_configure_and_complete() {
    for version in MIN_SUPPORTED_PROTOCOL_VERSION..=PROTOCOL_VERSION {
        let mut child = Worker::default();
        let request = frame_request(pb::client_request::Kind::Configure(pb::Configure {
            protocol_version: version,
            ..Default::default()
        }));
        let (bytes, outcome) = dispatch_frame(&mut child, &request);
        assert_eq!(outcome, HandleOutcome::Continue);
        assert!(matches!(split_turn(&bytes).1, pb::worker_event::Kind::Ok(_)));
        assert_eq!(expect_complete(feed(&mut child, "40 + 2").1), MontyObject::int(42));
    }
}

#[test]
fn protocol_retired_clients_are_rejected_before_execution() {
    for version in 0..MIN_SUPPORTED_PROTOCOL_VERSION {
        let mut child = Worker::default();
        let request = frame_request(pb::client_request::Kind::Configure(pb::Configure {
            protocol_version: version,
            ..Default::default()
        }));
        let (bytes, outcome) = dispatch_frame(&mut child, &request);
        assert_eq!(outcome, HandleOutcome::Fatal);
        assert!(matches!(
            decode_events(&bytes).as_slice(),
            [pb::worker_event::Kind::FatalError(_)]
        ));
    }
}

#[test]
fn load_requires_the_saved_clock_for_idle_and_suspended_sessions() {
    for saved_clock in [ExecutionClock::Wall, ExecutionClock::Cpu] {
        for suspended in [false, true] {
            let repl = MontyRepl::new(
                "saved.py",
                ResourceTracker::new(ResourceLimits::default()).with_execution_clock(saved_clock),
                CompileOptions::default(),
            );
            let state = if suspended {
                let progress = repl
                    .feed_start(
                        "pause()",
                        vec![("pause".to_owned(), MontyObject::function("pause".to_owned(), None))],
                        PrintWriter::Stdout,
                    )
                    .unwrap();
                dump("saved.py", None, &[], SessionRef::Suspended(&progress)).unwrap()
            } else {
                dump("saved.py", None, &[], SessionRef::Idle(&repl)).unwrap()
            };
            // CPU mode is Linux-only; elsewhere a CPU dump can still be saved but not loaded.
            for destination in [ExecutionClock::Wall, ExecutionClock::Cpu]
                .into_iter()
                .filter(|clock| clock.is_available())
            {
                let mut worker = Worker::default();
                let configure = frame_request(pb::client_request::Kind::Configure(pb::Configure {
                    execution_clock: Some(pb::ExecutionClock::from(destination) as i32),
                    protocol_version: PROTOCOL_VERSION,
                    ..Default::default()
                }));
                let (bytes, _) = dispatch_frame(&mut worker, &configure);
                assert!(matches!(split_turn(&bytes).1, pb::worker_event::Kind::Ok(_)));
                let load = frame_request(pb::client_request::Kind::Load(pb::Load {
                    state: state.clone().into(),
                }));
                let (bytes, _) = dispatch_frame(&mut worker, &load);
                let event = split_turn(&bytes).1;
                if saved_clock == destination {
                    if suspended {
                        assert!(matches!(event, pb::worker_event::Kind::FunctionCall(_)), "{event:?}");
                    } else {
                        assert!(matches!(event, pb::worker_event::Kind::Ok(_)), "{event:?}");
                    }
                } else {
                    assert_eq!(
                        expect_error_message(event),
                        "protocol violation: snapshot execution clock differs from Configure"
                    );
                    let (_, event) = feed(&mut worker, "2 + 2");
                    assert!(
                        matches!(event, pb::worker_event::Kind::Complete(_)),
                        "failed load consumed the configured session"
                    );
                }
            }
        }
    }
}

#[test]
fn unknown_execution_clock_is_rejected_before_configuration() {
    let mut worker = Worker::default();
    let configure = frame_request(pb::client_request::Kind::Configure(pb::Configure {
        execution_clock: Some(42),
        protocol_version: PROTOCOL_VERSION,
        ..Default::default()
    }));
    let (bytes, _) = dispatch_frame(&mut worker, &configure);
    assert_eq!(expect_refusal(split_turn(&bytes).1), "invalid execution_clock");
    create_repl(&mut worker);
    let (_, event) = feed(&mut worker, "2 + 2");
    assert!(matches!(event, pb::worker_event::Kind::Complete(_)));
}

#[test]
fn configuration_acknowledges_the_selected_execution_clock() {
    for clock in [pb::ExecutionClock::Wall, pb::ExecutionClock::Cpu] {
        let mut worker = Worker::default();
        let configure = frame_request(pb::client_request::Kind::Configure(pb::Configure {
            execution_clock: Some(clock as i32),
            protocol_version: PROTOCOL_VERSION,
            ..Default::default()
        }));
        let (bytes, _) = dispatch_frame(&mut worker, &configure);
        let event = FrameReader::new(bytes.as_slice())
            .read::<pb::WorkerEvent>()
            .unwrap()
            .unwrap();
        if ExecutionClock::from(clock).is_available() {
            assert!(matches!(event.kind, Some(pb::worker_event::Kind::Ok(_))));
            assert_eq!(event.execution_clock, Some(clock as i32));
        } else {
            assert_eq!(
                expect_refusal(event.kind.unwrap()),
                "CPU execution clock is unavailable"
            );
        }
    }
}

/// CPU mode is Linux-only, so the worker refuses it elsewhere instead of silently using wall time.
#[test]
fn cpu_clock_availability_matches_the_platform() {
    assert_eq!(ExecutionClock::Cpu.is_available(), cfg!(target_os = "linux"));
}

/// Configures `worker` for a client that does or does not accept `StreamedCalls`.
fn create_repl_accepting(worker: &mut Worker, accepts_streamed_calls: bool) {
    let request = frame_request(pb::client_request::Kind::Configure(pb::Configure {
        script_name: "main.py".to_owned(),
        monty_version: MONTY_VERSION.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        accepts_streamed_calls,
        ..Default::default()
    }));
    let (bytes, _) = dispatch_frame(worker, &request);
    assert!(matches!(
        decode_events(&bytes).as_slice(),
        [pb::worker_event::Kind::Ok(_)]
    ));
}

/// Feeds `code` with `inputs` and returns every event of the turn, in order.
fn feed_inputs(worker: &mut Worker, code: &str, inputs: Vec<(&str, MontyObject)>) -> Vec<pb::worker_event::Kind> {
    let inputs = NamedValues::from(
        inputs
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect::<Vec<_>>(),
    );
    let (inputs, values) = named_values_to_proto(inputs);
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: code.to_owned(),
        inputs,
        values: Some(values),
        skip_type_check: false,
        cwd: "/".to_owned(),
        async_functions: Vec::new().into(),
        stream_async_calls: true,
        resolve_type_check_imports: false,
    }));
    decode_events(&dispatch_frame(worker, &request).0)
}

/// `(name, positional args)` of every call a turn's `StreamedCalls` carried.
fn streamed_calls(events: &[pb::worker_event::Kind]) -> Vec<(String, Vec<MontyObject>)> {
    events
        .iter()
        .filter_map(|event| match event {
            pb::worker_event::Kind::StreamedCalls(started) => Some(started.calls.iter()),
            _ => None,
        })
        .flatten()
        .map(|call| {
            let args = call.clone().into_call_args().expect("worker call args decode");
            let positional = args.args().map(|arg| arg.to_owned()).collect();
            (call.function_name.clone(), positional)
        })
        .collect()
}

/// A gather over async host functions costs one request per blocking point:
/// the feed streams every call and blocks once, and one reply settles them all.
#[test]
fn gathered_async_calls_take_one_round_trip() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let events = feed_inputs(
        &mut worker,
        "import asyncio\nawait asyncio.gather(*[f(i) for i in range(20)])",
        vec![("f", MontyObject::async_function("f", None))],
    );
    let calls = streamed_calls(&events);
    assert_eq!(calls.len(), 20);
    assert_eq!(calls[3], ("f".to_owned(), vec![MontyObject::int(3)]));
    let Some(pb::worker_event::Kind::ResolveFutures(resolve)) = events.last() else {
        panic!("expected the feed to block on its futures, got {events:?}")
    };
    assert_eq!(events.len(), 21);
    let results = resolve
        .pending_call_ids
        .iter()
        .map(|id| future_reply(*id, pb::ext_function_result::Kind::ReturnValue(0)))
        .collect();
    let request = frame_request(pb::client_request::Kind::ResumeFutures(resume_futures(
        results,
        MontyObject::int(7),
    )));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    let (_, event) = split_turn(&bytes);
    assert_eq!(expect_complete(event), MontyObject::list(vec![MontyObject::int(7); 20]));
}

/// A client that did not ask for `StreamedCalls` gets the suspension it understands.
#[test]
fn async_calls_suspend_without_accepting_streamed_calls() {
    let mut worker = Worker::default();
    create_repl_accepting(&mut worker, false);
    let events = feed_inputs(
        &mut worker,
        "await f(1)",
        vec![("f", MontyObject::async_function("f", None))],
    );
    let [pb::worker_event::Kind::FunctionCall(call)] = events.as_slice() else {
        panic!("expected one suspension, got {events:?}")
    };
    assert_eq!(call.function_name, "f");
}

/// Started calls keep their order against output and the suspensions around them.
#[test]
fn streamed_calls_stream_in_program_order() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let events = feed_inputs(
        &mut worker,
        "print('before')\na = af(1)\ng(2)\nawait a",
        vec![
            ("af", MontyObject::async_function("af", None)),
            ("g", MontyObject::function("g", None)),
        ],
    );
    let [
        pb::worker_event::Kind::Print(print),
        pb::worker_event::Kind::StreamedCalls(_),
        pb::worker_event::Kind::FunctionCall(call),
    ] = events.as_slice()
    else {
        panic!("expected print, started call, then suspension, got {events:?}")
    };
    assert_eq!(print.segments[0].text, "before\n");
    assert_eq!(call.function_name, "g");
}

/// The host's error for a started call is raised at the `await`.
#[test]
fn started_call_errors_surface_at_the_await() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let code = "a = f()\ntry:\n    await a\nexcept ValueError as e:\n    r = str(e)\nr";
    let events = feed_inputs(&mut worker, code, vec![("f", MontyObject::async_function("f", None))]);
    let Some(pb::worker_event::Kind::ResolveFutures(resolve)) = events.last() else {
        panic!("expected the feed to block, got {events:?}")
    };
    let boom = MontyException::new(ExcType::ValueError, Some("boom".to_owned()));
    let reply = future_reply(
        resolve.pending_call_ids[0],
        pb::ext_function_result::Kind::Error((&boom).into()),
    );
    let request = frame_request(pb::client_request::Kind::ResumeFutures(resume_futures(
        vec![reply],
        MontyObject::none(),
    )));
    let (bytes, _) = dispatch_frame(&mut worker, &request);
    assert_eq!(expect_complete(split_turn(&bytes).1), MontyObject::string("boom"));
}

/// A dump taken while blocked on started calls restores to the same pending
/// futures: every call was sent before the turn ended, so nothing extra is stored.
#[test]
fn dump_after_streamed_calls_restores_the_pending_futures() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let events = feed_inputs(
        &mut worker,
        "import asyncio\nawait asyncio.gather(f(1), f(2))",
        vec![("f", MontyObject::async_function("f", None))],
    );
    let Some(pb::worker_event::Kind::ResolveFutures(resolve)) = events.last() else {
        panic!("expected the feed to block, got {events:?}")
    };
    let pending = resolve.pending_call_ids.clone();
    let (bytes, _) = dispatch_frame(&mut worker, &frame_request(pb::client_request::Kind::Dump(pb::Dump {})));
    let pb::worker_event::Kind::DumpResult(dumped) = split_turn(&bytes).1 else {
        panic!("expected a dump")
    };

    let mut restored = Worker::default();
    create_repl(&mut restored);
    let request = frame_request(pb::client_request::Kind::Load(pb::Load { state: dumped.state }));
    let (bytes, _) = dispatch_frame(&mut restored, &request);
    let pb::worker_event::Kind::ResolveFutures(resolve) = split_turn(&bytes).1 else {
        panic!("expected the restored suspension")
    };
    assert_eq!(resolve.pending_call_ids, pending);
}

/// A bare call to a name the client never supplied a value for starts without
/// waiting when the feed names it in `async_functions`; other names still suspend.
#[test]
fn feed_async_functions_cover_bare_calls() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: "a = fetch(1)\nb = fetch(2)\nsync_call()".to_owned(),
        cwd: "/".to_owned(),
        async_functions: vec!["fetch".to_owned()].into(),
        stream_async_calls: true,
        ..pb::Feed::default()
    }));
    let events = decode_events(&dispatch_frame(&mut worker, &request).0);
    assert_eq!(
        streamed_calls(&events),
        vec![
            ("fetch".to_owned(), vec![MontyObject::int(1)]),
            ("fetch".to_owned(), vec![MontyObject::int(2)]),
        ]
    );
    let Some(pb::worker_event::Kind::FunctionCall(call)) = events.last() else {
        panic!("expected the sync call to suspend, got {events:?}")
    };
    assert_eq!(call.function_name, "sync_call");
}

/// A call awaited at once with nothing else to run gains nothing from starting,
/// so it suspends for the client to answer eagerly: one suspension, not two.
#[test]
fn immediately_awaited_async_calls_suspend() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let events = feed_inputs(
        &mut worker,
        "await f(1)",
        vec![("f", MontyObject::async_function("f", None))],
    );
    assert_eq!(streamed_calls(&events), vec![]);
    let Some(pb::worker_event::Kind::FunctionCall(call)) = events.last() else {
        panic!("expected the awaited call to suspend, got {events:?}")
    };
    assert_eq!(call.function_name, "f");
    assert!(call.allow_eager_await);
}

/// A feed without `stream_async_calls`, as `feed_start` sends, suspends at every call
/// to an async host function so each one reaches the client's snapshot.
#[test]
fn feeds_without_stream_async_calls_suspend_async_calls() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: "a = fetch(1)\nawait a".to_owned(),
        cwd: "/".to_owned(),
        async_functions: vec!["fetch".to_owned()].into(),
        stream_async_calls: false,
        ..pb::Feed::default()
    }));
    let events = decode_events(&dispatch_frame(&mut worker, &request).0);
    assert_eq!(streamed_calls(&events), vec![]);
    let Some(pb::worker_event::Kind::FunctionCall(call)) = events.last() else {
        panic!("expected the call to suspend, got {events:?}")
    };
    assert_eq!(call.function_name, "fetch");
}

/// A loop of calls it never awaits would otherwise run unbounded, so the
/// worker starts at most `max_suspensions` calls and then suspends, leaving the
/// client's suspension budget to abort the feed.
#[test]
fn streamed_calls_stop_at_max_suspensions() {
    let mut worker = Worker::default();
    let request = frame_request(pb::client_request::Kind::Configure(pb::Configure {
        script_name: "main.py".to_owned(),
        limits: Some(pb::ResourceLimits {
            max_suspensions: Some(3),
            ..Default::default()
        }),
        monty_version: MONTY_VERSION.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        accepts_streamed_calls: true,
        ..Default::default()
    }));
    dispatch_frame(&mut worker, &request);
    let request = frame_request(pb::client_request::Kind::Feed(pb::Feed {
        code: "while True:\n    fetch()".to_owned(),
        cwd: "/".to_owned(),
        async_functions: vec!["fetch".to_owned()].into(),
        stream_async_calls: true,
        ..pb::Feed::default()
    }));
    let events = decode_events(&dispatch_frame(&mut worker, &request).0);
    assert_eq!(streamed_calls(&events).len(), 3);
    let Some(pb::worker_event::Kind::FunctionCall(call)) = events.last() else {
        panic!("expected the fourth call to suspend, got {events:?}")
    };
    assert_eq!(call.function_name, "fetch");
}

/// Streaming must not give a late host reply ownership of a cancelled task's cleanup.
#[test]
fn streamed_late_reply_during_restored_cleanup() {
    let mut worker = Worker::default();
    create_repl(&mut worker);
    let events = feed_inputs(
        &mut worker,
        include_str!("../../monty/tests/fixtures/concurrency/upstream_merge/late_reply.py"),
        vec![("exchange", MontyObject::async_function("exchange", None))],
    );
    let [StreamedCalls(a), StreamedCalls(b), ResolveFutures(_)] = events.as_slice() else {
        panic!("expected two streamed tasks: {events:?}");
    };
    let first = a.calls[0].call_id;
    let second = b.calls[0].call_id;
    let reply = |id, value: &str| {
        resume_futures(
            vec![future_reply(id, pb::ext_function_result::Kind::ReturnValue(0))],
            MontyObject::string(value),
        )
    };
    let resume = |worker: &mut Worker, batch| {
        let request = frame_request(pb::client_request::Kind::ResumeFutures(batch));
        decode_events(&dispatch_frame(worker, &request).0)
    };
    let events = resume(&mut worker, reply(second, "B-done"));
    assert!(matches!(events.as_slice(), [ResolveFutures(p)] if p.pending_call_ids.as_slice() == [first]));
    let events = resume(
        &mut worker,
        pb::ResumeFutures {
            native_cancel: Some("stop".into()),
            ..Default::default()
        },
    );
    let [StreamedCalls(cleanup), ResolveFutures(_)] = events.as_slice() else {
        panic!("expected cleanup: {events:?}");
    };
    let release = cleanup.calls[0].call_id;
    let request = frame_request(pb::client_request::Kind::Dump(pb::Dump {}));
    let DumpResult(dump) = split_turn(&dispatch_frame(&mut worker, &request).0).1 else {
        panic!("expected suspended cleanup dump");
    };
    for _ in 0..2 {
        let mut restored = Worker::default();
        create_repl(&mut restored);
        let request = frame_request(pb::client_request::Kind::Load(pb::Load {
            state: dump.state.clone(),
        }));
        let events = decode_events(&dispatch_frame(&mut restored, &request).0);
        assert!(matches!(events.as_slice(), [ResolveFutures(p)] if p.pending_call_ids.as_slice() == [release]));
        let events = resume(&mut restored, reply(first, "late-A"));
        assert!(matches!(events.as_slice(), [ResolveFutures(p)] if p.pending_call_ids.as_slice() == [release]));
        let events = resume(&mut restored, reply(release, "released"));
        // Streaming is an opt-in for one feed. A fresh worker loading the dump
        // uses the ordinary suspension protocol for subsequent calls.
        let [pb::worker_event::Kind::FunctionCall(audit)] = events.as_slice() else {
            panic!("expected one audit call: {events:?}");
        };
        let args = audit.clone().into_call_args().unwrap();
        assert_eq!(
            args.args().next().unwrap().as_str(),
            Some(r#"audit:["B-done", "released"]"#)
        );
        let request = frame_request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id: audit.call_id,
            result: Some(pb::ExtFunctionResult {
                kind: Some(pb::ext_function_result::Kind::Future(audit.call_id)),
            }),
            values: None,
        }));
        let events = decode_events(&dispatch_frame(&mut restored, &request).0);
        assert!(matches!(events.as_slice(), [ResolveFutures(p)] if p.pending_call_ids.as_slice() == [audit.call_id]));
        let mut events = resume(&mut restored, reply(audit.call_id, "ok"));
        assert_eq!(events.len(), 1);
        let result = expect_complete(events.pop().unwrap());
        let pairs = result.as_ref().pairs().unwrap();
        let field = |name: &str| pairs.iter().find(|(k, _)| k.as_str() == Some(name)).unwrap().1.as_str();
        assert_eq!(field("status"), Some("cancelled"));
        assert_eq!(field("reason"), Some("stop"));
    }
}
