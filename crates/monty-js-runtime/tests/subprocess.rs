//! Integration tests for `monty-js subprocess`: spawn the real binary and
//! drive it over the wire protocol the Python worker speaks.

use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use monty_proto::{
    BudgetVec, FrameReader, PROTOCOL_VERSION, WireFunctionCall, ext_result_to_proto, future_results_to_proto,
    named_values_to_proto, pb, write_frame,
};
use monty_types::{DateTimeSource, ExtFunctionResult, MontyObject, NameLookupResult, NamedValues, OsPolicy};

fn configure() -> pb::Configure {
    pb::Configure {
        script_name: "main.js".to_owned(),
        limits: None,
        type_check: false,
        type_check_stubs: None,
        monty_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        assert_message_annotations: None,
        ..Default::default()
    }
}

/// A spawned `monty-js subprocess` child with framed pipes.
struct ChildProc {
    _child: Child,
    writer: ChildStdin,
    reader: FrameReader<ChildStdout>,
}

impl ChildProc {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_monty-js"))
            .arg("subprocess")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn monty-js subprocess");
        let writer = child.stdin.take().expect("child stdin");
        let reader = FrameReader::new(child.stdout.take().expect("child stdout"));
        Self {
            _child: child,
            writer,
            reader,
        }
    }

    fn send(&mut self, kind: pb::client_request::Kind) {
        write_frame(
            &mut self.writer,
            &pb::ClientRequest {
                kind: Some(kind),
                ..pb::ClientRequest::default()
            },
        )
        .expect("failed to write request");
    }

    fn recv(&mut self) -> pb::worker_event::Kind {
        self.reader
            .read::<pb::WorkerEvent>()
            .expect("failed to read event")
            .expect("unexpected EOF from child")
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

    fn create_repl_with(&mut self, create: pb::Configure) {
        self.send(pb::client_request::Kind::Configure(create));
        match self.recv() {
            pb::worker_event::Kind::Ok(_) => {}
            other => panic!("expected Ok for Configure, got {other:?}"),
        }
    }

    fn feed(&mut self, code: &str) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        self.feed_with(code, NamedValues::new())
    }

    fn feed_with(&mut self, code: &str, inputs: NamedValues) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        let (inputs, values) = named_values_to_proto(inputs);
        self.send(pb::client_request::Kind::Feed(pb::Feed {
            code: code.to_owned(),
            inputs,
            values: Some(values),
            cwd: "/".to_owned(),
            ..pb::Feed::default()
        }));
        self.recv_turn()
    }

    #[track_caller]
    fn feed_complete(&mut self, code: &str) -> MontyObject {
        let (_, event) = self.feed(code);
        expect_complete(event)
    }

    /// Answers a suspended host call.
    fn resume_call(&mut self, call_id: u32, result: ExtFunctionResult) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        let (result, values) = ext_result_to_proto(result);
        self.send(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id,
            result: Some(result),
            values,
        }));
        self.recv_turn()
    }

    /// Answers a suspended name lookup.
    fn resume_name_lookup(&mut self, result: NameLookupResult) -> (Vec<pb::Print>, pb::worker_event::Kind) {
        self.send(pb::client_request::Kind::ResumeNameLookup(result.into()));
        self.recv_turn()
    }
}

#[track_caller]
fn expect_function_call(event: pb::worker_event::Kind) -> WireFunctionCall {
    match event {
        pb::worker_event::Kind::FunctionCall(call) => call,
        other => panic!("expected FunctionCall, got {other:?}"),
    }
}

/// The positional arguments of a suspended call.
fn call_args(call: &WireFunctionCall) -> Vec<MontyObject> {
    call.clone()
        .into_call_args()
        .expect("valid call arguments")
        .args()
        .map(|arg| arg.to_owned())
        .collect()
}

#[track_caller]
fn expect_complete(event: pb::worker_event::Kind) -> MontyObject {
    match event {
        pb::worker_event::Kind::Complete(complete) => complete.try_into().expect("decodable value"),
        other => panic!("expected Complete, got {other:?}"),
    }
}

#[track_caller]
fn expect_error(event: pb::worker_event::Kind) -> pb::RaisedException {
    match event {
        pb::worker_event::Kind::Error(error) => error.exception.expect("error carries an exception"),
        other => panic!("expected Error, got {other:?}"),
    }
}

