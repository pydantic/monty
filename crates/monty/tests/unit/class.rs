use super::PyClass;
use crate::{
    heap::Heap,
    intern::{Interns, StringId},
    types::{Dict, OwnedTypeRef, Type, TypeRef},
    value::EitherStr,
};

fn metaclass(heap: &Heap) -> PyClass {
    PyClass::with_bases(
        EitherStr::Interned(StringId::EMPTY),
        Dict::new(),
        None,
        Box::new([OwnedTypeRef::Native(Type::Type)]),
        Box::new([TypeRef::Native(Type::Type), TypeRef::Native(Type::Object)]),
        heap,
    )
}

#[test]
fn metaclass_layout_comes_from_mro_after_restore() {
    let heap = Heap::new(16);
    let class = metaclass(&heap);
    assert!(class.is_metaclass());

    let dump = minicbor_serde::to_vec(&class).unwrap();
    let restored: PyClass = minicbor_serde::from_slice(&dump).unwrap();
    assert!(restored.is_metaclass.get().is_none());
    assert!(restored.is_metaclass());
}

#[test]
fn class_lookup_propagates_ancestor_poll_error() {
    let heap = Heap::new(16);
    let interns = Interns::new("");
    let class = metaclass(&heap);
    assert!(class.lookup("__call__", &heap, &interns).is_none());
    assert!(matches!(
        class.try_lookup("__call__", &heap, &interns, |_| Err("stop")),
        Err("stop")
    ));
}
