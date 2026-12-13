//! Tests for async edge cases around ResolveFutures::resume behavior.
//!
//! These tests verify the behavior of the async execution model, specifically around
//! resolving external futures incrementally via `ResolveFutures::resume()`.

use std::{thread, time::Duration};

use monty::{Dump, MontyRun, OsCall, ResolveFutures, RunProgress, Session, SessionRef, dump};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, NameLookupResult, PrintWriter,
    ResourceTracker,
};

/// Starts a snippet and resolves external names without answering its first call.
fn start_external(code: &str) -> RunProgress {
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    resolve_name_lookups(
        runner
            .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap(),
    )
    .unwrap()
}

/// Sequential eager awaits retain container results without yielding ResolveFutures.
#[test]
fn allow_eager_await_sequential_results_and_errors() {
    let mut progress = start_external("a = await foo()\nb = await foo()\n[a, b]");
    for n in [1, 2] {
        let call = progress.into_function_call().unwrap();
        assert!(call.allow_eager_await);
        progress = call
            .resume_eager(Ok(MontyObject::list([MontyObject::int(n)])), PrintWriter::Stdout)
            .unwrap();
    }
    assert_eq!(
        progress.into_complete().unwrap(),
        MontyObject::list([
            MontyObject::list([MontyObject::int(1)]),
            MontyObject::list([MontyObject::int(2)]),
        ])
    );

    let call = start_external("try:\n    await foo()\nexcept ValueError as e:\n    result = str(e)\nresult")
        .into_function_call()
        .unwrap();
    assert!(call.allow_eager_await);
    let progress = call
        .resume_eager(
            Err(MontyException::new(ExcType::ValueError, Some("failed".to_owned()))),
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(
        progress.into_complete().unwrap(),
        MontyObject::string("failed".to_owned())
    );
}

/// The hint does not change ordinary sync returns or require hosts to use eager resolution.
#[test]
fn allow_eager_await_keeps_existing_resume_semantics() {
    let call = start_external("await foo()").into_function_call().unwrap();
    assert!(call.allow_eager_await);
    let err = call.resume(MontyObject::int(42), PrintWriter::Stdout).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::TypeError);

    let call = start_external("await foo()").into_function_call().unwrap();
    let call_id = call.call_id;
    let waiting = call
        .resume_pending(PrintWriter::Stdout)
        .unwrap()
        .into_resolve_futures()
        .unwrap();
    let done = waiting
        .resume(
            vec![(call_id, ExtFunctionResult::Return(MontyObject::int(42)))],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(done.into_complete().unwrap(), MontyObject::int(42));
}

/// A discarded Task handle must stay alive until its completion is delivered.
///
/// The creator parks on an external call, the scheduler runs the fire-and-forget
/// child, and completion takes the handle reference before cancelling the task.
#[test]
fn fire_and_forget_task_completes_while_creator_awaits_external() {
    let code = r"
import asyncio

done = []

async def child():
    done.append('child')

async def main():
    asyncio.create_task(child())
    await foo()
    return done

await main()
";

    let (state, call_ids) = drive_to_resolve_futures(start_external(code));
    assert_eq!(call_ids.len(), 1);

    let progress = state
        .resume(
            vec![(call_ids[0], ExtFunctionResult::Return(MontyObject::string("ok")))],
            PrintWriter::Stdout,
        )
        .unwrap();

    assert_eq!(
        progress.into_complete().unwrap(),
        MontyObject::list([MontyObject::string("child")])
    );
}

/// The failure path takes the same handle reference before cancelling the task.
#[test]
fn fire_and_forget_task_failure_while_creator_awaits_external() {
    let code = r"
import asyncio

done = []

async def child():
    done.append('child')
    raise ValueError('bad')

async def main():
    asyncio.create_task(child())
    await foo()
    return done

await main()
";

    let (state, call_ids) = drive_to_resolve_futures(start_external(code));
    assert_eq!(call_ids.len(), 1);

    let progress = state
        .resume(
            vec![(call_ids[0], ExtFunctionResult::Return(MontyObject::string("ok")))],
            PrintWriter::Stdout,
        )
        .unwrap();

    assert_eq!(
        progress.into_complete().unwrap(),
        MontyObject::list([MontyObject::string("child")])
    );
}

/// Deferred calls, ready siblings, and earlier pending futures must retain concurrency.
#[test]
fn allow_eager_await_excludes_competing_work() {
    for code in [
        "import asyncio\nawait asyncio.gather(foo(), foo())",
        "import asyncio\nasync def task():\n    return await foo()\nawait asyncio.gather(task(), task())",
        "f = foo()\nx = await foo()\nawait f",
    ] {
        let mut progress = start_external(code);
        let mut results = Vec::new();
        loop {
            match progress {
                RunProgress::FunctionCall(call) => {
                    assert!(!call.allow_eager_await, "incorrect eager hint for {code}");
                    results.push((call.call_id, ExtFunctionResult::Return(MontyObject::int(1))));
                    progress = resolve_name_lookups(call.resume_pending(PrintWriter::Stdout).unwrap()).unwrap();
                }
                RunProgress::ResolveFutures(waiting) => {
                    assert_eq!(results.len(), 2);
                    assert!(
                        waiting
                            .resume(results, PrintWriter::Stdout)
                            .unwrap()
                            .into_complete()
                            .is_some()
                    );
                    break;
                }
                other => panic!("unexpected progress: {other:?}"),
            }
        }
    }
}

/// Helper to create a MontyRun for async external function tests.
///
/// Sets up an async function that calls two async external functions (`foo` and `bar`)
/// via asyncio.gather and returns their sum.
fn create_gather_two_runner() -> MontyRun {
    let code = r"
import asyncio

async def main():
    a, b = await asyncio.gather(foo(), bar())
    return a + b

await main()
";
    MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap()
}

/// Helper to create a MontyRun for async external function tests with three functions.
fn create_gather_three_runner() -> MontyRun {
    let code = r"
import asyncio

async def main():
    a, b, c = await asyncio.gather(foo(), bar(), baz())
    return a + b + c

await main()
";
    MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap()
}

/// Resolves consecutive `NameLookup` yields by providing a `Function` object for each name.
fn resolve_name_lookups(mut progress: RunProgress) -> Result<RunProgress, MontyException> {
    while let RunProgress::NameLookup(lookup) = progress {
        let name = lookup.name.clone();
        progress = lookup.resume(
            NameLookupResult::Value(MontyObject::function(name, None)),
            PrintWriter::Stdout,
        )?;
    }
    Ok(progress)
}

/// Helper to drive execution through external calls until we get ResolveFutures.
///
/// Returns (pending_call_ids, state, collected_call_ids) where collected_call_ids
/// are the call_ids from all the FunctionCalls we processed with resume_pending().
fn drive_to_resolve_futures(mut progress: RunProgress) -> (ResolveFutures, Vec<u32>) {
    let mut collected_call_ids = Vec::new();

    loop {
        match progress {
            RunProgress::NameLookup(lookup) => {
                let name = lookup.name.clone();
                progress = lookup
                    .resume(
                        NameLookupResult::Value(MontyObject::function(name, None)),
                        PrintWriter::Stdout,
                    )
                    .unwrap();
            }
            RunProgress::FunctionCall(call) => {
                collected_call_ids.push(call.call_id);
                progress = call.resume_pending(PrintWriter::Stdout).unwrap();
            }
            RunProgress::ResolveFutures(state) => {
                return (state, collected_call_ids);
            }
            RunProgress::Complete(_) => {
                panic!("unexpected Complete before ResolveFutures");
            }
            RunProgress::OsCall(call) => {
                panic!("unexpected OsCall: {:?}", call.function_call.name());
            }
        }
    }
}

/// Return the encoded size and two independent continuations, one live and one restored.
fn checkpoint_branches(progress: RunProgress) -> (usize, [RunProgress; 2]) {
    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected a running session");
    };
    (bytes.len(), [progress, *restored])
}

/// Measure growth between two checkpoints so fixed program and session costs cancel out.
#[test]
fn compact_task_checkpoints_scale_with_live_state() {
    let checkpoint_size = |count: u16| {
        let code = format!(
            r"
import asyncio
async def child():
    return await exchange()
tasks = [asyncio.create_task(child()) for _ in range({count})]
assert await asyncio.gather(*tasks) == list(range({count}))
"
        );
        let (wait, ids) = drive_to_resolve_futures(start_external(&code));
        assert_eq!(ids.len(), usize::from(count));
        let (size, branches) = checkpoint_branches(RunProgress::ResolveFutures(wait));
        for branch in branches {
            let replies = (0..count)
                .zip(&ids)
                .rev()
                .map(|(index, &id)| (id, ExtFunctionResult::Return(MontyObject::int(index.into()))))
                .collect();
            let result = branch
                .into_resolve_futures()
                .unwrap()
                .resume(replies, PrintWriter::Disabled)
                .unwrap();
            assert_eq!(result.into_complete().unwrap(), MontyObject::none());
        }
        size
    };
    // Each child used to add over 1,100 bytes. Allow room for wider IDs.
    let growth = checkpoint_size(40) - checkpoint_size(8);
    assert!(growth < 32 * 800, "32 additional tasks added {growth} bytes");
}

/// A settled sleep still yields to the ready queue after restoring the host checkpoint.
#[test]
fn restored_settled_sleep_yields_to_a_ready_task() {
    let progress = start_external(
        r"
import asyncio
events = []
async def child():
    events.append('child')
async def main():
    ready = asyncio.sleep(0, 42)
    task = asyncio.create_task(child())
    checkpoint()
    assert await ready == 42
    assert events == ['child']
    await task
    return True
asyncio.run(main())
",
    );
    let (_, branches) = checkpoint_branches(progress);
    for branch in branches {
        let call = branch.into_function_call().unwrap();
        assert_eq!(call.function_name, "checkpoint");
        let result = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
        assert_eq!(result.into_complete().unwrap(), MontyObject::bool(true));
    }
}

