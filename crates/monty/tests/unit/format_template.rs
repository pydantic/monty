use std::{
    hint::spin_loop,
    time::{Duration, Instant},
};

use monty_types::{ResourceLimits, ResourceTracker};

use crate::{
    args::ArgValues,
    exception_private::RunError,
    heap::TrackedHeap,
    run::{Program, SessionTables},
    str_format::str_format,
};

#[test]
fn formatting_checks_an_exhausted_budget_before_field_lookup() {
    let tracker = ResourceTracker::new(ResourceLimits::default().max_feed_duration(Duration::ZERO));
    tracker.on_execution_start();
    let wall = Instant::now();
    while tracker.check_time().is_ok() {
        assert!(
            wall.elapsed() < Duration::from_secs(10),
            "execution clock did not advance"
        );
        spin_loop();
    }
    tracker.on_execution_stop();
    let mut heap = TrackedHeap::new(16, tracker);
    Program::for_tests().with_test_vm(&mut heap, &mut SessionTables::default(), |vm| {
        assert!(matches!(
            str_format("{missing}", ArgValues::Empty, vm),
            Err(RunError::UncatchableExc(_))
        ));
    });
}
