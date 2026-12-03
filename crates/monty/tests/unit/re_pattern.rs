use std::rc::Rc;

use super::{RePattern, ReText};

#[test]
fn nonempty_retry_is_retained_only_by_standalone_patterns() {
    let Ok(shared) = RePattern::compile_bounded(ReText::Bytes(b"|.".to_vec()), 0, 64 * 1024) else {
        panic!("pattern should fit the cache");
    };
    let standalone = shared.clone_for_python();

    let first = shared.nonempty_regex().unwrap().unwrap();
    let second = shared.nonempty_regex().unwrap().unwrap();
    assert!(!Rc::ptr_eq(&first, &second));

    let first = standalone.nonempty_regex().unwrap().unwrap();
    let second = standalone.nonempty_regex().unwrap().unwrap();
    assert!(Rc::ptr_eq(&first, &second));
}
