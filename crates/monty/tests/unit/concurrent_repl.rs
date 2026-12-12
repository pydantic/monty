//! Scheduler ownership and cancellation across suspended REPL turns.
use super::*;
use crate::{Dump, Session, SessionRef, dump};

pub(super) fn scoped_repl(name: &str) -> MontyRepl {
    let mut repl = MontyRepl::new(name, ResourceTracker::default(), CompileOptions::default());
    for source in [
        include_str!("../fixtures/concurrency/concurrent_io/wrappers.py"),
        include_str!("../fixtures/concurrency/concurrent_io/scope.py"),
    ] {
        repl.feed_run(source, vec![], PrintWriter::Disabled).unwrap();
    }
    repl
}

pub(super) fn start_exchange(repl: MontyRepl, source: &str) -> ReplProgress {
    repl.feed_start(
        source,
        vec![("exchange".into(), MontyObject::function("exchange", None))],
        PrintWriter::Disabled,
    )
    .unwrap()
}

pub(super) fn start_scoped(name: &str, source: &str) -> ReplProgress {
    start_exchange(scoped_repl(name), source)
}

/// Park all announced host calls before testing the live VM's delivery state.
pub(super) fn probe_pending(mut progress: ReplProgress, probe: impl FnOnce(&mut VM<'_>)) {
    while let ReplProgress::FunctionCall(call) = progress {
        progress = call.resume_pending(PrintWriter::Disabled).unwrap();
    }
    let ReplSnapshot {
        mut repl,
        mut executor,
        vm_state,
    } = progress.into_resolve_futures().unwrap().snapshot;
    repl.heap
        .with(&mut (&mut executor, &mut repl.state), |reader, (executor, state)| {
            let mut vm = VM::restore(
                vm_state,
                state,
                &mut executor.tables,
                &executor.program,
                reader,
                PrintWriter::Disabled,
            );
            probe(&mut vm);
        });
}

#[test]
fn ownership_concurrent2_bounded_records() {
    let source = "from __monty_host__ import host_coroutines\ndef request(label):\n    return (yield exchange(label))\nasync def operation():\n    cycle = []\n    cycle.append(cycle)\n    return await request('child')\nasync def parent():\n    for index in range(24):\n        async with Scope():\n            handle = asyncio._spawn(child(operation()))\n            await handle\n            await request('pulse')\nparent()._native1()";
    let mut progress = start_scoped("records.py", source);
    for turn in 0..48 {
        let ReplProgress::FunctionCall(call) = progress else {
            panic!("call")
        };
        let id = call.call_id;
        progress = call.resume_pending(PrintWriter::Disabled).unwrap();
        let pending = progress.into_resolve_futures().unwrap();
        assert_eq!(
            pending.snapshot.vm_state.ownership_child_counts(),
            if turn % 2 == 0 { (2, 1, 1) } else { (1, 0, 0) }
        );
        progress = pending
            .resume(
                vec![(id, ExtFunctionResult::Return(MontyObject::none()))],
                PrintWriter::Disabled,
            )
            .unwrap();
    }
    assert!(matches!(progress, ReplProgress::Complete { .. }));
}

/// Host cancellation removes child/result records before the surviving owner finishes.
#[test]
fn ownership_concurrent2_host_cancel_records() {
    for _ in 0..24 {
        let source = include_str!("../fixtures/concurrency/concurrent_io/host_cancel.py").replace(
            "    return json.dumps(",
            "    await request('pulse')\n    return json.dumps(",
        );
        let mut progress = start_scoped("records.py", &source);
        let mut first = true;
        let mut observed_pulse = false;
        loop {
            let mut pulse = false;
            while let ReplProgress::FunctionCall(call) = progress {
                pulse |= call.args.arg(0).unwrap().as_str() == Some("pulse");
                progress = call.resume_pending(PrintWriter::Disabled).unwrap();
            }
            if matches!(progress, ReplProgress::Complete { .. }) {
                break;
            }
            let pending = progress.into_resolve_futures().unwrap();
            if pulse {
                assert_eq!(pending.snapshot.vm_state.ownership_child_counts(), (1, 0, 0));
                observed_pulse = true;
            }
            let results = if first {
                Vec::new()
            } else {
                pending
                    .pending_call_ids()
                    .iter()
                    .map(|id| (*id, ExtFunctionResult::Return(MontyObject::string("ok"))))
                    .collect()
            };
            progress = pending
                .resume_native(results, Some("FIRST".into()), PrintWriter::Disabled)
                .unwrap();
            first = false;
        }
        assert!(observed_pulse);
    }
}

/// Gather first-error and cancellation release lifetime links before parent cleanup.
#[test]
fn ownership_concurrent2_gather_records() {
    for (fixture, cancel) in [
        (
            include_str!("../fixtures/concurrency/concurrent_io/gather_host.py"),
            true,
        ),
        (
            include_str!("../fixtures/concurrency/concurrent_io/gather_first_error.py"),
            false,
        ),
    ] {
        for _ in 0..24 {
            let mut progress = start_scoped("gather-records.py", fixture);
            let mut calls = Vec::new();
            let mut first = true;
            let mut observed = false;
            loop {
                let mut parent_cleanup = false;
                while let ReplProgress::FunctionCall(call) = progress {
                    let label = call.args.arg(0).unwrap().as_str().unwrap().to_owned();
                    parent_cleanup |= label == "parent-cleanup";
                    calls.push((call.call_id, label));
                    progress = call.resume_pending(PrintWriter::Disabled).unwrap();
                }
                if matches!(progress, ReplProgress::Complete { .. }) {
                    break;
                }
                let pending = progress.into_resolve_futures().unwrap();
                if parent_cleanup {
                    assert_eq!(pending.snapshot.vm_state.ownership_child_counts(), (1, 0, 0));
                    assert_eq!(pending.snapshot.vm_state.ownership_gather_counts(), (0, 0, 0, 0));
                    observed = true;
                }
                let ids = pending.pending_call_ids();
                let selected = ["continue", "cleanup-B", "cleanup-A", "A", "parent-cleanup"]
                    .iter()
                    .find_map(|label| calls.iter().find(|(id, name)| ids.contains(id) && name == label))
                    .map(|(id, _)| *id)
                    .unwrap();
                let results = if first && cancel {
                    Vec::new()
                } else {
                    vec![(selected, ExtFunctionResult::Return(MontyObject::string("ok")))]
                };
                progress = pending
                    .resume_native(results, cancel.then(|| "FIRST".into()), PrintWriter::Disabled)
                    .unwrap();
                first = false;
            }
            assert!(observed, "parent cleanup missing: cancel={cancel}, calls={calls:?}");
        }
    }
}

#[test]
fn ownership_concurrent2_gather_delivery() {
    for cancel in [false, true] {
        let fixture = include_str!("../fixtures/concurrency/concurrent_io/gather_host.py");
        probe_pending(start_scoped("join.py", fixture), |vm| {
            vm.ownership_probe_gather_delivery(cancel);
        });
    }
}

#[test]
fn ownership_concurrent2_join_delivery() {
    let fixture = include_str!("../fixtures/concurrency/concurrent_io/children_errors.py");
    probe_pending(start_scoped("join.py", fixture), |vm| {
        vm.ownership_probe_join_delivery();
    });
}

#[test]
fn ownership_compatibility11_saved_task_discrimination() {
    // Literal diagnostic is ORIGINAL, never the different handled PARKED.
    let source = r"from __monty_host__ import host_coroutines
from asyncio import CancelledError
def operation():
    return (yield exchange('selector'))
async def choose():
    await operation()
    return TypeError
async def body():
    try:
        raise TypeError('PARKED')
    except TypeError:
        try:
            raise TypeError('ORIGINAL')
        except await choose():
            return 'wrong-handler'
async def entry():
    try:
        return await body()
    except CancelledError as error:
        assert str(error) == 'FIRST'
        return 'caught'
";
    for restored in [false, true] {
        let mut repl = MontyRepl::new(
            "compatibility11.py",
            ResourceTracker::default(),
            CompileOptions::default(),
        );
        repl.feed_run(
            source,
            vec![("exchange".into(), MontyObject::function("exchange", None))],
            PrintWriter::Disabled,
        )
        .unwrap();
        #[cfg(feature = "ref-count-return")]
        let baseline = repl.heap_entry_count();
        let progress = repl
            .feed_start("entry()._native1()", vec![], PrintWriter::Disabled)
            .unwrap()
            .into_function_call()
            .unwrap()
            .resume_pending(PrintWriter::Disabled)
            .unwrap();
        let mut pending = progress.into_resolve_futures().unwrap();
        let ReplSnapshot {
            mut repl,
            mut executor,
            vm_state,
        } = pending.snapshot;
        let vm_state = repl
            .heap
            .with(&mut (&mut executor, &mut repl.state), |reader, (executor, state)| {
                let mut vm = VM::restore(
                    vm_state,
                    state,
                    &mut executor.tables,
                    &executor.program,
                    reader,
                    PrintWriter::Disabled,
                );
                vm.compatibility11_save_main_task();
                vm.snapshot()
            });
        pending.snapshot = ReplSnapshot {
            repl,
            executor,
            vm_state,
        };
        let progress = ReplProgress::ResolveFutures(pending);
        let progress = if restored {
            let bytes = dump("compatibility11.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
            drop(progress.into_repl());
            let Session::Suspended(progress) = Dump::load(&bytes).unwrap().state else {
                panic!("suspended")
            };
            *progress
        } else {
            progress
        };
        let progress = progress
            .into_resolve_futures()
            .unwrap()
            .snapshot
            .resume_turn(Turn::New, PrintWriter::Disabled, |vm| {
                vm.compatibility11_cancel_with_unrelated_parked_stack()?;
                vm.resume_with_resolved_futures(vec![])
            })
            .unwrap();
        let (mut repl, outcome) = progress.into_complete().unwrap();
        let pairs = outcome.as_ref().pairs().unwrap();
        let diagnostic = pairs
            .iter()
            .find(|(k, _)| k.as_str() == Some("interrupted_error"))
            .unwrap()
            .1
            .pairs()
            .unwrap();
        assert!(
            diagnostic
                .iter()
                .any(|(k, v)| k.as_str() == Some("message") && v.as_str() == Some("ORIGINAL"))
        );
        assert!(
            pairs
                .iter()
                .any(|(k, v)| k.as_str() == Some("value") && v.as_str() == Some("caught"))
        );
        // Contextual retirement is checked before teardown, with all guest
        // exception owners gone; functions here are interned, not heap roots.
        repl.feed_run("[]", vec![], PrintWriter::Disabled).unwrap();
        #[cfg(feature = "ref-count-return")]
        {
            eprintln!(
                "compatibility11 saved restored={restored}: live={}",
                repl.heap_entry_count()
            );
            assert_eq!(repl.heap_entry_count(), baseline);
        }
    }
}
