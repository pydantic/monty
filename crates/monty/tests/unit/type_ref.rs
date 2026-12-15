use monty_types::{MontyUuid, ResourceTracker};

use super::TypeRef;
use crate::{
    heap::{DropWithContext, HeapData, TrackedHeap},
    intern::StringId,
    types::{Dict, HostClassType, NamedTupleClass, PyClass, Type},
    value::{EitherStr, Value},
};

#[test]
fn only_python_classes_narrow_to_class_ids() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    let name = || EitherStr::Interned(StringId::EMPTY);
    let class = PyClass::new(name(), Dict::new(), &heap);
    let id = heap.allocate(HeapData::Class(Box::new(class)));
    let tuple = NamedTupleClass::new(name(), vec![], vec![], Value::None);
    let tuple_id = heap.allocate(HeapData::NamedTupleClass(Box::new(tuple)));
    let host = HostClassType::new(name(), MontyUuid::from_u128(1), false, Dict::new());
    let host_id = heap.with(&mut (), |heap, ()| heap.allocate_host_type(host));

    let ty = TypeRef::Class(id);
    assert_eq!(ty.as_py_class(&heap).map(TypeRef::from), Some(ty));
    assert!(TypeRef::Native(Type::Object).as_py_class(&heap).is_none());
    assert!(TypeRef::Class(tuple_id).as_py_class(&heap).is_none());
    assert!(TypeRef::Class(host_id).as_py_class(&heap).is_none());

    [Value::Ref(id), Value::Ref(tuple_id), Value::Ref(host_id)].drop_with(&mut heap);
}

#[test]
fn subclass_mro_scan_propagates_poll_error() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    let class = PyClass::new(EitherStr::Interned(StringId::EMPTY), Dict::new(), &heap);
    let id = heap.allocate(HeapData::Class(Box::new(class)));
    let ty = TypeRef::Class(id);
    let other = TypeRef::Native(Type::Type);

    assert!(!ty.is_subclass_of(other, &heap));
    assert_eq!(ty.try_is_subclass_of(other, &heap, || Err("stop")), Err("stop"));

    Value::Ref(id).drop_with(&mut heap);
}
