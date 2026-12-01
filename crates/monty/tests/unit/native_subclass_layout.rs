use super::TypeDef;

#[test]
fn native_subclasses_require_explicit_support() {
    let def = TypeDef::new("example", &[]).basetype();
    assert!(!def.supports_subclassing);

    let def = def.supports_subclassing();
    assert!(def.supports_subclassing);
}

#[test]
#[should_panic(expected = "supports_subclassing requires basetype")]
fn native_subclass_layout_requires_basetype() {
    TypeDef::new("example", &[]).supports_subclassing();
}
