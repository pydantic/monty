//! This test has its own process because the allocator counters are process-wide.

use std::sync::atomic::Ordering;

use monty_types::{BASELINE_MEMORY, LIVE_MEMORY, ResourceLimits, ResourceTracker};

#[test]
fn no_growth_reservations_succeed_above_the_soft_limit() {
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(16));
    let mut text = String::with_capacity(8);
    let capacity = text.capacity();
    BASELINE_MEMORY.store(0, Ordering::Relaxed);
    LIVE_MEMORY.store(17, Ordering::Relaxed);

    assert!(tracker.string_with_capacity(0).unwrap().is_empty());
    tracker.reserve_string_to(&mut text, capacity).unwrap();
    assert!(tracker.reserve_string_to(&mut text, capacity + 1).is_err());
    assert_eq!(text.capacity(), capacity);
}