#[test]
fn session_state_persists_across_feeds() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    child.feed_complete("let total = 1; function add(n) { total += n; }");
    assert_eq!(child.feed_complete("add(41); total"), MontyObject::int(42));
}

#[test]
fn inputs_are_injected() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let mut inputs = NamedValues::new();
    inputs.push("items", MontyObject::list([MontyObject::int(1), MontyObject::int(2)]));
    let (_, event) = child.feed_with("items.map(x => x * 10)", inputs);
    assert_eq!(
        expect_complete(event),
        MontyObject::list([MontyObject::int(10), MontyObject::int(20)])
    );
}

#[test]
fn print_output_is_streamed_in_order() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (prints, event) = child.feed("console.log('a', 1); console.error('b'); console.log({ c: [2] })");
    expect_complete(event);
    let text: String = prints
        .iter()
        .flat_map(|print| print.segments.iter())
        .map(|segment| segment.text.as_str())
        .collect();
    assert_eq!(text, "a 1\nb\n{ c: [ 2 ] }\n");
}

#[test]
fn runtime_error_preserves_session() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    child.feed_complete("const kept = 'still here'");
    let (_, event) = child.feed("null.x");
    let exception = expect_error(event);
    assert_eq!(exception.exc_type, "TypeError");
    assert_eq!(
        exception.message.as_deref(),
        Some("Cannot read properties of null (reading 'x')")
    );
    assert_eq!(child.feed_complete("kept"), MontyObject::string("still here"));
}

#[test]
fn syntax_error_names_the_feed() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("let = ;");
    let exception = expect_error(event);
    assert_eq!(exception.exc_type, "SyntaxError");
    assert_eq!(exception.traceback.len(), 1);
}

#[test]
fn an_unhandled_rejection_keeps_its_frames_and_name() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed(
        "class V extends Error { constructor(m) { super(m); this.name = 'ValidationError' } }\n\
         async function check() { await 0; throw new V('name is required') }\n\
         check()",
    );
    let exception = expect_error(event);
    assert_eq!(exception.exc_type, "Error");
    assert_eq!(exception.message.as_deref(), Some("ValidationError: name is required"));
    let frames: Vec<_> = exception.traceback.iter().map(|f| f.frame_name.as_deref()).collect();
    assert_eq!(frames, [Some("check")]);
}

#[test]
fn a_rejected_feed_declares_nothing() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("let q = 1; class Bad { #p }");
    assert_eq!(expect_error(event).exc_type, "SyntaxError");
    assert_eq!(child.feed_complete("let q = 2; q"), MontyObject::int(2));
}

#[test]
fn runtime_keys_do_not_use_up_the_compiler_operands() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    child.feed_complete("const o = {}; for (let i = 0; i < 70000; i++) o['k' + i] = i");
    assert_eq!(
        child.feed_complete("const brandNewName = 1; brandNewName"),
        MontyObject::int(1)
    );
}

#[test]
fn type_checking_is_refused_on_configure() {
    let mut child = ChildProc::spawn();
    child.send(pb::client_request::Kind::Configure(pb::Configure {
        type_check: true,
        ..configure()
    }));
    let event = child.recv();
    let pb::worker_event::Kind::SessionRefused(refused) = event else {
        panic!("expected a SessionRefused event, got {event:?}");
    };
    assert_eq!(refused.message, "type checking is not supported for JavaScript yet");
    // the session was not created, so a feed is a protocol violation and the child survives
    let (_, event) = child.feed("1");
    assert_eq!(expect_error(event).exc_type, "RuntimeError");
    child.create_repl();
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
}

#[test]
fn deeply_nested_input_is_a_range_error() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let nested = (0..20_000).fold(MontyObject::int(1), |inner, _| MontyObject::list([inner]));
    let mut inputs = NamedValues::new();
    inputs.push("deep", nested);
    let (_, event) = child.feed_with("deep", inputs);
    let exception = expect_error(event);
    assert_eq!(exception.exc_type, "RangeError");
    assert_eq!(
        exception.message.as_deref(),
        Some("value from the host is nested too deeply")
    );
    // the session survives the refused input
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
}

#[test]
fn memory_limit_too_small_for_the_realm_is_an_error_not_a_crash() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        limits: Some(pb::ResourceLimits {
            max_memory_bytes: Some(1),
            ..Default::default()
        }),
        ..configure()
    });
    let (_, event) = child.feed("1");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    // the configuration was dropped, so the host can configure a workable session
    child.create_repl();
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
}

