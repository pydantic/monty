use std::{rc::Rc, thread, time::Duration};

use monty_types::{ResourceLimits, ResourceTracker};

use super::{ReInput, RePattern, ReText};
use crate::exception_private::{ExcType, RunError};

#[test]
fn nonempty_retry_is_retained_only_by_standalone_patterns() {
    let tracker = ResourceTracker::default();
    let Ok(shared) = RePattern::compile_bounded(ReText::Bytes(b"|.".to_vec()), 0, 64 * 1024, &tracker) else {
        panic!("pattern should fit the cache");
    };
    let standalone = shared.clone_for_python(&tracker).unwrap();

    let first = shared.nonempty_regex(&tracker).unwrap().unwrap();
    let second = shared.nonempty_regex(&tracker).unwrap().unwrap();
    assert!(!Rc::ptr_eq(&first, &second));

    let first = standalone.nonempty_regex(&tracker).unwrap().unwrap();
    let second = standalone.nonempty_regex(&tracker).unwrap().unwrap();
    assert!(Rc::ptr_eq(&first, &second));
}

#[test]
fn lazy_engines_preflight_the_ast() {
    let mut source = vec![b'|'; 4096];
    source.push(b'a');
    let pattern = RePattern::compile(ReText::Bytes(source), 0, &ResourceTracker::default()).unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(64 * 1024));

    for result in [
        pattern.match_regex(&tracker).map(|_| ()),
        pattern.fullmatch_regex(&tracker).map(|_| ()),
        pattern.nonempty_regex(&tracker).map(|_| ()),
    ] {
        let Err(RunError::UncatchableExc(error)) = result else {
            panic!("expected a resource error, got {result:?}");
        };
        assert_eq!(error.exc.exc_type(), ExcType::MemoryError);
    }
}

#[test]
fn nonempty_retry_checks_the_deadline() {
    let pattern = RePattern::compile(ReText::Bytes(b"|.".to_vec()), 0, &ResourceTracker::default()).unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_turn_duration(Duration::ZERO));
    let text = ReInput::Bytes(b"aa");
    let mut matches = pattern.matches(&text, &tracker);
    assert_eq!(matches.next().unwrap().unwrap(), (0, 0));
    assert_eq!(matches.next().unwrap().unwrap(), (0, 1));
    assert_eq!(matches.next().unwrap().unwrap(), (1, 1));

    tracker.on_execution_start();
    thread::sleep(Duration::from_millis(1));
    let Some(Err(RunError::UncatchableExc(error))) = matches.next() else {
        panic!("the retry should stop at the deadline");
    };
    tracker.on_execution_stop();
    assert_eq!(error.exc.exc_type(), ExcType::TimeoutError);
}