/// The sibling parks the pattern's descriptor frame in the scheduler during the dump.
#[test]
fn restored_task_keeps_descriptor_match_result() {
    let (wait, ids) = drive_to_resolve_futures(start_external(
        r"
import asyncio
async def read():
    return await exchange()
class Record:
    @property
    def value(self):
        return asyncio.run(read())
async def inspect():
    match Record():
        case Record(value=42):
            return True
        case _:
            return False
assert await asyncio.gather(inspect(), read()) == [True, 7]
",
    ));
    let [first, second] = ids[..] else {
        panic!("expected two pending calls")
    };
    let (_, branches) = checkpoint_branches(RunProgress::ResolveFutures(wait));
    for branch in branches {
        let replies = vec![
            (second, ExtFunctionResult::Return(MontyObject::int(7))),
            (first, ExtFunctionResult::Return(MontyObject::int(42))),
        ];
        let result = branch
            .into_resolve_futures()
            .unwrap()
            .resume(replies, PrintWriter::Disabled)
            .unwrap();
        assert_eq!(result.into_complete().unwrap(), MontyObject::none());
    }
}

// === Test: Suspended task stack stays alive across GC ===

#[test]
#[cfg(feature = "test-hooks")]
fn suspended_task_stack_survives_forced_gc() {
    let code = r"
import asyncio

async def parked():
    x = [1, 2, 3]
    _ = await async_call(7)
    assert x == [1, 2, 3]
    return len(x)

async def ready():
    return 10

await asyncio.gather(parked(), ready())
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);
    assert_eq!(
        call_ids.len(),
        1,
        "expected the parked task to yield one external future"
    );

    let state = state.__force_gc_for_tests();
    let progress = state
        .resume(
            vec![(call_ids[0], ExtFunctionResult::Return(MontyObject::int(99)))],
            PrintWriter::Stdout,
        )
        .unwrap();

    let result = progress
        .into_complete()
        .expect("should complete after resuming parked task");
    assert_eq!(result, MontyObject::list([MontyObject::int(3), MontyObject::int(10)]),);
}

// === Test: Resume with all call_ids at once ===

#[test]
fn resume_with_all_call_ids() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);
    assert_eq!(call_ids.len(), 2, "should have 2 pending calls");

    // Resume with all results at once
    let results = vec![
        (call_ids[0], ExtFunctionResult::Return(MontyObject::int(10))),
        (call_ids[1], ExtFunctionResult::Return(MontyObject::int(32))),
    ];

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(42));
}

// === Test: Resume with partial results ===

#[test]
fn resume_with_partial_results() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // Resume with only the first result
    let results = vec![(call_ids[0], ExtFunctionResult::Return(MontyObject::int(10)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // Should still need more futures resolved
    let state = progress.into_resolve_futures().expect("should still need futures");

    // Resume with the second result
    let results = vec![(call_ids[1], ExtFunctionResult::Return(MontyObject::int(32)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(42));
}

// === Test: Resume with unknown call_id ===

#[test]
fn resume_with_unknown_call_id() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, _call_ids) = drive_to_resolve_futures(progress);

    // Resume with an unknown call_id
    let results = vec![(9999, ExtFunctionResult::Return(MontyObject::int(10)))];
    let result = state.resume(results, PrintWriter::Stdout);

    assert!(result.is_err(), "should error on unknown call_id");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::RuntimeError);
    let msg = exc.message().unwrap();
    assert!(
        msg.contains("unknown call_id 9999"),
        "error should mention unknown call_id, got: {msg}"
    );
}

// === Test: Resume with empty results ===

#[test]
fn resume_with_empty_results() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // Resume with empty results - should still be blocked
    let results: Vec<(u32, ExtFunctionResult)> = vec![];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // Should still need futures resolved
    let state = progress.into_resolve_futures().expect("should still need futures");

    // Now resolve everything
    let results = vec![
        (call_ids[0], ExtFunctionResult::Return(MontyObject::int(10))),
        (call_ids[1], ExtFunctionResult::Return(MontyObject::int(32))),
    ];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(42));
}

/// A resolved wait input is converted while no task is runnable; that delivery
/// must still be charged to the execution clock, or a host batch is free work.
#[test]
fn resolving_a_large_wait_input_is_charged_to_the_clock() {
    let runner = MontyRun::new(
        "import asyncio\nf1 = foo()\nf2 = bar()\nawait asyncio.wait([f1, f2])".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let (state, call_ids) = drive_to_resolve_futures(progress);
    assert_eq!(call_ids.len(), 2);
    let before = state.tracker().elapsed();
    let large = MontyObject::list((0..100_000).map(MontyObject::int));
    let progress = state
        .resume(
            vec![(call_ids[0], ExtFunctionResult::Return(large))],
            PrintWriter::Stdout,
        )
        .unwrap();
    let state = progress
        .into_resolve_futures()
        .expect("one wait input is still pending");
    assert!(
        state.tracker().elapsed() > before,
        "delivering the result should be charged to the execution clock"
    );
    // Finish the turn so the suspended heap is torn down through the VM.
    let progress = state
        .resume(
            vec![(call_ids[1], ExtFunctionResult::Return(MontyObject::int(0)))],
            PrintWriter::Stdout,
        )
        .unwrap();
    progress.into_complete().expect("wait completes");
}

// === Test: Resume with error result ===

#[test]
fn resume_with_error_result() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // Resume with one success and one error
    let results = vec![
        (call_ids[0], ExtFunctionResult::Return(MontyObject::int(10))),
        (
            call_ids[1],
            ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("test error".to_string()))),
        ),
    ];

    let result = state.resume(results, PrintWriter::Stdout);

    // Should propagate the error
    assert!(result.is_err(), "should propagate error");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::ValueError);
    assert_eq!(exc.message(), Some("test error"));
}

// === Test: Resume with three functions, reversed order ===

#[test]
fn resume_with_reversed_order() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // Resume with results in reverse order - should still work
    let results = vec![
        (call_ids[1], ExtFunctionResult::Return(MontyObject::int(32))), // bar() = 32
        (call_ids[0], ExtFunctionResult::Return(MontyObject::int(10))), // foo() = 10
    ];

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(42));
}

// === Test: Three-way gather with incremental resolution ===

#[test]
fn three_way_gather_incremental() {
    let runner = create_gather_three_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);
    assert_eq!(call_ids.len(), 3, "should have 3 pending calls");

    // Resolve one at a time
    let results = vec![(call_ids[0], ExtFunctionResult::Return(MontyObject::int(100)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let state = progress.into_resolve_futures().expect("need more");

    let results = vec![(call_ids[1], ExtFunctionResult::Return(MontyObject::int(200)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let state = progress.into_resolve_futures().expect("need more");

    let results = vec![(call_ids[2], ExtFunctionResult::Return(MontyObject::int(300)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(600));
}

// === Test: Duplicate call_id in results (should be fine - second is ignored) ===

#[test]
fn resume_with_duplicate_call_id() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // Include duplicate - second value should be ignored
    let results = vec![
        (call_ids[0], ExtFunctionResult::Return(MontyObject::int(10))),
        (call_ids[0], ExtFunctionResult::Return(MontyObject::int(99))), // duplicate - ignored!
        (call_ids[1], ExtFunctionResult::Return(MontyObject::int(32))),
    ];

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(42));
}

// === Test: gather_error_propagated_as_exception ===

#[test]
fn gather_error_propagated_as_exception() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // Both fail with errors
    let results = vec![
        (
            call_ids[0],
            ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("foo error".to_string()))),
        ),
        (
            call_ids[1],
            ExtFunctionResult::Error(MontyException::new(
                ExcType::RuntimeError,
                Some("bar error".to_string()),
            )),
        ),
    ];

    let result = state.resume(results, PrintWriter::Stdout);

    // One of the errors should propagate (implementation may choose either)
    assert!(result.is_err(), "should propagate an error");
}

// === Test: Sequential awaits - second fails ===

fn create_sequential_awaits_runner() -> MontyRun {
    let code = r"
import asyncio

async def main():
    a = await foo()
    b = await bar()
    return a + b

await main()
";
    MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap()
}

#[test]
fn sequential_awaits_second_fails() {
    let runner = create_sequential_awaits_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let progress = resolve_name_lookups(progress).unwrap();

    // First external call (foo)
    let RunProgress::FunctionCall(call) = progress else {
        panic!("expected FunctionCall for foo");
    };
    let foo_call_id = call.call_id;
    let progress = call.resume_pending(PrintWriter::Stdout).unwrap();

    // Should yield for resolution
    let state = progress.into_resolve_futures().expect("should need foo resolved");
    assert_eq!(state.pending_call_ids(), vec![foo_call_id]);

    // Resolve foo successfully
    let results = vec![(foo_call_id, ExtFunctionResult::Return(MontyObject::int(10)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let progress = resolve_name_lookups(progress).unwrap();

    // Second external call (bar)
    let RunProgress::FunctionCall(call) = progress else {
        panic!("expected FunctionCall for bar");
    };
    let bar_call_id = call.call_id;
    let progress = call.resume_pending(PrintWriter::Stdout).unwrap();

    // Should yield for resolution
    let state = progress.into_resolve_futures().expect("should need bar resolved");
    assert_eq!(state.pending_call_ids(), vec![bar_call_id]);

    // Fail bar with an exception
    let results = vec![(
        bar_call_id,
        ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("bar failed".to_string()))),
    )];

    let result = state.resume(results, PrintWriter::Stdout);

    assert!(result.is_err(), "should propagate bar's error");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::ValueError);
    assert_eq!(exc.message(), Some("bar failed"));
}

// === Test: Sequential awaits - first fails ===

#[test]
fn sequential_awaits_first_fails() {
    let runner = create_sequential_awaits_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let progress = resolve_name_lookups(progress).unwrap();

    // First external call (foo)
    let RunProgress::FunctionCall(call) = progress else {
        panic!("expected FunctionCall for foo");
    };
    let foo_call_id = call.call_id;
    let progress = call.resume_pending(PrintWriter::Stdout).unwrap();

    let state = progress.into_resolve_futures().expect("should need foo resolved");

    // Fail foo with an exception - bar should never be called
    let results = vec![(
        foo_call_id,
        ExtFunctionResult::Error(MontyException::new(
            ExcType::RuntimeError,
            Some("foo failed early".to_string()),
        )),
    )];

    let result = state.resume(results, PrintWriter::Stdout);

    assert!(result.is_err(), "should propagate foo's error");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::RuntimeError);
    assert_eq!(exc.message(), Some("foo failed early"));
}

// === Test: Gather - first external fails before second is resolved ===

#[test]
fn gather_first_external_fails_immediately() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);
    assert_eq!(call_ids.len(), 2, "should have 2 calls");

    // Resolve first call with error, second with success
    let results = vec![(
        call_ids[0],
        ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("foo failed".to_string()))),
    )];

    let result = state.resume(results, PrintWriter::Stdout);

    // Error should propagate immediately (no need to resolve second)
    assert!(result.is_err(), "should propagate foo's error immediately");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::ValueError);
    assert_eq!(exc.message(), Some("foo failed"));
}