/// A session limited to 100 MB.
fn create_repl_with_memory_limit(child: &mut ChildProc) {
    child.create_repl_with(pb::Configure {
        limits: Some(pb::ResourceLimits {
            max_memory_bytes: Some(100_000_000),
            ..Default::default()
        }),
        ..configure()
    });
}

#[test]
fn amplified_output_is_refused_before_it_is_built() {
    let mut child = ChildProc::spawn();
    create_repl_with_memory_limit(&mut child);
    let (_, event) = child.feed("new Array(1e6).join('x'.repeat(10000))");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
    let (_, event) = child.feed("'<'.repeat(2e7).replace(/</g, '&lt;'.repeat(100))");
    assert_eq!(expect_error(event).exc_type, "MemoryError");
}

#[test]
fn cyclic_garbage_does_not_exhaust_the_memory_limit() {
    let mut child = ChildProc::spawn();
    create_repl_with_memory_limit(&mut child);
    // each function is a cycle with its prototype, holding the array it closes over
    let code = "for (let i = 0; i < 20000; i++) { const b = new Array(2000).fill(0); const f = function () { return b } } 'ok'";
    assert_eq!(child.feed_complete(code), MontyObject::string("ok"));
}

#[test]
fn recursion_limit_is_a_catchable_range_error() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let value = child.feed_complete(
        "function f() { return f(); } let m = ''; try { f(); } catch (e) { m = e.constructor.name + ': ' + e.message; } m",
    );
    assert_eq!(
        value,
        MontyObject::string("RangeError: Maximum call stack size exceeded")
    );
}

// =============================================================================
// Host calls
// =============================================================================

#[test]
fn host_function_call_round_trip() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("add(1, 2) * 2");
    let call = expect_function_call(event);
    assert_eq!(call.function_name, "add");
    assert_eq!(call.object_id, None);
    assert_eq!(call_args(&call), vec![MontyObject::int(1), MontyObject::int(2)]);
    let (_, event) = child.resume_call(call.call_id, ExtFunctionResult::Return(MontyObject::int(3)));
    assert_eq!(expect_complete(event), MontyObject::int(6));
}

#[test]
fn host_function_error_is_catchable() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) =
        child.feed("let caught; try { boom(); } catch (e) { caught = e.constructor.name + ': ' + e.message } caught");
    let call = expect_function_call(event);
    assert_eq!(call.function_name, "boom");
    let exc = monty_types::MontyException::new(monty_types::ExcType::ValueError, Some("bad".to_owned()));
    let (_, event) = child.resume_call(call.call_id, ExtFunctionResult::Error(exc));
    assert_eq!(expect_complete(event), MontyObject::string("Error: bad".to_owned()));
}

#[test]
fn host_function_not_found_is_a_reference_error() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("missing()");
    let call = expect_function_call(event);
    let (_, event) = child.resume_call(call.call_id, ExtFunctionResult::NotFound("missing".to_owned()));
    let error = expect_error(event);
    assert_eq!(error.exc_type, "ReferenceError");
    assert_eq!(error.message.as_deref(), Some("missing is not defined"));
    assert_eq!(child.feed_complete("1 + 1"), MontyObject::int(2));
}

#[test]
fn name_lookup_round_trip_and_caches_the_value() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("answer + 1");
    let pb::worker_event::Kind::NameLookup(lookup) = event else {
        panic!("expected NameLookup, got {event:?}");
    };
    assert_eq!(lookup.name, "answer");
    let (_, event) = child.resume_name_lookup(NameLookupResult::Value(MontyObject::int(41)));
    assert_eq!(expect_complete(event), MontyObject::int(42));
    // the answer is now a global: no second round-trip
    assert_eq!(child.feed_complete("answer"), MontyObject::int(41));
}

#[test]
fn unknown_name_answers() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("typeof thing");
    assert!(matches!(event, pb::worker_event::Kind::NameLookup(_)));
    let (_, event) = child.resume_name_lookup(NameLookupResult::Undefined);
    assert_eq!(expect_complete(event), MontyObject::string("undefined".to_owned()));
    let (_, event) = child.feed("thing");
    assert!(matches!(event, pb::worker_event::Kind::NameLookup(_)));
    let (_, event) = child.resume_name_lookup(NameLookupResult::Undefined);
    let error = expect_error(event);
    assert_eq!(error.exc_type, "ReferenceError");
    assert_eq!(error.message.as_deref(), Some("thing is not defined"));
}

