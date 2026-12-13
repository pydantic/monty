//! Shared execution and live-heap census helpers for the runtime suites.

use std::{fmt::Display, mem};

use monty::{Dump, MontyRepl, MontyRun, ReplProgress, Session, SessionRef, dump};
use monty_types::{CompileOptions, ExtFunctionResult, MontyObject, PrintWriter, ResourceLimits, ResourceTracker};

/// Inspect all live owners after GC and before globals or the heap are destroyed.
pub(super) fn checked_run(source: &str) -> monty::RefCountOutput {
    let mut run = MontyRun::new(source.to_owned(), "generator.py", vec![], CompileOptions::default()).unwrap();
    let output = run.run_ref_counts(vec![]).unwrap();
    assert!(
        output.unreachable.is_empty(),
        "unreachable owners: {:?}",
        output.unreachable
    );
    output
}

/// A low GC interval makes abandonment collection observable between feeds.
pub(super) fn new_repl() -> MontyRepl {
    MontyRepl::new(
        "generator.py",
        ResourceTracker::new(ResourceLimits::default().gc_interval(1)),
        CompileOptions::default(),
    )
}

/// Trigger a collection after abandoning a continuation, before destroying the REPL.
pub(super) const COLLECT: &str = "pulse = []\npulse = None";

/// Discard the original and two independent restores. Resume a fresh copy of the same bytes.
pub(super) fn restore_after_disposal(
    mut progress: ReplProgress,
    filename: &str,
    baseline: usize,
    cleanup: &str,
    cut: impl Display,
) -> ReplProgress {
    let bytes = dump(filename, None, &[], SessionRef::Suspended(&progress)).unwrap();
    assert_eq!(&bytes[..6], b"MONTY\0");
    assert_eq!(&bytes[6..8], &monty::DUMP_VERSION.to_le_bytes());
    let kind = mem::discriminant(&progress);
    for branch in ["original", "first restore", "second restore"] {
        let mut repl = progress.into_repl();
        repl.feed_run(cleanup, vec![], PrintWriter::Disabled).unwrap();
        assert_eq!(repl.heap_entry_count(), baseline, "{filename}/{cut}/{branch}");
        let Session::Suspended(restored) = Dump::load(&bytes).unwrap().state else {
            panic!("expected a suspended REPL at {filename}/{cut}");
        };
        progress = *restored;
        assert_eq!(mem::discriminant(&progress), kind, "{filename}/{cut}/{branch}");
    }
    progress
}

/// Repeatedly restore and abandon every cut, checking owners before heap teardown.
pub(super) fn check_public_fixture_snapshots(source: &str) {
    let definitions = source.strip_suffix("asyncio.run(main())\n").expect("entry");
    let mut repl = new_repl();
    repl.feed_run(
        definitions,
        vec![("exchange".into(), MontyObject::function("exchange", None))],
        PrintWriter::Disabled,
    )
    .unwrap();
    let baseline = repl.heap_entry_count();
    for _ in 0..3 {
        let mut progress = repl
            .feed_start("asyncio.run(main())", vec![], PrintWriter::Disabled)
            .unwrap();
        let mut cuts = 0;
        while !matches!(progress, ReplProgress::Complete { .. }) {
            cuts += 1;
            assert!(cuts <= 30);
            let copy = restore_after_disposal(progress, "extensions.py", baseline, COLLECT, cuts);
            progress = if matches!(copy, ReplProgress::FunctionCall(_)) {
                copy.into_function_call()
                    .unwrap()
                    .resume_pending(PrintWriter::Disabled)
                    .unwrap()
            } else {
                let pending = copy.into_resolve_futures().unwrap();
                let ids = pending.pending_call_ids().to_vec();
                pending
                    .resume(
                        ids.into_iter()
                            .map(|id| (id, ExtFunctionResult::Return(MontyObject::string("ok"))))
                            .collect(),
                        PrintWriter::Disabled,
                    )
                    .unwrap()
            };
        }
        let (completed, output) = progress.into_complete().unwrap();
        assert_eq!(output, MontyObject::string("\"ok\""));
        repl = completed;
        repl.feed_run(COLLECT, vec![], PrintWriter::Disabled).unwrap();
        assert_eq!(repl.heap_entry_count(), baseline, "completed history: {source}");
    }
}
