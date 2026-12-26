use monty_types::ResourceTracker;

use super::Range;
use crate::{
    defer_drop,
    heap::TrackedHeap,
    run::{Program, SessionTables},
    types::py_trait::PyObjectIdentity,
};

#[test]
fn range_view_preserves_inline_and_heap_identity() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    Program::for_tests().with_test_vm(&mut heap, &mut SessionTables::default(), |vm| {
        // Both ranges yield only zero, but the wider step requires heap storage.
        for step in [1, 1 << 32] {
            let value = Range::new(0, 1, step).into_value(vm.heap);
            defer_drop!(value, vm);
            assert!(value.py_value(vm).py_identity() == value.id());
        }
    });
}
