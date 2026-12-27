use super::Type;

#[test]
fn native_subclass_allocator_matches_supported_bases() {
    assert!(Type::Object.has_subclass_allocator());
    assert!(Type::BaseException.has_subclass_allocator());
    assert!(Type::ValueError.has_subclass_allocator());

    assert!(Type::List.def().basetype);
    assert!(!Type::List.has_subclass_allocator());

    assert!(Type::Int.def().basetype);
    assert!(!Type::Int.has_subclass_allocator());

    assert!(!Type::Bool.def().basetype);
    assert!(!Type::Bool.has_subclass_allocator());
}