#[test]
fn host_future_settles_a_promise() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("const v = await fetchData('k'); v + 1");
    let call = expect_function_call(event);
    assert_eq!(call.function_name, "fetchData");
    let (_, event) = child.resume_call(call.call_id, ExtFunctionResult::Future(call.call_id));
    let pb::worker_event::Kind::ResolveFutures(resolve) = event else {
        panic!("expected ResolveFutures, got {event:?}");
    };
    assert_eq!(resolve.pending_call_ids.as_slice(), &[call.call_id]);
    child.send(pb::client_request::Kind::ResumeFutures(future_results_to_proto(vec![
        (call.call_id, ExtFunctionResult::Return(MontyObject::int(20))),
    ])));
    let (_, event) = child.recv_turn();
    assert_eq!(expect_complete(event), MontyObject::int(21));
}

#[test]
fn host_call_inside_a_builtin_callback_is_an_error() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("[1, 2].map((x) => host(x))");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "TypeError");
    assert_eq!(
        error.message.as_deref(),
        Some("Host function 'host' cannot be called from a callback run by a builtin")
    );
}

// =============================================================================
// OS policy
// =============================================================================

#[test]
fn fixed_clock_drives_date() {
    let mut child = ChildProc::spawn();
    let os_policy = OsPolicy {
        datetime: DateTimeSource::Fixed {
            unix_seconds: 1_700_000_000,
            microsecond: 250_000,
        },
        ..OsPolicy::default()
    };
    child.create_repl_with(pb::Configure {
        os_policy: Some((&os_policy).into()),
        ..configure()
    });
    assert_eq!(child.feed_complete("Date.now()"), MontyObject::int(1_700_000_000_250));
    assert_eq!(
        child.feed_complete("new Date().toISOString()"),
        MontyObject::string("2023-11-14T22:13:20.250Z".to_owned())
    );
}

#[test]
fn host_clock_suspends_with_an_os_call() {
    let mut child = ChildProc::spawn();
    let os_policy = OsPolicy {
        datetime: DateTimeSource::CallHost,
        ..OsPolicy::default()
    };
    child.create_repl_with(pb::Configure {
        os_policy: Some((&os_policy).into()),
        ..configure()
    });
    let (_, event) = child.feed("Date.now() + 1");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert!(matches!(call.call, Some(pb::os_call::Call::Time(_))), "{call:?}");
    let (_, event) = child.resume_call(call.call_id, ExtFunctionResult::Return(MontyObject::float(1.5)));
    assert_eq!(expect_complete(event), MontyObject::int(1501));
    // inside a builtin's callback the clock cannot suspend
    let (_, event) = child.feed("[1].map(() => Date.now())");
    let error = expect_error(event);
    assert_eq!(error.exc_type, "TypeError");
    assert_eq!(
        error.message.as_deref(),
        Some("The host clock cannot be read from a callback run by a builtin")
    );
}

#[test]
fn abort_feed_is_uncatchable() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let code = "for (;;) { try { host() } catch { console.log('caught') } finally { console.log('finally') } }";
    let (_, event) = child.feed(code);
    expect_function_call(event);
    child.send(pb::client_request::Kind::AbortFeed(pb::AbortFeed {
        exception: Some(pb::RaisedException {
            exc_type: "RuntimeError".to_owned(),
            message: Some("cancelled".to_owned()),
            ..Default::default()
        }),
    }));
    let (prints, event) = child.recv_turn();
    assert!(prints.is_empty(), "{prints:?}");
    let error = expect_error(event);
    assert_eq!(
        (error.exc_type.as_str(), error.message.as_deref()),
        ("RuntimeError", Some("cancelled"))
    );
}

#[test]
fn the_turn_budget_resets_at_each_resume() {
    let mut child = ChildProc::spawn();
    child.create_repl_with(pb::Configure {
        limits: Some(pb::ResourceLimits {
            max_turn_duration_micros: Some(400_000),
            ..Default::default()
        }),
        ..configure()
    });
    // four turns of 150 ms: each fits the turn budget, together they do not
    let code = "for (let i = 0; i < 4; i++) { const t = Date.now(); while (Date.now() - t < 150) {} host(i) } 'done'";
    let (_, mut event) = child.feed(code);
    for _ in 0..4 {
        let call = expect_function_call(event);
        (_, event) = child.resume_call(call.call_id, ExtFunctionResult::Return(MontyObject::none()));
    }
    assert_eq!(expect_complete(event), MontyObject::string("done"));
}

