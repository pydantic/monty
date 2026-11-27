use super::*;
use crate::symbols::SymbolTable;

fn assert_depth_limit(code: &str, required_depth: u16) {
    let parse = |budget| {
        let parsed = parse_shallow(code, Mode::Module).expect("expected a shallow AST");
        assert!(parsed.errors().is_empty(), "{:?}", parsed.errors());
        let parsed = parsed.try_into_module().expect("expected a module");
        let mut symbols = SymbolTable::new(code);
        let mut symbols = CompileSymbols::direct(&mut symbols);
        let mut parser = Parser::new(code, SymbolId::EMPTY, &mut symbols, Vec::new(), false);
        parser.depth_remaining = budget;
        let result = parser.parse_statements(parsed.into_syntax().body);
        if result.is_ok() {
            assert_eq!(parser.depth_remaining, budget);
        }
        result
    };
    parse(required_depth).expect("source should fit its depth budget");
    let ParseError::Syntax { msg, .. } = parse(required_depth - 1).expect_err("expected a depth error") else {
        panic!("expected SyntaxError");
    };
    assert_eq!(msg, "Source is too deeply nested");
}

#[test]
fn multi_item_with_charges_each_enclosing_level() {
    assert_depth_limit("with a, b:\n    with c, d:\n        pass\n", 5);
    assert_depth_limit("with a, b.c.d:\n    pass\n", 5);
    assert_depth_limit("with a.b.c.d, e:\n    pass\n", 5);
    assert_depth_limit("with a, b as ((c,),):\n    pass\n", 5);
}

#[test]
fn elif_and_else_use_their_lowered_depth() {
    assert_depth_limit("if a: pass\nelif b: pass\nelif c:\n    if d: pass\n", 5);
    assert_depth_limit("if a: pass\nelif b: pass\nelse:\n    if c: pass\n", 4);
    assert_depth_limit("if a: pass\nelif b:\n    if c: pass\nelif d: pass\n", 4);
}
