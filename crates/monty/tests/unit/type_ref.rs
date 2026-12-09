use monty_types::ResourceTracker;

use super::TypeRef;
use crate::{
    defer_drop,
    heap::{HeapData, TrackedHeap},
    identity::Identity,
    intern::StringId,
    run::{Program, SessionTables},
    types::{Class, Dict, Instance, Type, py_trait::PyObjectIdentity},
    value::{EitherStr, Value},
};

#[test]
fn native_type_names_intern_only_for_identity() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    Program::for_tests().with_test_vm(&mut heap, &mut SessionTables::default(), |vm| {
        let date = TypeRef::Native(Type::Date);
        let name = date.name(vm.heap, vm.interns);
        assert_eq!(format!("{name:>15}"), "  datetime.date");
        assert_eq!(date.dunder_name(vm.heap, vm.interns).as_str(), "date");
        assert!(vm.interns.get_string_id_by_name("datetime.date").is_none());
        let identity = name.py_identity();
        let id = vm.interns.get_string_id_by_name("datetime.date").unwrap();
        let retained = name.clone_value(vm.heap);
        assert!(matches!(retained, Value::InternString(i) if i == id));
        assert!(identity == Identity::new(&retained));
    });
}

#[test]
fn retained_instance_type_name_survives_the_class() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    Program::for_tests().with_test_vm(&mut heap, &mut SessionTables::default(), |vm| {
        let name = EitherStr::new("HeapBackedClassName", vm.heap);
        let name_id = name.heap_id().unwrap();
        let class = Class::new(name, Dict::new(), vm.heap);
        let class_id = vm.heap.allocate_as(class).into_id();
        let instance = Value::allocate(Instance::new(class_id, Dict::new()), vm.heap);
        let retained = instance.py_type_name(vm).clone_value(vm.heap);
        defer_drop!(retained, vm);
        instance.drop_with(vm);
        assert_eq!(retained.ref_id(), Some(name_id));
        assert_eq!(retained.as_str(vm), Some("HeapBackedClassName"));
    });
}

#[test]
fn subclass_mro_scan_propagates_poll_error() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    let class = Class::new(EitherStr::Interned(StringId::EMPTY), Dict::new(), &heap);
    let id = heap.allocate(HeapData::Class(Box::new(class)));
    let ty = TypeRef::Class(id);
    let other = TypeRef::Native(Type::Type);

    assert!(!ty.is_subclass_of(other, &heap));
    assert_eq!(ty.try_is_subclass_of(other, &heap, || Err("stop")), Err("stop"));

    Value::Ref(id).drop_with(&mut heap);
}
