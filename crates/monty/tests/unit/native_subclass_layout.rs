use super::Type;

#[test]
fn inheriting_object_new_does_not_enable_native_subclasses() {
    assert!(Type::Object.has_subclass_allocator());
    assert!(Type::List.def().basetype);
    assert!(!Type::List.has_subclass_allocator());
}