// === Test: Gather - a coroutine child whose external call fails is dropped ===

/// An unhandled host rejection must release the child task while its siblings keep running.
#[test]
#[cfg(feature = "test-hooks")]
fn gather_coroutine_child_dropped_when_its_external_fails() {
    let code = r"
import asyncio

async def child():
    return await foo()

async def sibling():
    return await bar()

async def main():
    try:
        await asyncio.gather(child(), sibling())
    except ValueError as exc:
        assert str(exc) == 'foo failed'
    return await baz()

await main()
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);
    assert_eq!(call_ids.len(), 2, "child and sibling each yield one external call");
    // main, child, sibling.
    assert_eq!(state.__live_task_count_for_tests(), 3);

    // Fail the child's call, leaving the sibling's outstanding.
    let progress = state
        .resume(
            vec![(
                call_ids[0],
                ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("foo failed".to_string()))),
            )],
            PrintWriter::Stdout,
        )
        .unwrap();

    let RunProgress::FunctionCall(call) = progress else {
        panic!("expected main to reach `baz` after catching the error");
    };
    let baz_id = call.call_id;
    let RunProgress::ResolveFutures(state) = call.resume_pending(PrintWriter::Stdout).unwrap() else {
        panic!("expected to suspend on `baz`");
    };

    // The child is gone; the sibling is still parked on `bar`, as CPython
    // leaves it on the loop.
    assert_eq!(state.__live_task_count_for_tests(), 2);

    let progress = state
        .resume(
            vec![(baz_id, ExtFunctionResult::Return(MontyObject::int(11)))],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(progress.into_complete().expect("should complete"), MontyObject::int(11));
}

// === Test: Gather - second external fails ===

#[test]
fn gather_second_external_fails() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // Resolve second call with error
    let results = vec![(
        call_ids[1],
        ExtFunctionResult::Error(MontyException::new(
            ExcType::RuntimeError,
            Some("bar failed".to_string()),
        )),
    )];

    let result = state.resume(results, PrintWriter::Stdout);

    assert!(result.is_err(), "should propagate bar's error");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::RuntimeError);
    assert_eq!(exc.message(), Some("bar failed"));
}

// === Test: Both gather tasks fail ===

#[test]
fn gather_both_fail() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    let results = vec![
        (
            call_ids[0],
            ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("foo failed".to_string()))),
        ),
        (
            call_ids[1],
            ExtFunctionResult::Error(MontyException::new(
                ExcType::RuntimeError,
                Some("bar failed".to_string()),
            )),
        ),
    ];

    let result = state.resume(results, PrintWriter::Stdout);
    assert!(result.is_err(), "should propagate one of the errors");
}

/// A host batch must deliver the first failure whether the surviving sibling fails or returns.
#[test]
fn gather_child_failure_survives_batch() {
    for gather in [
        "asyncio.gather(child(), child())",
        "asyncio.gather(asyncio.gather(child()), child())",
        "asyncio.gather(parent(), parent())",
    ] {
        for (reverse, second_fails) in [(false, false), (false, true), (true, false), (true, true)] {
            let code = format!(
                r"
import asyncio

async def child():
    return await host_call()

async def parent():
    return await asyncio.gather(child())

await {gather}
"
            );
            let (state, mut call_ids) = drive_to_resolve_futures(start_external(&code));
            assert_eq!(call_ids.len(), 2);
            if reverse {
                call_ids.reverse();
            }
            let error = state
                .resume(
                    vec![
                        (
                            call_ids[0],
                            ExtFunctionResult::Error(MontyException::new(
                                ExcType::ValueError,
                                Some("first failure".to_owned()),
                            )),
                        ),
                        (
                            call_ids[1],
                            if second_fails {
                                ExtFunctionResult::Error(MontyException::new(
                                    ExcType::TypeError,
                                    Some("second failure".to_owned()),
                                ))
                            } else {
                                ExtFunctionResult::Return(MontyObject::list([MontyObject::int(42)]))
                            },
                        ),
                    ],
                    PrintWriter::Stdout,
                )
                .unwrap_err();
            assert_eq!(
                error.exc_type(),
                ExcType::ValueError,
                "{gather}, reverse={reverse}, second_fails={second_fails}"
            );
            assert_eq!(error.message(), Some("first failure"));
        }
    }
}

/// Host rejections must reach each child's handlers before deciding whether its gather failed.
#[test]
fn gather_children_catch_batched_rejections() {
    let code = r"
import asyncio
log = []

async def child(index):
    try:
        return await host_call()
    except ValueError as exc:
        log.append(str(exc))
        return index
    finally:
        log.append('finally ' + str(index))

results = await asyncio.gather(child(0), child(1))
[results, log]
";
    for order in [[0, 1], [1, 0]] {
        let (state, calls) = drive_to_resolve_futures(start_external(code));
        assert_eq!(calls.len(), 2);
        let results = order
            .into_iter()
            .map(|i| {
                (
                    calls[i],
                    ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some(format!("error {i}")))),
                )
            })
            .collect();
        let result = state
            .resume(results, PrintWriter::Stdout)
            .unwrap()
            .into_complete()
            .unwrap();
        let log = order
            .into_iter()
            .flat_map(|i| [format!("error {i}"), format!("finally {i}")])
            .map(MontyObject::string);
        assert_eq!(
            result,
            MontyObject::list([
                MontyObject::list([MontyObject::int(0), MontyObject::int(1)]),
                MontyObject::list(log),
            ])
        );
    }
}

/// Cleanup may suspend before an unhandled rejection reaches the gather's waiter.
#[test]
fn gather_child_finally_suspends_before_propagating() {
    let code = r"
import asyncio
log = []

async def child():
    try:
        await host_call()
    finally:
        log.append('cleanup started')
        await cleanup_call()
        log.append('cleanup finished')

try:
    await asyncio.gather(child())
except ValueError as exc:
    log.append(str(exc))
log
";
    let (state, calls) = drive_to_resolve_futures(start_external(code));
    let progress = state
        .resume(
            vec![(
                calls[0],
                ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("rejected".to_owned()))),
            )],
            PrintWriter::Stdout,
        )
        .unwrap();
    let (state, calls) = drive_collecting_calls(progress);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "cleanup_call");
    let result = state
        .resume(
            vec![(calls[0].0, ExtFunctionResult::Return(MontyObject::none()))],
            PrintWriter::Stdout,
        )
        .unwrap()
        .into_complete()
        .unwrap();
    assert_eq!(
        result,
        MontyObject::list(
            ["cleanup started", "cleanup finished", "rejected"]
                .map(|s| MontyObject::string(s.to_owned()))
                .to_vec()
        )
    );
}

/// A caught gather failure must leave a sibling's batched exception available to its own handler.
#[test]
fn gather_batched_failures_are_caught_by_waiter_and_sibling() {
    let code = r"
import asyncio

log = []

async def child():
    return await host_call()

async def sibling():
    try:
        await host_call()
    except TypeError as exc:
        log.append(str(exc))
    log.append(await sibling_tail())

try:
    await asyncio.gather(child(), sibling())
except ValueError as exc:
    log.append(str(exc))
await main_tail()
sorted(log)
";
    let (state, call_ids) = drive_to_resolve_futures(start_external(code));
    assert_eq!(call_ids.len(), 2);
    let progress = state
        .resume(
            vec![
                (
                    call_ids[0],
                    ExtFunctionResult::Error(MontyException::new(
                        ExcType::ValueError,
                        Some("first failure".to_owned()),
                    )),
                ),
                (
                    call_ids[1],
                    ExtFunctionResult::Error(MontyException::new(
                        ExcType::TypeError,
                        Some("second failure".to_owned()),
                    )),
                ),
            ],
            PrintWriter::Stdout,
        )
        .unwrap();

    // Both handlers continue through a host suspension, preserving any queued exception.
    let dumped = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(loaded) = Dump::load(&dumped).unwrap().state else {
        panic!("expected a running session");
    };
    for progress in [progress, *loaded] {
        let (state, calls) = drive_collecting_calls(progress);
        assert_eq!(calls.len(), 2);
        let sibling_tail = calls.iter().find(|(_, name)| name == "sibling_tail").unwrap().0;
        let main_tail = calls.iter().find(|(_, name)| name == "main_tail").unwrap().0;
        let state = state
            .resume(
                vec![(
                    sibling_tail,
                    ExtFunctionResult::Return(MontyObject::string("finished".to_owned())),
                )],
                PrintWriter::Stdout,
            )
            .unwrap()
            .into_resolve_futures()
            .unwrap();
        assert_eq!(state.pending_call_ids(), &[main_tail]);
        let result = state
            .resume(
                vec![(main_tail, ExtFunctionResult::Return(MontyObject::none()))],
                PrintWriter::Stdout,
            )
            .unwrap()
            .into_complete()
            .unwrap();
        assert_eq!(
            result,
            MontyObject::list(
                ["finished", "first failure", "second failure"]
                    .map(|s| MontyObject::string(s.to_owned()))
                    .to_vec()
            )
        );
    }
}

