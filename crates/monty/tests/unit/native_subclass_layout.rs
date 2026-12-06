use super::{BuiltinsFunctions, TypeDef};

#[test]
fn native_subclasses_require_explicit_support() {
    let def = TypeDef::new("example", &[]).basetype();
    assert_eq!(def.subclass_new, None);

    let def = def.subclass_new(BuiltinsFunctions::ObjectNew);
    assert_eq!(def.subclass_new, Some(BuiltinsFunctions::ObjectNew));
}

#[test]
#[should_panic(expected = "subclass_new requires basetype")]
fn native_subclass_layout_requires_basetype() {
    TypeDef::new("example", &[]).subclass_new(BuiltinsFunctions::ObjectNew);
}
