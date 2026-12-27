//! Parsing, writing and walking Python programs.

use std::cell::RefCell;

use ruff_python_ast::{
    ExceptHandler, Expr, ExprContext, Stmt, Suite,
    visitor::transformer::{Transformer, walk_expr},
};
use ruff_python_codegen::{Generator, Indentation};
use ruff_python_parser::{Parsed, parse_expression, parse_module};
use ruff_source_file::LineEnding;

/// Parses a program, or `None` if it is not valid Python.
#[must_use]
pub fn parse(source: &str) -> Option<Suite> {
    parse_module(source).ok().map(Parsed::into_suite)
}

/// Parses one expression.
#[must_use]
pub fn parse_expr(source: &str) -> Option<Expr> {
    parse_expression(source).ok().map(Parsed::into_expr)
}

/// The source of a program.
pub fn write(body: &[Stmt]) -> String {
    let indentation = Indentation::default();
    body.iter()
        .map(|stmt| Generator::new(&indentation, LineEnding::Lf).stmt(stmt))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The source of an expression.
pub fn write_expr(expr: &Expr) -> String {
    Generator::new(&Indentation::default(), LineEnding::Lf).expr(expr)
}

/// Whether `expr` is read, so that any other expression can stand in its place.
pub fn is_value(expr: &Expr) -> bool {
    let ctx = match expr {
        Expr::Name(name) => name.ctx,
        Expr::Attribute(attribute) => attribute.ctx,
        Expr::Subscript(subscript) => subscript.ctx,
        Expr::List(list) => list.ctx,
        Expr::Tuple(tuple) => tuple.ctx,
        Expr::Starred(_) | Expr::Slice(_) | Expr::IpyEscapeCommand(_) => return false,
        _ => ExprContext::Load,
    };
    ctx == ExprContext::Load
}

/// Calls `visit` on every expression of a program, outermost first; it returns whether to
/// go on into the expression's own parts.
pub fn for_each_expr(body: &mut [Stmt], visit: &mut dyn FnMut(&mut Expr) -> bool) {
    struct Walk<'a>(RefCell<&'a mut dyn FnMut(&mut Expr) -> bool>);

    impl Transformer for Walk<'_> {
        fn visit_expr(&self, expr: &mut Expr) {
            let descend = (self.0.borrow_mut())(expr);
            if descend {
                walk_expr(self, expr);
            }
        }
    }

    Walk(RefCell::new(visit)).visit_body(body);
}

/// Calls `visit` on every statement list of a program: the module's, then each block's.
/// An absent `else` or `finally` is not a block.
pub fn for_each_body(body: &mut Suite, visit: &mut dyn FnMut(&mut Suite)) {
    if body.is_empty() {
        return;
    }
    visit(body);
    for stmt in body {
        match stmt {
            Stmt::FunctionDef(def) => for_each_body(&mut def.body, visit),
            Stmt::ClassDef(def) => for_each_body(&mut def.body, visit),
            Stmt::For(stmt) => {
                for_each_body(&mut stmt.body, visit);
                for_each_body(&mut stmt.orelse, visit);
            }
            Stmt::While(stmt) => {
                for_each_body(&mut stmt.body, visit);
                for_each_body(&mut stmt.orelse, visit);
            }
            Stmt::If(stmt) => {
                for_each_body(&mut stmt.body, visit);
                for clause in &mut stmt.elif_else_clauses {
                    for_each_body(&mut clause.body, visit);
                }
            }
            Stmt::With(stmt) => for_each_body(&mut stmt.body, visit),
            Stmt::Try(stmt) => {
                for_each_body(&mut stmt.body, visit);
                for ExceptHandler::ExceptHandler(handler) in &mut stmt.handlers {
                    for_each_body(&mut handler.body, visit);
                }
                for_each_body(&mut stmt.orelse, visit);
                for_each_body(&mut stmt.finalbody, visit);
            }
            Stmt::Match(stmt) => {
                for case in &mut stmt.cases {
                    for_each_body(&mut case.body, visit);
                }
            }
            _ => {}
        }
    }
}