// === Test: Three-way gather, partial error ===

#[test]
fn three_way_gather_partial_error() {
    let runner = create_gather_three_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // First and third succeed, second fails
    let results = vec![
        (call_ids[0], ExtFunctionResult::Return(MontyObject::int(100))),
        (
            call_ids[1],
            ExtFunctionResult::Error(MontyException::new(
                ExcType::TypeError,
                Some("bar type error".to_string()),
            )),
        ),
        (call_ids[2], ExtFunctionResult::Return(MontyObject::int(300))),
    ];

    let result = state.resume(results, PrintWriter::Stdout);
    assert!(result.is_err(), "should propagate bar's error");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::TypeError);
}

// === Test: Incremental resolution with error on second round ===

#[test]
fn incremental_resolution_error_on_second_round() {
    let runner = create_gather_two_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    // First resolve one successfully
    let results = vec![(call_ids[0], ExtFunctionResult::Return(MontyObject::int(100)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let state = progress.into_resolve_futures().expect("need more");

    // Then fail the second
    let results = vec![(
        call_ids[1],
        ExtFunctionResult::Error(MontyException::new(
            ExcType::ValueError,
            Some("delayed failure".to_string()),
        )),
    )];

    let result = state.resume(results, PrintWriter::Stdout);
    assert!(result.is_err(), "should propagate delayed error");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::ValueError);
    assert_eq!(exc.message(), Some("delayed failure"));
}

// === Test: Partial resolution with mixed coroutine task + direct external call ===
// This reproduces a panic ("no active frame") when a gather mixes a coroutine
// task (which itself awaits an external call) with a direct external call,
// and only the task's external call is resolved first.

#[test]
fn gather_mixed_coroutine_and_direct_external_partial_resolve() {
    let code = r"
import asyncio

async def double(x):
    val = await async_call(x)
    return val * 2

results = await asyncio.gather(double(5), async_call(100))
results
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    // Use drive_collecting_calls so we know which call_id maps to which invocation.
    // Call order: async_call(100) (gather direct) then async_call(5) (double's inner).
    let (state, calls) = drive_collecting_calls(progress);
    assert_eq!(calls.len(), 2, "should have 2 external calls");
    assert_eq!(state.pending_call_ids().len(), 2, "should have 2 pending calls");

    // Resolve the gather's direct external call first: async_call(100) → returns 100.
    // This is a partial resolution — double(5) is still blocked on its own async_call(5).
    let results = vec![(calls[0].0, ExtFunctionResult::Return(MontyObject::int(100)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // Should return ResolveFutures with the remaining call (async_call(5) for double)
    let state = progress
        .into_resolve_futures()
        .expect("should need more futures (double's async_call(5) still pending)");

    assert_eq!(
        state.pending_call_ids().len(),
        1,
        "should have 1 remaining pending call"
    );

    // Resolve double's inner call: async_call(5) → returns 5.
    // double(5) will then compute 5 * 2 = 10.
    let results = vec![(calls[1].0, ExtFunctionResult::Return(MontyObject::int(5)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // gather(double(5), async_call(100)) = [10, 100]
    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::list([MontyObject::int(10), MontyObject::int(100)]));
}

// === Test: Gather with all at once, mixed success/failure ===

#[test]
fn gather_three_all_at_once_mixed() {
    let runner = create_gather_three_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);

    let results = vec![
        (call_ids[0], ExtFunctionResult::Return(MontyObject::int(100))),
        (call_ids[1], ExtFunctionResult::Return(MontyObject::int(200))),
    ];

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let state = progress.into_resolve_futures().expect("need more");

    let results = vec![(
        call_ids[2],
        ExtFunctionResult::Error(MontyException::new(
            ExcType::RuntimeError,
            Some("baz failed".to_string()),
        )),
    )];

    let result = state.resume(results, PrintWriter::Stdout);
    assert!(result.is_err(), "should propagate baz error");
}

// === Tests: Nested gather with task switching ===
//
// These tests target a pair of bugs in task switching during incremental resolution:
// - Correct value pushing when restoring from a resolved task (Bug 1)
// - Correct waiter context detection for current task (Bug 2)

/// Helper to drive execution, collecting function calls and resolving them async,
/// until we reach ResolveFutures. Returns the snapshot and a vec of
/// (call_id, function_name) pairs for all external calls made.
fn drive_collecting_calls(mut progress: RunProgress) -> (ResolveFutures, Vec<(u32, String)>) {
    let mut collected = Vec::new();

    loop {
        match progress {
            RunProgress::NameLookup(lookup) => {
                let name = lookup.name.clone();
                progress = lookup
                    .resume(
                        NameLookupResult::Value(MontyObject::function(name, None)),
                        PrintWriter::Stdout,
                    )
                    .unwrap();
            }
            RunProgress::FunctionCall(call) => {
                collected.push((call.call_id, call.function_name.clone()));
                progress = call.resume_pending(PrintWriter::Stdout).unwrap();
            }
            RunProgress::ResolveFutures(state) => {
                return (state, collected);
            }
            RunProgress::Complete(_) => {
                panic!("unexpected Complete before ResolveFutures");
            }
            RunProgress::OsCall(call) => {
                panic!("unexpected OsCall: {:?}", call.function_call.name());
            }
        }
    }
}

// === Test: regression for https://github.com/pydantic/monty/issues/240 ===

#[test]
fn gather_three_tasks_with_direct_external() {
    let code = r"
import asyncio

async def slow_a():
    val = await async_call(1)
    return val

async def slow_b():
    val = await async_call(2)
    return val

results = await asyncio.gather(slow_a(), slow_b(), async_call(999))
results
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, call_ids) = drive_to_resolve_futures(progress);
    // 3 calls: async_call(999) from gather, async_call(1) from slow_a, async_call(2) from slow_b
    assert_eq!(call_ids.len(), 3, "should have 3 external calls");
    assert_eq!(state.pending_call_ids().len(), 3, "should have 3 pending calls");

    // A previous implementation of Monty had an issue where resolving the direct external call
    // first would corrupt the pending calls state in the gather.
    let results = vec![(call_ids[0], ExtFunctionResult::Return(MontyObject::int(999)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    let state = progress
        .into_resolve_futures()
        .expect("should need more futures (slow_a and slow_b still pending)");

    let remaining = state.pending_call_ids();
    assert_eq!(remaining.len(), 2, "should have 2 remaining calls");

    // Resolve one of the remaining calls
    let results = vec![(remaining[0], ExtFunctionResult::Return(MontyObject::int(42)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // After the first coroutine completes, we should still need the second coroutine's result
    let state = progress
        .into_resolve_futures()
        .expect("should need more futures (one coroutine still pending)");

    assert_eq!(state.pending_call_ids().len(), 1, "should have 1 remaining call");

    // Resolve the last call
    let last_id = state.pending_call_ids()[0];
    let results = vec![(last_id, ExtFunctionResult::Return(MontyObject::int(42)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // Should complete with all three results: [slow_a=42, slow_b=42, direct=999]
    let result = progress.into_complete().expect("should complete");
    assert_eq!(
        result,
        MontyObject::list([MontyObject::int(42), MontyObject::int(42), MontyObject::int(999),])
    );
}

/// Tests nested gathers where spawned tasks do sequential external await then inner gather.
///
/// Pattern:
/// - Outer gather spawns 3 coroutine tasks
/// - Each coroutine does `await get_lat_lng(city)` then `await asyncio.gather(get_temp(city), get_desc(city))`
/// - All external functions are resolved via async futures
///
/// This exercises both Bug 1 (resolved value not pushed to restored task stack) and
/// Bug 2 (current task's gather result pushed to wrong location).
#[test]
fn nested_gather_with_spawned_tasks_and_external_futures() {
    let code = r"
import asyncio

async def process(city):
    coords = await get_lat_lng(city)
    temp, desc = await asyncio.gather(get_temp(city), get_desc(city))
    return coords + temp + desc

async def main():
    results = await asyncio.gather(
        process('a'),
        process('b'),
        process('c'),
    )
    return results[0] + results[1] + results[2]

await main()
";

    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    // Drive until all initial external calls are made and we need to resolve futures
    let (state, calls) = drive_collecting_calls(progress);

    // The 3 spawned tasks each call get_lat_lng first, so we expect 3 get_lat_lng calls
    assert_eq!(calls.len(), 3, "should have 3 initial get_lat_lng calls");
    for (_, name) in &calls {
        assert_eq!(name, "get_lat_lng", "initial calls should all be get_lat_lng");
    }

    // Resolve all 3 get_lat_lng calls: each returns 100
    let results: Vec<(u32, ExtFunctionResult)> = calls
        .iter()
        .map(|(id, _)| (*id, ExtFunctionResult::Return(MontyObject::int(100))))
        .collect();

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // After resolving get_lat_lng, each task proceeds to the inner gather which
    // calls get_temp and get_desc. Drive those calls.
    let (state, calls) = drive_collecting_calls(progress);

    // Each of 3 tasks calls get_temp + get_desc = 6 calls total
    assert_eq!(calls.len(), 6, "should have 6 inner gather calls (3 tasks * 2 each)");
    let temp_calls: Vec<_> = calls.iter().filter(|(_, n)| n == "get_temp").collect();
    let desc_calls: Vec<_> = calls.iter().filter(|(_, n)| n == "get_desc").collect();
    assert_eq!(temp_calls.len(), 3, "should have 3 get_temp calls");
    assert_eq!(desc_calls.len(), 3, "should have 3 get_desc calls");

    // Resolve all inner calls: get_temp returns 10, get_desc returns 1
    let results: Vec<(u32, ExtFunctionResult)> = calls
        .iter()
        .map(|(id, name)| {
            let val = if name == "get_temp" { 10 } else { 1 };
            (*id, ExtFunctionResult::Return(MontyObject::int(val)))
        })
        .collect();

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // Each task returns coords(100) + temp(10) + desc(1) = 111
    // main returns 111 + 111 + 111 = 333
    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(333));
}

/// Tests nested gathers with incremental resolution (one task at a time).
///
/// Same pattern as above but resolves futures in multiple rounds to ensure
/// task switching between partially-resolved states works correctly.
#[test]
fn nested_gather_incremental_resolution() {
    let code = r"
import asyncio

async def process(x):
    a = await step1(x)
    b, c = await asyncio.gather(step2(x), step3(x))
    return a + b + c

async def main():
    r1, r2 = await asyncio.gather(process('x'), process('y'))
    return r1 + r2

await main()
";

    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    // Drive to get the initial step1 calls
    let (state, calls) = drive_collecting_calls(progress);
    assert_eq!(calls.len(), 2, "should have 2 step1 calls");

    // Resolve only the FIRST step1 call
    let results = vec![(calls[0].0, ExtFunctionResult::Return(MontyObject::int(100)))];
    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // First task proceeds to inner gather (step2 + step3), second task still blocked
    let (state, new_calls) = drive_collecting_calls(progress);

    // We should see step2 and step3 for the first task
    assert_eq!(new_calls.len(), 2, "should have 2 inner calls from first task");

    // Now resolve the second step1 call AND the first task's inner calls
    let mut results: Vec<(u32, ExtFunctionResult)> = vec![
        // Second task's step1
        (calls[1].0, ExtFunctionResult::Return(MontyObject::int(200))),
    ];
    // First task's inner calls
    for (id, name) in &new_calls {
        let val = if name == "step2" { 10 } else { 1 };
        results.push((*id, ExtFunctionResult::Return(MontyObject::int(val))));
    }

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // Second task now proceeds to inner gather
    let (state, final_calls) = drive_collecting_calls(progress);
    assert_eq!(final_calls.len(), 2, "should have 2 inner calls from second task");

    // Resolve second task's inner calls
    let results: Vec<(u32, ExtFunctionResult)> = final_calls
        .iter()
        .map(|(id, name)| {
            let val = if name == "step2" { 20 } else { 2 };
            (*id, ExtFunctionResult::Return(MontyObject::int(val)))
        })
        .collect();

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();

    // First task: 100 + 10 + 1 = 111
    // Second task: 200 + 20 + 2 = 222
    // Total: 111 + 222 = 333
    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(333));
}

// === Test: Gathers nested directly inside one another commit without recursing ===

/// Nesting a gather as an *item* of another costs no Python frames
/// (`g = asyncio.gather(g)` in a loop), so the recursion limit never sees the
/// commit walk that descends through it. Committing 5,000 levels must work.
///
/// Runs on a 2 MiB thread — a worker's budget, and where the abort was seen;
/// libtest's 8 MiB would only move the depth at which it aborts.
#[test]
fn deeply_nested_gather_commit_does_not_overflow_the_stack() {
    run_on_a_worker_stack(await_deeply_nested_gathers);
}

/// Wraps `leaf()` in 5,000 gathers, awaits the outermost, and unwraps the
/// 5,000 single-item result lists back down to the leaf's `1`.
///
/// The leaf coroutine parks the whole chain (it is spawned as a task), so this
/// covers both directions: the commit walk down, and the resolution walk back
/// up through 5,000 `GatherSlot` links.
fn await_deeply_nested_gathers() {
    let code = r"
import asyncio

async def leaf():
    return 1

g = leaf()
for _ in range(5000):
    g = asyncio.gather(g)
result = await g
for _ in range(5000):
    result = result[0]
result
";
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let result = runner.run_no_limits(vec![]).expect("a deep gather nest should resolve");
    assert_eq!(result, MontyObject::int(1));
}

/// Companion to the parked chain: every level settles *during* the commit walk,
/// which is the path that hands each nested result straight back to the frame
/// holding its slot.
#[test]
fn deeply_nested_gather_settling_synchronously_does_not_overflow_the_stack() {
    run_on_a_worker_stack(|| {
        // An empty `gather()` completes on the spot, so all 5,000 levels settle
        // as the walk unwinds rather than parking on a task.
        let code = r"
import asyncio

g = asyncio.gather()
for _ in range(5000):
    g = asyncio.gather(g)
result = await g
for _ in range(5000):
    result = result[0]
result
";
        let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

        let result = runner
            .run_no_limits(vec![])
            .expect("a synchronously settling nest should resolve");
        assert_eq!(result, MontyObject::list([]));
    });
}

/// The error path unwinds the same depth: the innermost gather holds an
/// already-awaited coroutine, so the commit fails 5,000 levels down and every
/// level above must be rolled back.
#[test]
fn deeply_nested_gather_commit_failure_does_not_overflow_the_stack() {
    run_on_a_worker_stack(|| {
        let code = r"
import asyncio

async def leaf():
    return 1

spent = leaf()
await spent

g = asyncio.gather(spent)
for _ in range(5000):
    g = asyncio.gather(g)

caught = ''
try:
    await g
except RuntimeError as exc:
    caught = str(exc)
caught
";
        let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

        let result = runner.run_no_limits(vec![]).expect("the reuse error should be caught");
        assert_eq!(
            result,
            MontyObject::string("cannot reuse already awaited coroutine".to_owned())
        );
    });
}

/// A failed queued task must not leave its awakened waiter on the ready queue:
/// once that waiter blocks again, the stale entry would be activated twice.
#[test]
fn reused_coroutine_failure_does_not_duplicate_its_waiter() {
    let code = r"
import asyncio

async def child():
    return 1

async def other():
    return await external()

async def main():
    coro = child()
    await coro
    task = asyncio.create_task(coro)
    try:
        await task
    except RuntimeError as exc:
        assert str(exc) == 'cannot reuse already awaited coroutine'
    return await other()

await main()
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let (state, call_ids) = drive_to_resolve_futures(progress);
    assert_eq!(call_ids.len(), 1);
    let progress = state
        .resume(
            vec![(call_ids[0], ExtFunctionResult::Return(MontyObject::int(7)))],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(progress.into_complete().unwrap(), MontyObject::int(7));
}

/// Runs `body` on a 2 MiB thread, the stack a worker gets — libtest's own 8 MiB
/// would hide an overflow that a real session hits.
fn run_on_a_worker_stack(body: impl FnOnce() + Send + 'static) {
    thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(body)
        .expect("spawning the bounded-stack thread")
        .join()
        .expect("the bounded stack must be enough");
}

// === Test: Deep blocked task chains are torn down without recursing ===

/// A chain of blocked tasks costs no native stack to *build*, so teardown must
/// not turn that stored depth back into frames.
#[test]
fn deep_blocked_task_chain_teardown_does_not_overflow_the_stack() {
    run_on_a_worker_stack(fail_sibling_of_deep_task_chain);
}

/// Leaves 20,000 nested tasks blocked when a sibling's rejection ends the run.
/// Final VM cleanup must release the whole chain without overflowing the native stack.
fn fail_sibling_of_deep_task_chain() {
    let code = r"
import asyncio

async def leaf():
    return await parked(1)

async def wrap(g):
    return await g

async def sibling():
    return await doomed(2)

g = leaf()
for _ in range(20000):
    g = asyncio.gather(wrap(g))
await asyncio.gather(g, sibling())
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, calls) = drive_collecting_calls(progress);
    let doomed_id = calls
        .iter()
        .find_map(|(id, name)| (name == "doomed").then_some(*id))
        .expect("the sibling should have parked on an external call");
    assert_eq!(calls.len(), 2, "the chain's leaf and the sibling should both park");

    // The unhandled error ends the run; final cleanup cancels the surviving chain.
    let error = MontyException::new(ExcType::ValueError, Some("sibling failed".to_string()));
    let result = state.resume(vec![(doomed_id, ExtFunctionResult::Error(error))], PrintWriter::Stdout);

    let exc = result.expect_err("the failed sibling should surface as an exception");
    assert_eq!(exc.exc_type(), ExcType::ValueError);
}

/// Each adopted wait completes the next without running Python. Restoring
/// such a chain must not turn guest depth into native call depth on delivery.
#[test]
fn restored_wait_chain_delivers_success_and_failure_on_worker_stack() {
    run_on_a_worker_stack(|| {
        let call = start_external(
            r"
import asyncio
leaf = task = asyncio.create_task(exchange('leaf'))
for _ in range(2000):
    task = asyncio.create_task(asyncio.wait([task]))
outer, left, right = await asyncio.gather(task, leaf, leaf, return_exceptions=True)
done, pending = outer
assert len(done) == 1 and not pending
assert left is right
if leaf.exception() is None:
    assert left is leaf.result()
    assert left == [42]
    status = 'success'
else:
    assert left is leaf.exception()
    assert isinstance(left, ValueError)
    assert str(left) == 'failure'
    status = 'failure'
status
",
        )
        .into_function_call()
        .unwrap();
        let id = call.call_id;
        let progress = call.resume_pending(PrintWriter::Disabled).unwrap();
        let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
        let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
            panic!("expected a suspended wait chain")
        };
        let success = ExtFunctionResult::Return(MontyObject::list([MontyObject::int(42)]));
        let failure = ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("failure".into())));
        for (branch, reply, expected) in [(progress, success, "success"), (*restored, failure, "failure")] {
            let wait = branch.into_resolve_futures().unwrap();
            let outcome = wait.resume(vec![(id, reply)], PrintWriter::Disabled).unwrap();
            assert_eq!(outcome.into_complete().unwrap(), MontyObject::string(expected));
        }
    });
}

/// Propagating a failure through deeply nested gather waiters must not recurse
/// on the native Rust stack.
#[test]
fn deeply_nested_gather_failure_does_not_overflow_stack() {
    let code = r"
import asyncio

async def leaf():
    raise ValueError('boom')

async def chain(n):
    if n == 0:
        return await asyncio.gather(leaf())
    return await asyncio.gather(chain(n - 1))

caught = False
try:
    await asyncio.gather(chain(4000))
except ValueError:
    caught = True
caught
";

    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let result = runner.run_no_limits(vec![]).expect("should complete");
    assert_eq!(result, MontyObject::bool(true));
}

// === Test: external call whose result nothing is waiting for ===

/// Leaves a pending external whose result nobody wants: `boom()` raises
/// synchronously, failing the gather while `slow()`'s call is outstanding.
/// `slow()` keeps running, but the gather it would return to has settled.
fn create_orphaned_external_runner() -> MontyRun {
    let code = r"
import asyncio

async def slow():
    return await foo()

async def boom():
    raise ValueError('cancels slow')

async def main():
    try:
        await asyncio.gather(slow(), boom())
    except ValueError:
        pass
    return await bar()

await main()
";
    MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap()
}

/// Drives the runner above to the suspension where both externals are pending,
/// returning their call ids keyed by name: the order the scheduler hands them
/// over is not part of the contract under test, so positions must not be relied on.
fn orphan_and_live_ids(progress: RunProgress) -> (ResolveFutures, u32, u32) {
    let (state, calls) = drive_collecting_calls(progress);
    assert_eq!(calls.len(), 2, "orphaned foo() and live bar() should both be pending");

    let id_of = |name: &str| {
        calls
            .iter()
            .find_map(|(id, called)| (called == name).then_some(*id))
            .unwrap_or_else(|| panic!("{name}() should be pending"))
    };
    (state, id_of("foo"), id_of("bar"))
}

#[test]
fn orphaned_external_resolved_alongside_live_one() {
    let runner = create_orphaned_external_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, orphan, live) = orphan_and_live_ids(progress);

    // Resolving `bar()` readies `main`. `foo()`'s result reaches `slow()`,
    // whose own result the failed gather discards; the scheduler must still
    // find `main` to run.
    let results = vec![
        (orphan, ExtFunctionResult::Return(MontyObject::int(1))),
        (live, ExtFunctionResult::Return(MontyObject::int(7))),
    ];

    let progress = state.resume(results, PrintWriter::Stdout).unwrap();
    let result = progress.into_complete().expect("should complete");
    assert_eq!(result, MontyObject::int(7));
}

#[test]
fn orphaned_external_failed_alongside_live_one() {
    let runner = create_orphaned_external_runner();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, orphan, live) = orphan_and_live_ids(progress);

    // The orphan's failure raises inside `slow()`, where nothing awaits it,
    // and dies there; only `bar()`'s failure reaches a task.
    let results = vec![
        (
            orphan,
            ExtFunctionResult::Error(MontyException::new(ExcType::RuntimeError, Some("orphan".to_string()))),
        ),
        (
            live,
            ExtFunctionResult::Error(MontyException::new(ExcType::RuntimeError, Some("live".to_string()))),
        ),
    ];

    let err = state
        .resume(results, PrintWriter::Stdout)
        .expect_err("the live failure should surface");
    assert_eq!(err.message(), Some("live"));
}

// === Test: a gather failure leaves siblings running, externals and all ===

/// The sibling of a failed gather child is parked on an external call of its
/// own. That call must still be served, and the sibling must still be holding
/// the frames to resume into — it is no longer torn down with the gather, so
/// switching away from it has to save its context rather than drop it.
#[test]
fn detached_sibling_still_receives_its_external_result() {
    let code = r"
import asyncio

log = []

async def parked():
    log.append(await parked_call(1))

async def doomed():
    return await doomed_call(2)

async def main():
    try:
        await asyncio.gather(parked(), doomed())
    except ValueError as e:
        log.append(str(e))
    # Suspending again is what gives the detached sibling a turn; a run whose
    # main task never waits again ends with it still parked.
    log.append(await tail_call(3))
    return log

await main()
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, calls) = drive_collecting_calls(progress);
    let call_id = |name: &str| {
        calls
            .iter()
            .find_map(|(id, call_name)| (call_name == name).then_some(*id))
            .unwrap_or_else(|| panic!("{name} should have parked"))
    };

    // Fail the gather through one child while the other is still parked.
    let error = MontyException::new(ExcType::ValueError, Some("doomed failed".to_string()));
    let progress = state
        .resume(
            vec![(call_id("doomed_call"), ExtFunctionResult::Error(error))],
            PrintWriter::Stdout,
        )
        .unwrap();

    // The main task carries on to its own call, and the sibling's is still
    // outstanding alongside it.
    let (state, tail_calls) = drive_collecting_calls(progress);
    let tail_id = tail_calls
        .iter()
        .find_map(|(id, name)| (name == "tail_call").then_some(*id))
        .expect("the main task should have parked on its own call");

    // Answer the sibling's call alone: with the main task still parked, the
    // sibling is the one ready task, so it resumes and finishes its work.
    let progress = state
        .resume(
            vec![(call_id("parked_call"), ExtFunctionResult::Return(MontyObject::int(7)))],
            PrintWriter::Stdout,
        )
        .unwrap();
    let state = progress
        .into_resolve_futures()
        .expect("the main task's own call should still be pending");
    let progress = state
        .resume(
            vec![(tail_id, ExtFunctionResult::Return(MontyObject::int(3)))],
            PrintWriter::Stdout,
        )
        .unwrap();

    let result = progress.into_complete().expect("should complete");
    assert_eq!(
        result,
        MontyObject::list([
            MontyObject::string("doomed failed".to_string()),
            MontyObject::int(7),
            MontyObject::int(3)
        ]),
        "the main task caught the failure and the sibling still logged its result"
    );
}

/// A task raising with nothing left awaiting it is discarded silently.
///
/// The exception has nowhere to go: the gather that was waiting on the task
/// settled on its sibling's error. CPython's `gather` retrieves each child's
/// exception through a done-callback even after settling, so it prints nothing
/// either. The run must carry on, and its output must stay clean.
#[test]
fn discarded_task_exception_is_silent() {
    let code = r"
import asyncio

async def parked():
    await parked_call(1)
    raise ValueError('nobody is waiting')

async def doomed():
    return await doomed_call(2)

async def main():
    try:
        await asyncio.gather(parked(), doomed())
    except ValueError:
        pass
    return await tail_call(3)

await main()
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, calls) = drive_collecting_calls(progress);
    let call_id = |name: &str| {
        calls
            .iter()
            .find_map(|(id, call_name)| (call_name == name).then_some(*id))
            .unwrap_or_else(|| panic!("{name} should have parked"))
    };

    // Fail the gather, detaching `parked()`.
    let error = MontyException::new(ExcType::ValueError, Some("doomed failed".to_string()));
    let progress = state
        .resume(
            vec![(call_id("doomed_call"), ExtFunctionResult::Error(error))],
            PrintWriter::Stdout,
        )
        .unwrap();
    let (state, tail_calls) = drive_collecting_calls(progress);
    let tail_id = tail_calls
        .iter()
        .find_map(|(id, name)| (name == "tail_call").then_some(*id))
        .expect("the main task should have parked on its own call");

    // Resume only the sibling's call, so it runs into its `raise` while the
    // main task is still parked — the run would otherwise finish first and
    // never give the detached task a turn.
    let mut output = String::new();
    let progress = state
        .resume(
            vec![(call_id("parked_call"), ExtFunctionResult::Return(MontyObject::int(1)))],
            PrintWriter::collect_string(&mut output),
        )
        .unwrap();
    assert_eq!(output, "");

    let RunProgress::ResolveFutures(state) = progress else {
        panic!("the main task should still be parked on its own call")
    };
    let result = state
        .resume(
            vec![(tail_id, ExtFunctionResult::Return(MontyObject::int(3)))],
            PrintWriter::Stdout,
        )
        .unwrap();
    let RunProgress::Complete(complete) = result else {
        panic!("the discarded exception must not fail the run")
    };
    assert_eq!(complete, MontyObject::int(3));
}

/// A detached sibling's own call failing raises inside that sibling, where it
/// can be caught. Uncaught, it has nowhere left to go — the gather that was
/// waiting on the sibling has already settled — so it must not surface as the
/// run's error.
#[test]
fn detached_sibling_failure_does_not_surface() {
    let code = r"
import asyncio

log = []

async def parked():
    await parked_call(1)
    log.append('not reached')

async def doomed():
    return await doomed_call(2)

async def main():
    try:
        await asyncio.gather(parked(), doomed())
    except ValueError as e:
        log.append(str(e))
    log.append(await tail_call(3))
    return log

await main()
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let (state, calls) = drive_collecting_calls(progress);
    let call_id = |name: &str| {
        calls
            .iter()
            .find_map(|(id, call_name)| (call_name == name).then_some(*id))
            .unwrap_or_else(|| panic!("{name} should have parked"))
    };

    let error = MontyException::new(ExcType::ValueError, Some("doomed failed".to_string()));
    let progress = state
        .resume(
            vec![(call_id("doomed_call"), ExtFunctionResult::Error(error))],
            PrintWriter::Stdout,
        )
        .unwrap();

    let (state, tail_calls) = drive_collecting_calls(progress);
    let tail_id = tail_calls
        .iter()
        .find_map(|(id, name)| (name == "tail_call").then_some(*id))
        .expect("the main task should have parked on its own call");

    // Reject the detached sibling's call: it raises in a task nobody is
    // waiting on, and dies there.
    let error = MontyException::new(ExcType::KeyError, Some("nobody is listening".to_string()));
    let progress = state
        .resume(
            vec![
                (call_id("parked_call"), ExtFunctionResult::Error(error)),
                (tail_id, ExtFunctionResult::Return(MontyObject::int(3))),
            ],
            PrintWriter::Stdout,
        )
        .unwrap();

    let result = progress
        .into_complete()
        .expect("the detached failure must not end the run");
    assert_eq!(
        result,
        MontyObject::list([MontyObject::string("doomed failed".to_string()), MontyObject::int(3)]),
        "only the awaited failure reached the main task"
    );
}

/// Native async context exits suspend through all non-local paths, including restored frames.
#[test]
fn native_async_context_exit_paths_restore() {
    let source = r"
import asyncio
trace = []
class C:
    async def __aenter__(self):
        await pulse()
        return [1, 2]
    async def __aexit__(self, kind, value, tb):
        assert tb is None
        trace.append('normal' if value is None else str(value))
        await pulse()
        return True
async def work():
    for i in [0]:
        async with C() as (x, y), C():
            assert x + y == 3
            break
    async with C():
        raise ValueError('suppressed')
    async with C():
        return 7
assert asyncio.run(work()) == 7
assert trace == ['normal', 'normal', 'suppressed', 'normal']
True
";
    let mut progress = start_external(source);
    let mut cuts = 0;
    loop {
        match progress {
            RunProgress::FunctionCall(call) => {
                let id = call.call_id;
                let waiting = call.resume_pending(PrintWriter::Stdout).unwrap();
                let bytes = dump("context.py", None, &[], SessionRef::Running(&waiting)).unwrap();
                // Dispose the original independently; continue only from a fresh restoration.
                waiting
                    .into_resolve_futures()
                    .unwrap()
                    .abort(
                        MontyException::new(ExcType::RuntimeError, Some("abandoned".to_owned())),
                        PrintWriter::Stdout,
                    )
                    .unwrap_err();
                let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
                    panic!("running context snapshot")
                };
                progress = resolve_name_lookups(
                    restored
                        .into_resolve_futures()
                        .unwrap()
                        .resume(
                            vec![(id, ExtFunctionResult::Return(MontyObject::none()))],
                            PrintWriter::Stdout,
                        )
                        .unwrap(),
                )
                .unwrap();
                cuts += 1;
            }
            RunProgress::Complete(value) => {
                assert_eq!(value, MontyObject::bool(true));
                assert_eq!(cuts, 8);
                break;
            }
            other => panic!("unexpected progress: {other:?}"),
        }
    }
}

/// Async context protocol results retain ordinary await validation.
#[test]
fn native_async_context_rejects_sync_generator() {
    let source = r"
import asyncio
class C:
    def __aenter__(self):
        yield 1
    async def __aexit__(self, kind, value, tb):
        return False
async def work():
    async with C():
        pass
asyncio.run(work())
";
    let runner = MontyRun::new(source.to_owned(), "context.py", vec![], CompileOptions::default()).unwrap();
    let error = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::TypeError);
}

/// Public handles retain aliased results/errors, support repeated inspection,
/// multiple pending waiters, discarded handles and scope-free child creation.
#[test]
fn public_task_results_errors_and_lifetime() {
    let code = r"
import asyncio
async def value():
    return token
async def failure():
    raise ValueError(token)
async def join(task):
    return await task
async def creator():
    return asyncio.create_task(value())
async def main():
    task = asyncio.create_task(value())
    alias = task
    assert not task.done() and not task.cancelled()
    for method in [task.result, task.exception]:
        try:
            method()
            assert False
        except asyncio.InvalidStateError:
            pass
    results = await asyncio.gather(join(task), join(alias), task, task)
    assert all(item is token for item in results)
    assert await task is token and await alias is token
    assert task.done() and not task.cancelled() and not task.cancel()
    assert task.result() is token and task.exception() is None
    method = task.result
    task = alias = None
    assert method() is token
    task = await asyncio.create_task(creator())
    assert await task is token
    bad = asyncio.create_task(failure())
    first = None
    for i in range(2):
        try:
            await bad
            assert False
        except ValueError as error:
            assert error.args[0] is token
            if first is None:
                first = error
            else:
                assert error is first
    assert bad.exception() is first
    for i in range(2):
        try:
            bad.result()
            assert False
        except ValueError as error:
            assert error is first
    asyncio.create_task(failure())
    asyncio.create_task(value())
    await asyncio.create_task(value())
    coro = value()
    scheduled = asyncio.create_task(coro)
    try:
        await coro
        assert False
    except RuntimeError:
        pass
    assert await scheduled is token
    return True
token = []
asyncio.run(main())
";
    let mut runner = MontyRun::new(code.to_owned(), "tasks.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(
        runner
            .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap(),
        MontyObject::bool(true)
    );
}

/// Cancellation before first execution, caught cancellation, self-join and
/// cancellation of a pending Task join all use the ordinary public entry.
#[test]
fn public_task_cancellation_and_join_detachment() {
    let code = r"
import asyncio
async def never():
    assert False, 'cancelled before first activation'
async def self_join():
    try:
        await target
        assert False
    except RuntimeError:
        return 42
async def main():
    task = asyncio.create_task(never())
    assert task.cancel() and task.cancel()
    try:
        await task
        assert False
    except asyncio.CancelledError:
        pass
    assert task.done() and task.cancelled() and not task.cancel()
    for method in [task.result, task.exception]:
        try:
            method()
            assert False
        except asyncio.CancelledError:
            pass
    global target
    target = asyncio.create_task(self_join())
    assert await target == 42
    return True
asyncio.run(main())
";
    let mut runner = MontyRun::new(code.to_owned(), "cancel-task.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(
        runner
            .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap(),
        MontyObject::bool(true)
    );
}

/// The cancellation message survives a host checkpoint before the child runs.
#[test]
fn public_task_keyword_cancellation_snapshot() {
    let progress = start_external(
        r"
import asyncio
async def child():
    assert False, 'cancelled before first activation'
async def main():
    task = asyncio.create_task(child())
    assert task.cancel(msg='stop now')
    checkpoint()
    try:
        await task
    except asyncio.CancelledError as exc:
        return exc.args
    assert False, 'cancelled task returned normally'
asyncio.run(main())
",
    );
    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected a running session");
    };
    for progress in [progress, *restored] {
        let call = progress.into_function_call().unwrap();
        assert_eq!(call.function_name, "checkpoint");
        let result = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
        assert_eq!(
            result.into_complete().unwrap(),
            MontyObject::tuple([MontyObject::string("stop now".to_owned())])
        );
    }
}

/// Cancelling a restored private waiter must leave the next consumer and its queue intact.
/// A handle from the drained scope cannot be reused after the same owner reopens it.
#[test]
fn restored_scope_cancellation_preserves_queue_order_and_scope_identity() {
    let progress = start_external(
        r"
import asyncio

async def consumer(q, name):
    try:
        return await asyncio._queue_get(q)
    finally:
        log.append(name)

async def main():
    asyncio._scope()
    q = asyncio._queue(1)
    a = asyncio._spawn(consumer(q, 'a'))
    b = asyncio._spawn(consumer(q, 'b'))
    await exchange('waiters')
    asyncio._cancel(a)
    try:
        await a
    except asyncio.CancelledError:
        pass
    else:
        assert False
    await asyncio._queue_put(q, 'one')
    assert await b == 'one'
    assert await asyncio._drain() == []
    assert log == ['a', 'b']
    asyncio._scope()
    try:
        await b
    except ValueError as exc:
        assert str(exc) == 'foreign child handle'
    else:
        assert False
    assert await asyncio._drain() == []
    return True

log = []
asyncio.run(main())
",
    );
    check_scope_checkpoints(progress, 1);
}

/// A queued cycle keeps the same queue, group and scope identities across a checkpoint.
#[test]
fn restored_queue_preserves_active_group_and_scope_aliases() {
    let progress = start_external(
        r"
import asyncio
import anyio

async def main():
    queue = asyncio.Queue(1)
    async with asyncio.TaskGroup() as group:
        with anyio.CancelScope(shield=True) as scope:
            await queue.put((queue, group, scope))
            await exchange('queued')
            q, g, s = await queue.get()
            assert q is queue and g is group and s is scope
            assert s.shield
            q.task_done()
            await queue.join()
    return True

asyncio.run(main())
",
    );
    check_scope_checkpoints(progress, 1);
}

/// The child's shielded host call must finish before the parent's scope suppresses cancellation.
#[test]
fn restored_scope_drain_waits_for_shielded_cleanup() {
    let progress = start_external(
        r"
import asyncio
import anyio

events = []

async def child(q, scope):
    try:
        await q.get()
    finally:
        with anyio.CancelScope(shield=True):
            scope.cancel()
            await exchange('cleanup')
            events.append('released')

async def main():
    with anyio.CancelScope() as scope:
        asyncio._scope()
        asyncio._spawn(child(asyncio.Queue(), scope))
        await exchange('ready')
        await asyncio._drain()
        assert False
    assert scope.cancelled_caught
    assert events == ['released']
    return True

asyncio.run(main())
",
    );
    check_scope_checkpoints(progress, 2);
}

/// Repeated operands and a shared inner gather must forward cancellation only once.
/// Joining the cancelled parent waits for the leaf's suspended cleanup.
#[test]
fn restored_nested_gather_cancels_shared_task_once() {
    let progress = start_external(
        r"
import asyncio

events = []

async def child():
    try:
        await asyncio.Queue().get()
    finally:
        events.append('closing')
        await exchange('release')
        events.append('closed')

async def waiter(task):
    inner = asyncio.gather(task, task)
    for _ in range(14):
        inner = asyncio.gather(inner, inner)
    await inner

async def main():
    leaf = asyncio.create_task(child())
    parent = asyncio.create_task(waiter(leaf))
    await exchange('ready')
    assert parent.cancel()
    try:
        await parent
    except asyncio.CancelledError:
        pass
    else:
        assert False
    assert leaf.cancelled()
    assert events == ['closing', 'closed']
    return True

asyncio.run(main())
",
    );
    let (initial, branches) = resume_scope_checkpoint(progress);
    let sizes = branches.map(|branch| {
        let (cleanup, outcomes) = resume_scope_checkpoint(branch);
        for outcome in outcomes {
            assert_eq!(outcome.into_complete().unwrap(), MontyObject::bool(true));
        }
        cleanup
    });
    // Check after consuming both branches. One join per path through this
    // shared gather would add 32,768 entries for a single dependency.
    for cleanup in sizes {
        assert!(cleanup < 2 * initial, "checkpoint grew from {initial} to {cleanup}");
    }
}

/// Follow the original and restored branches at each host checkpoint.
fn check_scope_checkpoints(progress: RunProgress, remaining: usize) {
    if remaining == 0 {
        assert_eq!(progress.into_complete().unwrap(), MontyObject::bool(true));
        return;
    }
    let (_, branches) = resume_scope_checkpoint(progress);
    for branch in branches {
        check_scope_checkpoints(branch, remaining - 1);
    }
}

fn resume_scope_checkpoint(progress: RunProgress) -> (usize, [RunProgress; 2]) {
    let call = progress.into_function_call().unwrap();
    let id = call.call_id;
    let progress = call.resume_pending(PrintWriter::Disabled).unwrap();
    let (size, branches) = checkpoint_branches(progress);
    let branches = branches.map(|branch| {
        let wait = branch.into_resolve_futures().unwrap();
        assert_eq!(wait.pending_call_ids(), &[id]);
        wait.resume(
            vec![(id, ExtFunctionResult::Return(MontyObject::none()))],
            PrintWriter::Disabled,
        )
        .unwrap()
    });
    (size, branches)
}

/// Sharing a heap representation must not expose another async object's methods.
#[test]
fn async_methods_are_specific_to_the_receiver() {
    let result = start_external(
        r"
import asyncio
import anyio

private = asyncio._queue(1)
assert not hasattr(private, 'get')
assert not hasattr(private, 'maxsize')
try:
    private.put(['unreachable'])
except AttributeError:
    pass
else:
    assert False

group = asyncio.TaskGroup()
assert not hasattr(group, 'start_soon')
assert not hasattr(group, 'cancel_scope')
other = anyio.create_task_group()
assert not hasattr(other, 'create_task')
try:
    other.create_task(None)
except AttributeError:
    pass
else:
    assert False
True
",
    );
    assert_eq!(result.into_complete().unwrap(), MontyObject::bool(true));
}

/// A bound method saved before a checkpoint must accept the same keywords as a direct call.
#[test]
fn restored_async_methods_share_direct_call_semantics() {
    let progress = start_external(
        r"
import asyncio
import anyio

async def child():
    return 42

async def main():
    queue = asyncio.Queue(maxsize=2)
    put, get, done, join = queue.put, queue.get, queue.task_done, queue.join
    async with asyncio.TaskGroup() as group:
        spawn = group.create_task
        task = spawn(child())
        observer = asyncio.create_task(asyncio.wait([task]))
        detach = observer.cancel
        cancel = task.cancel
        with anyio.CancelScope(shield=True) as scope:
            checkpoint()
            assert scope.shield
            assert detach(msg='stop observing')
            try:
                await observer
            except asyncio.CancelledError as exc:
                assert exc.args == ('stop observing',)
            else:
                assert False
            assert not task.done()
            assert cancel(msg='stop now')
            try:
                await task
            except asyncio.CancelledError as exc:
                await put(exc.args)
            else:
                assert False
    assert queue.maxsize == 2 and queue.qsize() == 1
    value = await get()
    done()
    await join()
    assert queue.empty()
    return value

asyncio.run(main())
",
    );
    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected a running session");
    };
    for progress in [progress, *restored] {
        let call = progress.into_function_call().unwrap();
        assert_eq!(call.function_name, "checkpoint");
        let result = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
        assert_eq!(
            result.into_complete().unwrap(),
            MontyObject::tuple([MontyObject::string("stop now".to_owned())])
        );
    }
}

/// Groups wait on normal exit, return persistent Tasks, preserve every failure,
/// and reject reuse/foreign admission independently of private child scopes.
#[test]
fn public_task_groups_nested_outcomes_and_failures() {
    let code = r"
import asyncio
async def value():
    return token
async def failure(label):
    raise ValueError(label)
async def nested():
    async with asyncio.TaskGroup() as inner:
        handle = inner.create_task(value())
    return handle.result()
async def foreign(group):
    try:
        group.create_task(value())
        assert False
    except RuntimeError:
        return True
async def main():
    unopened = asyncio.TaskGroup()
    try:
        unopened.create_task(value())
        assert False
    except RuntimeError:
        pass
    async with asyncio.TaskGroup() as group:
        method = group.create_task
        first = method(value())
        second = group.create_task(nested())
        assert await group.create_task(foreign(group))
        try:
            group.create_task(42)
            assert False
        except TypeError:
            pass
    try:
        group.create_task(value())
        assert False
    except RuntimeError:
        pass
    assert first.result() is token and second.result() is token
    assert await first is token
    try:
        async with group:
            assert False
    except RuntimeError:
        pass
    try:
        async with asyncio.TaskGroup() as broken:
            broken.create_task(failure('first'))
            broken.create_task(failure('second'))
    except RuntimeError as error:
        assert len(error.args[0]) == 1
        assert str(error.args[0][0]) == 'first'
    else:
        assert False
    try:
        async with asyncio.TaskGroup():
            raise ValueError('body')
    except RuntimeError as error:
        assert str(error.args[0][0]) == 'body'
    else:
        assert False
    async with asyncio.TaskGroup() as later:
        later.create_task(value())
    return True
token = []
asyncio.run(main())
";
    let mut runner = MontyRun::new(code.to_owned(), "groups.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(
        runner
            .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap(),
        MontyObject::bool(true)
    );
}

/// Public terminal metadata must report every group failure even though the host
/// exception API cannot export the guest exception tuple itself.
#[test]
fn public_task_group_terminal_metadata_preserves_all_failures() {
    let code = r"
import asyncio
async def tick():
    return None
async def first():
    await asyncio.gather(tick())
    raise ValueError('first-error')
async def second():
    try:
        await asyncio.gather(tick())
    finally:
        raise TypeError('second-error')
async def main():
    async with asyncio.TaskGroup() as group:
        group.create_task(first())
        group.create_task(second())
asyncio.run(main())
";
    let mut runner = MontyRun::new(code.to_owned(), "aggregate.py", vec![], CompileOptions::default()).unwrap();
    let error = runner
        .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::RuntimeError);
    let message = error.message().unwrap();
    assert!(message.contains("first-error"), "{message}");
    assert!(message.contains("second-error"), "{message}");
}
/// A queued reused coroutine that fails while the only other task blocks on a
/// pending host future must yield to the host instead of dispatching a parked frame.
#[test]
fn reused_task_drain_without_a_successor_yields() {
    let code = r"
import asyncio

async def child():
    return 1

async def main():
    coro = child()
    await coro
    asyncio.create_task(coro)
    await foo()

asyncio.run(main())
";
    let call = start_external(code).into_function_call().unwrap();
    let call_id = call.call_id;
    let waiting = call
        .resume_pending(PrintWriter::Stdout)
        .expect("draining the reused task must yield to the host")
        .into_resolve_futures()
        .expect("the host future is still pending");
    let progress = waiting
        .resume(
            vec![(call_id, ExtFunctionResult::Return(MontyObject::none()))],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(progress.into_complete().unwrap(), MontyObject::none());
}

/// Pause before creating 15k tasks from consumed coroutines. The fork records
/// reuse failures at creation, so this is the feed that must pay for them.
fn start_reused_task_drain() -> OsCall {
    let code = r"
import asyncio

async def child():
    return 1

async def main():
    coros = [child() for _ in range(15_000)]
    for coro in coros:
        await coro
    await asyncio.sleep(0.001)
    for coro in coros:
        asyncio.create_task(coro)
    return await external()

asyncio.run(main())
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Disabled)
        .unwrap()
        .into_os_call()
        .expect("expected the host sleep call")
}

