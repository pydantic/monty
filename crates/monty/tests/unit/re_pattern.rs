use std::rc::Rc;

use monty_types::ResourceTracker;

use super::{RePattern, ReText};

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
