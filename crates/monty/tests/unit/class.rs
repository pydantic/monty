use super::Class;
use crate::{
    heap::Heap,
    intern::{Interns, StringId},
    types::{Dict, OwnedTypeRef, Type, TypeRef},
    value::EitherStr,
};

fn metaclass(heap: &Heap) -> Class {
    Class::with_bases(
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
    let restored: Class = minicbor_serde::from_slice(&dump).unwrap();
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

#[test]
fn legacy_descriptor_hints_cannot_skip_metaclass_hooks() {
    let heap = Heap::new(16);
    let mut dump = serde_json::to_value(metaclass(&heap)).unwrap();
    let fields = dump.as_object_mut().unwrap();
    fields.remove("hints").unwrap();
    fields.insert("descriptor_free".into(), true.into());
    fields.insert("data_descriptor_free".into(), true.into());

    let class: Class = serde_json::from_value(dump).unwrap();
    assert!(!class.descriptor_free());
    assert!(!class.data_descriptor_free());
}
