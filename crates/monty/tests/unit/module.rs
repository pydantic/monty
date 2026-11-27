use monty_types::ResourceTracker;

use super::Module;
use crate::{
    defer_drop,
    heap::{ContainsHeap, TrackedHeap},
    run::{Program, SessionTables},
    symbols::StaticStrings,
    types::List,
    value::Value,
};

#[test]
fn replacing_a_module_attribute_releases_its_old_value() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    Program::for_tests().with_test_vm(&mut heap, &mut SessionTables::default(), |vm| {
        let mut module = Module::new(StaticStrings::Sys, vm.symbols);
        let value = Value::allocate(List::new(Vec::new()), vm.heap);
        defer_drop!(value, vm);
        let id = value.ref_id().unwrap();
        module.set_attr(StaticStrings::Argv, value.clone_with_heap(vm), vm);
        assert_eq!(vm.heap.heap().get_refcount(id), 2);
        module.set_attr(StaticStrings::Argv, Value::None, vm);
        assert_eq!(vm.heap.heap().get_refcount(id), 1);

        module.set_attr_runtime("runtime_attr", value.clone_with_heap(vm), vm);
        assert_eq!(vm.heap.heap().get_refcount(id), 2);
        module.set_attr_runtime("runtime_attr", Value::None, vm);
        assert_eq!(vm.heap.heap().get_refcount(id), 1);
    });
}
