use std::hash::RandomState;

use hashbrown::HashMap;
use monty_types::{ResourceLimits, ResourceTracker};

use super::{ReInput, Translator};
use crate::exception_private::{ExcType, RunError};

#[test]
fn named_capture_budgets_key_and_bucket_growth_together() {
    let mut names = HashMap::with_capacity_and_hasher(8, RandomState::new());
    for i in 0..names.capacity() {
        names.insert(format!("g{i}"), i + 1);
    }
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(2 * names.allocation_size()));
    let mut translator = Translator::new(ReInput::Bytes(b""), 0, false, &tracker).unwrap();
    translator.group_widths.reserve(1);
    translator.group_names = names;

    let Err(RunError::UncatchableExc(error)) = translator.open_group(Some("new_name")) else {
        panic!("the key and replacement buckets do not fit together");
    };
    assert_eq!(error.exc.exc_type(), ExcType::MemoryError);
    assert!(!translator.group_names.contains_key("new_name"));
}
