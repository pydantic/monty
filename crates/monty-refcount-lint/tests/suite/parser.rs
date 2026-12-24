use monty_refcount_lint::{BodyKind, EdgeKind, Mir, OperandKind};

use crate::common::Fixture;

#[test]
fn emitted_mir_keeps_body_identity_line_numbers_and_cleanup_edges() {
    let fixture = Fixture::new(include_str!("../fixtures/parser.rs"));
    let text = fixture.mir.replace('\n', "\r\n");
    let mir = Mir::parse(&text).unwrap();
    assert_eq!(mir.source, text);
    for ctfe in [false, true] {
        assert!(mir.bodies.iter().any(|body| body.kind
            == BodyKind::Function {
                name: "increment",
                ctfe
            }));
    }
    assert!(mir.bodies.iter().any(|body| body.kind == BodyKind::Static));
    assert!(mir.bodies.iter().any(|body| body.kind == BodyKind::Constant));
    assert!(mir.blocks.iter().any(|block| block.cleanup));
    assert!(mir.statements.iter().all(|statement| {
        text.lines()
            .nth(statement.line - 1)
            .unwrap()
            .trim_start()
            .starts_with(statement.text)
    }));
    for kind in [
        EdgeKind::Case("0"),
        EdgeKind::Case("1"),
        EdgeKind::Otherwise,
        EdgeKind::Unwind,
    ] {
        assert!(mir.edges.iter().any(|edge| edge.kind == kind), "{kind:?}");
    }
}

#[test]
fn emitted_call_literals_are_not_split_into_operands() {
    let fixture = Fixture::new(include_str!("../fixtures/parser.rs"));
    let mir = Mir::parse(&fixture.mir).unwrap();
    let call = mir
        .calls
        .iter()
        .find(|call| {
            mir.operands[call.operands.clone()]
                .iter()
                .any(|operand| operand.text == "'🦀'")
        })
        .unwrap();
    let literals = &mir.operands[call.operands.clone()];
    assert_eq!(literals.len(), 4);
    assert_eq!(literals[0].kind, OperandKind::Move);
    assert!(
        literals[1..]
            .iter()
            .all(|operand| operand.kind == OperandKind::Constant)
    );
    assert_eq!(
        literals[1..].iter().map(|operand| operand.text).collect::<Vec<_>>(),
        ["','", "'🦀'", "'{'"]
    );
    assert!(
        mir.statements
            .iter()
            .any(|statement| statement.text.contains(r#"const ",)\"""#))
    );
}