/// Resuming a wait builds failed tasks on the execution clock, so their work
/// counts toward the feed budget.
#[test]
#[cfg(feature = "test-hooks")]
fn reused_task_activation_counts_toward_the_feed_budget() {
    let mut call = start_reused_task_drain();
    call.tracker_mut().set_max_feed_duration(Duration::from_millis(5));

    let err = call
        .resume(MontyObject::none(), PrintWriter::Disabled)
        .expect_err("the reused coroutine handles must exceed the time limit");
    assert_eq!(err.exc_type(), ExcType::TimeoutError);
}

/// The same drain is visible in the telemetry clock, separate from the budget.
#[test]
fn reused_task_activation_is_charged_to_the_execution_clock() {
    let call = start_reused_task_drain();
    let before = call.tracker().elapsed();

    let progress = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
    let call = progress
        .into_function_call()
        .expect("expected the external call after activation");
    let activation = call
        .tracker()
        .elapsed()
        .checked_sub(before)
        .expect("execution time must not go backwards");

    assert!(
        activation >= Duration::from_millis(5),
        "the reused coroutine handles must be charged to the execution clock, took {activation:?}"
    );

    // Close the feed through the host teardown path: dropping a live
    // suspension leaves the roots its snapshot holds unreleased.
    call.abort(
        MontyException::new(ExcType::RuntimeError, Some("test finished".to_owned())),
        PrintWriter::Disabled,
    )
    .unwrap_err();
}