#[test]
fn an_import_reads_the_module_from_the_host() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("import { answer } from './lib/answer.ts'; answer + 1");
    let pb::worker_event::Kind::OsCall(call) = event else {
        panic!("expected OsCall, got {event:?}");
    };
    assert_eq!(call.call, Some(pb::os_call::Call::ReadText("/lib/answer.ts".into())));
    let source = MontyObject::string("export const answer: number = 41;");
    let (_, event) = child.resume_call(call.call_id, ExtFunctionResult::Return(source));
    assert_eq!(expect_complete(event), MontyObject::int(42));
    // the module stays loaded for later feeds
    assert_eq!(
        child.feed_complete("import * as lib from '/lib/answer.ts'; lib.answer"),
        MontyObject::int(41)
    );
}

// =============================================================================
// Dumps
// =============================================================================

fn dump(child: &mut ChildProc) -> BudgetVec<u8> {
    child.send(pb::client_request::Kind::Dump(pb::Dump {}));
    match child.recv() {
        pb::worker_event::Kind::DumpResult(dump) => dump.state,
        other => panic!("expected DumpResult, got {other:?}"),
    }
}

#[test]
fn idle_session_survives_a_dump_and_load() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    child.feed_complete("let total = 40; const re = /a(b)/; class Pt { constructor(x) { this.x = x; } } const pts = [new Pt(1), new Pt(2)];");
    child.feed_complete("function* gen() { yield total; } const g = gen(); const m = new Map([[1, 'one']]);");
    child.feed_complete("const tag = Symbol.for('app.tag'); const u8 = new Uint8Array([1, 2, 3, 4]); const u16 = new Uint16Array(u8.buffer, 2);");
    let state = dump(&mut child);
    drop(child);

    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state }));
    let (_, event) = fresh.recv_turn();
    assert!(matches!(event, pb::worker_event::Kind::Ok(_)), "{event:?}");
    assert_eq!(fresh.feed_complete("total += 2; total"), MontyObject::int(42));
    assert_eq!(
        fresh.feed_complete("re.exec('xab')[1] + pts.map((p) => p.x).join() + g.next().value + m.get(1)"),
        MontyObject::string("b1,242one".to_owned())
    );
    // views still share their buffer after a load
    assert_eq!(
        fresh.feed_complete("u8[2] = 0; u8[3] = 1; u16[0]"),
        MontyObject::int(256)
    );
    // the registry is rebuilt from the loaded symbols
    assert_eq!(
        fresh.feed_complete("tag === Symbol.for('app.tag') && Symbol.keyFor(tag)"),
        MontyObject::string("app.tag".to_owned())
    );
    let (_, event) = fresh.feed("undefinedName");
    assert!(matches!(event, pb::worker_event::Kind::NameLookup(_)), "{event:?}");
}

#[test]
fn suspended_feed_survives_a_dump_and_load() {
    let mut child = ChildProc::spawn();
    child.create_repl();
    let (_, event) = child.feed("let seen = []; async function run() { seen.push(await fetchData(1)); return seen.join('|') + host2(2); } run()");
    let call = expect_function_call(event);
    assert_eq!(call.function_name, "fetchData");
    let state = dump(&mut child);
    drop(child);

    let mut fresh = ChildProc::spawn();
    fresh.send(pb::client_request::Kind::Load(pb::Load { state }));
    let (_, event) = fresh.recv_turn();
    let restored = expect_function_call(event);
    assert_eq!(restored.function_name, "fetchData");
    assert_eq!(restored.call_id, call.call_id);
    let (_, event) = fresh.resume_call(
        restored.call_id,
        ExtFunctionResult::Return(MontyObject::string("a".to_owned())),
    );
    let second = expect_function_call(event);
    assert_eq!(second.function_name, "host2");
    assert_eq!(call_args(&second), vec![MontyObject::int(2)]);
    let (_, event) = fresh.resume_call(
        second.call_id,
        ExtFunctionResult::Return(MontyObject::string("!".to_owned())),
    );
    let value = expect_complete(event);
    // the module's completion value is the promise, which exports as its repr
    assert_eq!(value, MontyObject::repr("#<Promise>".to_owned()));
    assert_eq!(
        fresh.feed_complete("seen"),
        MontyObject::list(vec![MontyObject::string("a".to_owned())])
    );
}
