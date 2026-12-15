use monty_types::ResourceTracker;

use super::TypeRef;
use crate::{
    heap::{HeapData, TrackedHeap},
    heap_data::HeapKind,
    intern::StringId,
    types::{Class, Dict, Type},
    value::{EitherStr, Value},
};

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
