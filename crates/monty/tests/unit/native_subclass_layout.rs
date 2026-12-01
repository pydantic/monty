use super::{SubclassLayout, TypeDef};

#[test]
fn native_subclasses_require_an_explicit_layout() {
    let def = TypeDef::new("example", &[]).basetype();
    assert!(def.subclass_layout.is_none());

    let def = def.supports_subclassing(SubclassLayout::Object);
    assert!(matches!(def.subclass_layout, Some(SubclassLayout::Object)));
}

#[test]
#[should_panic(expected = "supports_subclassing requires basetype")]
fn native_subclass_layout_requires_basetype() {
    TypeDef::new("example", &[]).supports_subclassing(SubclassLayout::Object);
}
