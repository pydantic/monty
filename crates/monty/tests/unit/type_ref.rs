use monty_types::ResourceTracker;

use super::{OwnedTypeRef, TypeRef};
use crate::{
    heap::{HeapData, TrackedHeap},
    heap_data::HeapKind,
    heap_traits::ContainsHeap,
    intern::StringId,
    types::{Class, Dict, Type},
    value::{EitherStr, Value},
};

#[test]
fn test_type_ref_to_owned_ref() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    let native = TypeRef::Native(Type::Int);
    let owned_native = native.to_owned_ref(&heap);
    assert_eq!(owned_native, OwnedTypeRef::Native(Type::Int));

    let class = Class::new(EitherStr::new("Foo", &heap), Dict::new(), &heap);
    let class_id = heap.allocate(HeapData::Class(Box::new(class)));
    let class_ref = TypeRef::Class(class_id);
    let owned_class = class_ref.to_owned_ref(&heap);
    assert_eq!(owned_class, OwnedTypeRef::Class(class_id));
    heap.dec_ref(class_id);
    heap.dec_ref(class_id);
}

#[test]
fn test_owned_type_ref_clone_with_heap() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    let class = Class::new(EitherStr::new("Bar", &heap), Dict::new(), &heap);
    let class_id = heap.allocate(HeapData::Class(Box::new(class)));
    let owned_class = OwnedTypeRef::Class(class_id);
    let cloned_owned = owned_class.clone_with_heap(&heap);
    assert_eq!(cloned_owned, OwnedTypeRef::Class(class_id));
    heap.dec_ref(class_id);
    heap.dec_ref(class_id);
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

    Value::Ref(HeapKind::Class, id).drop_with(&mut heap);
}
