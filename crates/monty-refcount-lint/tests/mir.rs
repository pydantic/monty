use monty_refcount_lint::{BodyKind, Edge, EdgeKind, Local, Mir, Operand, OperandKind, ParseError, StatementKind};

#[test]
fn keeps_body_identity_line_numbers_and_cleanup_blocks() {
    let source = "fn copy(_1: Value) -> Value {\r\n    let mut _0: Value;\r\n    bb0: {\r\n        _0 = move _1;\r\n        return;\r\n    }\r\n    bb1 (cleanup): {\r\n        resume;\r\n    }\r\n}\r\n\r\n// MIR FOR CTFE\r\nfn copy(_1: Value) -> Value {\r\n    bb0: {\r\n        return;\r\n    }\r\n}\r\nconst NUMBER: u8 = const 1_u8;\r\nconst ARRAY::promoted[0]: [u8; 0] = {\r\n    bb0: {\r\n        return;\r\n    }\r\n}\r\nstatic ARRAY: [u8; 0] = {\r\n    bb0: {\r\n        return;\r\n    }\r\n}\r\n";
    let mir = Mir::parse(source).unwrap();
    assert_eq!(mir.source, source);
    assert_eq!(mir.bodies.len(), 4);
    let body = &mir.bodies[0];
    assert_eq!(
        body.kind,
        BodyKind::Function {
            name: "copy",
            ctfe: false
        }
    );
    assert_eq!(body.lines, 1..11);
    assert_eq!(body.blocks, 0..2);
    assert_eq!(
        mir.locals[body.locals.clone()],
        [Local {
            name: "_0",
            ty: "Value",
            line: 2,
        }]
    );
    let cleanup = &mir.blocks[1];
    assert_eq!(cleanup.number, 1);
    assert!(cleanup.cleanup);
    assert_eq!(cleanup.lines, 7..10);
    assert_eq!(cleanup.statements, 2..3);
    let assignment = &mir.statements[0];
    assert_eq!(assignment.line, 4);
    assert_eq!(assignment.text, "_0 = move _1;");
    assert_eq!(
        assignment.kind,
        StatementKind::Assign {
            place: "_0",
            value: "move _1",
        }
    );
    assert_eq!(mir.statements[2].kind, StatementKind::Exit);
    assert_eq!(
        mir.bodies[1].kind,
        BodyKind::Function {
            name: "copy",
            ctfe: true
        }
    );
    assert_eq!(mir.bodies[1].lines, 13..18);
    assert_eq!(mir.bodies[2].kind, BodyKind::Constant);
    assert_eq!(mir.bodies[3].kind, BodyKind::Static);
}

#[test]
fn indexes_call_operands_without_splitting_groups_or_literals() {
    let mir = Mir::parse(
        r#"fn example() -> () {
    bb0: {
        _0 = <for<'a> fn(&'a str) -> Option<(usize, usize)> as FnOnce<(&str,)>>::call_once(move _1, copy (_2.0: Result<Value, Error>), const ",)\"", const ',', const '🦀', const '\u{7b}') -> [return: bb1, unwind continue];
    }
    bb1: {
        _3 = copy (*_4)() -> [return: bb2, unwind unreachable];
    }
    bb2: {
        drop(_2) -> [return: bb3, unwind unreachable];
    }
    bb3: {
        OpaqueOperation(copy _0);
        goto -> bb4;
    }
    bb4: {
        return;
    }
}
"#,
    )
    .unwrap();
    let StatementKind::Terminator {
        edges,
        call: Some(index),
        ..
    } = &mir.statements[0].kind
    else {
        panic!("expected a call terminator");
    };
    assert_eq!(
        mir.edges[edges.clone()],
        [
            Edge {
                kind: EdgeKind::Return,
                target: Some(1)
            },
            Edge {
                kind: EdgeKind::UnwindExit("continue"),
                target: None
            },
        ]
    );
    assert_eq!(mir.calls.len(), 2);
    let call = &mir.calls[*index];
    assert_eq!(
        call.callee,
        "<for<'a> fn(&'a str) -> Option<(usize, usize)> as FnOnce<(&str,)>>::call_once"
    );
    assert_eq!(call.destination, "_0");
    assert_eq!(
        mir.operands[call.operands.clone()],
        [
            Operand {
                kind: OperandKind::Move,
                text: "_1"
            },
            Operand {
                kind: OperandKind::Copy,
                text: "(_2.0: Result<Value, Error>)"
            },
            Operand {
                kind: OperandKind::Constant,
                text: r#"",)\"""#
            },
            Operand {
                kind: OperandKind::Constant,
                text: "','"
            },
            Operand {
                kind: OperandKind::Constant,
                text: "'🦀'"
            },
            Operand {
                kind: OperandKind::Constant,
                text: r"'\u{7b}'"
            },
        ]
    );
    assert_eq!(mir.calls[1].callee, "copy (*_4)");
    assert!(mir.calls[1].operands.is_empty());
    assert_eq!(
        mir.statements[2].kind,
        StatementKind::Terminator {
            operation: "drop(_2)",
            edges: 4..6,
            call: None,
        }
    );
    assert_eq!(mir.statements[3].kind, StatementKind::Other);
    assert_eq!(mir.statements[3].text, "OpaqueOperation(copy _0);");
    assert_eq!(
        mir.statements[4].kind,
        StatementKind::Terminator {
            operation: "goto",
            edges: 6..7,
            call: None
        }
    );
    assert_eq!(
        mir.edges[6],
        Edge {
            kind: EdgeKind::Jump,
            target: Some(4)
        }
    );
}

#[test]
fn distinguishes_switch_cases_cleanup_edges_and_unknown_edges() {
    let mir = Mir::parse(
        "fn example() -> () {\n    bb0: {\n        switchInt(copy _1) -> [0: bb1, 1: bb2, otherwise: bb3];\n    }\n    bb1: {\n        _0 = f() -> [unwind: bb3];\n    }\n    bb2: {\n        unknown() -> [future edge];\n    }\n    bb3 (cleanup): {\n        resume;\n    }\n}",
    )
    .unwrap();
    assert_eq!(
        mir.edges,
        [
            Edge {
                kind: EdgeKind::Case("0"),
                target: Some(1)
            },
            Edge {
                kind: EdgeKind::Case("1"),
                target: Some(2)
            },
            Edge {
                kind: EdgeKind::Otherwise,
                target: Some(3)
            },
            Edge {
                kind: EdgeKind::Unwind,
                target: Some(3)
            },
            Edge {
                kind: EdgeKind::Unknown("future edge"),
                target: None
            },
        ]
    );
}

#[test]
fn refuses_incomplete_index() {
    let error = Mir::parse("fn missing_block_end() -> () {\n    bb0: {\n        return;\n}").unwrap_err();
    assert_eq!(
        error,
        ParseError {
            line: 4,
            message: "unexpected indentation inside a MIR block",
        }
    );
    let error = Mir::parse("fn missing_body_end() -> () {\n    bb0: {\n        return;\n    }").unwrap_err();
    assert_eq!(
        error,
        ParseError {
            line: 1,
            message: "unterminated MIR body",
        }
    );
}
