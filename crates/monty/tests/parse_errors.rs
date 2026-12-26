use std::fmt::Write;

use insta::{allow_duplicates, assert_snapshot};
use monty::MontyRun;
use monty_types::{CompileOptions, ExcType, MontyException, MontyObject};

/// Helper to extract the exception from a parse error.
fn get_parse_err(code: impl Into<String>) -> MontyException {
    let result = MontyRun::new(code.into(), "test.py", vec![], CompileOptions::default());
    result.expect_err("expected parse error")
}

/// `yield` outside a function or inside a comprehension's own scope, and `yield from` in an
/// `async def`, are rejected with CPython's messages; a comprehension's first iterable
/// belongs to the enclosing scope.
#[test]
fn misplaced_yield_returns_syntax_error() {
    let mut messages = String::new();
    for code in [
        "yield 1",
        "yield from [1]",
        "class C:\n    x = yield 1",
        "def f():\n    class C:\n        x = yield from [1]",
        "def f(x=(yield)):\n    pass",
        "def f():\n    return [(yield x) for x in [1]]",
        "def f():\n    return [(yield from x) for x in [1]]",
        "def f():\n    return {(yield x) for x in [1]}",
        "def f():\n    return {x: (yield x) for x in [1]}",
        "def f():\n    return ((yield x) for x in [1])",
        "def f():\n    return [x for x in [1] if (yield x)]",
        "def f():\n    return [y for x in [1] for y in (yield)]",
        "async def f():\n    yield from x",
        "async def f():\n    yield 1\n    yield from x",
    ] {
        let err = get_parse_err(code);
        assert_eq!(err.exc_type(), ExcType::SyntaxError, "{code}");
        writeln!(messages, "{}", err.message().unwrap()).unwrap();
    }
    assert_snapshot!(messages, @"
    'yield' outside function
    'yield from' outside function
    'yield' outside function
    'yield from' outside function
    'yield' outside function
    'yield' inside list comprehension
    'yield' inside list comprehension
    'yield' inside set comprehension
    'yield' inside dict comprehension
    'yield' inside generator expression
    'yield' inside list comprehension
    'yield' inside list comprehension
    'yield from' inside async function
    'yield from' inside async function
    ");
}

/// `return` outside a function is rejected like CPython, including in a class body
/// or a nested block while the function still accepts its own `return`.
#[test]
fn misplaced_return_returns_syntax_error() {
    let mut messages = String::new();
    for code in [
        "return",
        "return 1",
        "x = 1\nreturn x",
        "if True:\n    return 1",
        "class C:\n    return 1",
        "class C:\n    if True:\n        return 1",
        "class C:\n    for x in []:\n        return 1",
        "class C:\n    try:\n        return 1\n    except Exception:\n        pass",
        "def f():\n    class C:\n        return 1",
    ] {
        let err = get_parse_err(code);
        assert_eq!(err.exc_type(), ExcType::SyntaxError, "{code}");
        writeln!(messages, "{}", err.message().unwrap()).unwrap();
    }
    assert_snapshot!(messages, @"
    'return' outside function
    'return' outside function
    'return' outside function
    'return' outside function
    'return' outside function
    'return' outside function
    'return' outside function
    'return' outside function
    'return' outside function
    ");
}

/// `return` inside a function, including a nested block, remains valid.
#[test]
fn return_in_function_compiles() {
    for code in [
        "def f():\n    return",
        "def f():\n    return 1",
        "def f():\n    if True:\n        return 1",
        "def f():\n    def g():\n        return 1\n    return g()",
    ] {
        MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    }
}

/// Yields CPython accepts: a comprehension's first iterable and a lambda body.
#[test]
fn yield_in_enclosing_scopes_compiles() {
    for code in [
        "def f():\n    return [x for x in (yield)]",
        "lambda: (yield)",
        "def f():\n    return [lambda: (yield x) for x in [1]]",
    ] {
        MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    }
}

#[test]
fn async_generators_return_not_implemented_error() {
    let err = get_parse_err("async def f():\n    yield 1");
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    assert_snapshot!(err.message().unwrap(), @"The monty syntax parser does not yet support async generator functions");
}

#[test]
fn async_generator_expression_body_is_rejected() {
    insta::allow_duplicates! {
        for code in [
            "async def f():\n    return (await g(x) for x in [1])",
            "async def f():\n    return (f'{x:{await width()}}' for x in [1])",
            "async def f():\n    return ([await g(x) for x in [1]] for _ in [0])",
        ] {
            let err = get_parse_err(code);
            assert_eq!(err.exc_type(), ExcType::NotImplementedError);
            assert_snapshot!(err.message().unwrap(), @"The monty syntax parser does not yet support async generator expressions");
        }
    }
}

#[test]
fn python_315_syntax_outside_the_subset_is_rejected() {
    insta::allow_duplicates! {
        for code in ["[*x for x in []]", "{*x for x in []}", "{**x for x in []}", "(*x for x in [])"] {
            let err = get_parse_err(code);
            assert_eq!(err.exc_type(), ExcType::NotImplementedError);
            assert_snapshot!(err.message().unwrap(), @"The monty syntax parser does not yet support unpacking in comprehensions");
        }
    }
}

#[test]
fn lazy_import_scope_errors() {
    for (code, message) in [
        (
            "def f():\n    lazy import sys",
            "lazy import not allowed inside functions",
        ),
        (
            "class C:\n    lazy import sys",
            "lazy import not allowed inside classes",
        ),
        (
            "try:\n    lazy import sys\nexcept:\n    pass",
            "lazy import not allowed inside try/except blocks",
        ),
        (
            "try:\n    pass\nfinally:\n    lazy from sys import version",
            "lazy from ... import not allowed inside try/except blocks",
        ),
        ("lazy from sys import *", "lazy from ... import * is not allowed"),
        (
            "lazy from __future__ import annotations",
            "lazy from __future__ import is not allowed",
        ),
    ] {
        let err = get_parse_err(code);
        assert_eq!(err.exc_type(), ExcType::SyntaxError);
        assert_eq!(err.message(), Some(message));
    }
}

#[test]
fn comprehension_walrus_checks() {
    let rebind = get_parse_err("((x := 1) for x in [0])");
    assert_eq!(rebind.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(rebind.message().unwrap(), @"assignment expression cannot rebind comprehension iteration variable 'x'");

    let in_iterable = get_parse_err("(x for x in (lambda: (items := [1]))())");
    assert_eq!(in_iterable.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(in_iterable.message().unwrap(), @"assignment expression cannot be used in a comprehension iterable expression");
}

#[test]
fn repeated_class_keyword_returns_syntax_error() {
    // CPython reports the repeat before considering the metaclass.
    let err = get_parse_err("class C(metaclass=type, metaclass=type):\n    pass");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"keyword argument repeated: metaclass");
}

#[test]
fn missing_nonlocal_binding_in_nested_function_returns_syntax_error() {
    let err =
        get_parse_err("def outer():\n    def inner():\n        nonlocal absent\n        absent += 1\n    inner()");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"no binding for nonlocal 'absent' found");
}

#[test]
fn default_assignment_before_global_declaration_returns_syntax_error() {
    let err = get_parse_err(
        "def outer():\n    def inner(value=(bound := 0)):\n        return value\n    global bound\nouter()",
    );
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"name 'bound' is assigned to before global declaration");
}

#[test]
fn default_assignment_before_nonlocal_declaration_returns_syntax_error() {
    let err = get_parse_err(
        "def outer():\n    bound = 10\n    def middle():\n        def inner(value=(bound := 0)):\n            return value\n        nonlocal bound\n    middle()\nouter()",
    );
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"name 'bound' is assigned to before nonlocal declaration");
}

#[test]
fn simple_classes_compile_successfully() {
    // Simple classes are supported; only the advanced forms below are rejected.
    let result = MontyRun::new(
        "class Foo:\n    def m(self):\n        return 1".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    assert!(result.is_ok(), "a simple class should compile");
}

#[test]
fn class_inheritance_compiles_successfully() {
    let result = MontyRun::new(
        "class Foo(Bar): pass".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    assert!(result.is_ok(), "a class with base classes should compile");
}

#[test]
fn class_var_walrus_returns_not_implemented_error() {
    // A walrus target in a class-variable value binds in the class body, so
    // CPython makes it a class member; Monty's namespace assembly would
    // silently drop it, so the syntax is rejected.
    let err = get_parse_err("class Foo:\n    x = (y := 5)");
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    assert_snapshot!(
        err.message().unwrap(),
        @"The monty syntax parser does not yet support assignment expressions (`:=`) in class bodies"
    );
}

#[test]
fn method_default_walrus_returns_not_implemented_error() {
    // Method parameter defaults also evaluate in the class-body scope.
    let err = get_parse_err("class Foo:\n    def m(self, a=(z := 7)):\n        return a");
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    assert_snapshot!(
        err.message().unwrap(),
        @"The monty syntax parser does not yet support assignment expressions (`:=`) in class bodies"
    );
}

#[test]
fn nested_class_header_walrus_returns_not_implemented_error() {
    // A nested class's decorators, bases, and keyword arguments evaluate in the
    // outer class-body scope, so a walrus there would bind an outer class member.
    for code in [
        "class Outer:\n    class Inner((b := Base)):\n        pass",
        "class Outer:\n    class Inner(Base, tag=(k := 1)):\n        pass",
        "class Outer:\n    @(d := deco)\n    class Inner:\n        pass",
    ] {
        let err = get_parse_err(code);
        assert_eq!(err.exc_type(), ExcType::NotImplementedError, "{code}");
        assert_eq!(
            err.message(),
            Some("The monty syntax parser does not yet support assignment expressions (`:=`) in class bodies"),
            "{code}"
        );
    }

    // A walrus inside the nested class's own method body binds in that method's
    // local scope and remains allowed.
    let ok = MontyRun::new(
        "class Outer:\n    class Inner:\n        def m(self):\n            return (w := 42)".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    assert!(ok.is_ok(), "walrus inside nested class method body should compile");
}

#[test]
fn non_literal_class_var_compiles_successfully() {
    // The class body now has a real scope, so class variables may be arbitrary
    // expressions (including ones referencing earlier class variables).
    let result = MontyRun::new(
        "class Foo:\n    a = 1\n    b = a + 1\n    c = [a, b]".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    assert!(result.is_ok(), "non-literal class variables should compile");
}

#[test]
fn class_member_shadowing_captured_var_returns_not_implemented_error() {
    // Same-name collision: an enclosing local and a class member share a name,
    // and a method or nested class captures the enclosing one. Monty cannot
    // represent both a class-dict entry and a closure cell under one name
    // (see limitations/classes.md).
    let err = get_parse_err(
        "def outer():\n    x = 1\n    class C:\n        x = 2\n        def m(self):\n            return x\n    return C",
    );
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    assert_snapshot!(
        err.message().unwrap(),
        @"The monty syntax parser does not yet support class member 'x' that shadows a captured variable of the same name from an enclosing scope"
    );

    for code in [
        "def outer():\n    x = 1\n    class Outer:\n        x = 2\n        class Inner:\n            y = x\n    return Outer",
        "def outer():\n    x = 1\n    class Outer:\n        x = 2\n        class Inner:\n            def m(self):\n                return x\n    return Outer",
    ] {
        let err = get_parse_err(code);
        assert_eq!(err.exc_type(), ExcType::NotImplementedError, "{code}");
        assert_eq!(
            err.message(),
            Some(
                "The monty syntax parser does not yet support class member 'x' that shadows a captured variable of the same name from an enclosing scope"
            ),
            "{code}"
        );
    }
}

#[test]
fn unknown_imports_compile_successfully_error_deferred_to_runtime() {
    // Unknown modules (not sys, typing, os, etc.) compile successfully.
    // The ModuleNotFoundError is deferred to runtime, allowing TYPE_CHECKING
    // imports to work without causing compile-time errors.
    let result = MontyRun::new("import foobar".to_owned(), "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok(), "unknown import should compile successfully");
}

#[test]
fn explicit_class_annotations_override_deferred_annotations() {
    let mut runner = MontyRun::new(
        "class C:\n    __annotations__ = {'a': 'b'}\n    x: int\nC.__annotations__".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    assert_eq!(
        runner.run_no_limits(vec![]).unwrap(),
        MontyObject::dict([(MontyObject::string("a"), MontyObject::string("b"))]),
    );
}

#[test]
fn class_binding_annotations_without_annotated_names_compiles() {
    // With nothing to store, the body's own binding stands rather than being
    // overwritten by a synthesized empty dict — CPython accepts both of these,
    // so rejecting them would fail class bodies that are perfectly valid.
    for body in [
        "__annotations__ = {'a': 'b'}",
        "def __annotations__(self):\n        return 1",
    ] {
        let code = format!("class C:\n    {body}\n");
        let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
        assert!(result.is_ok(), "`{body}` should compile");
    }
}

#[test]
fn supported_future_imports_compile_successfully() {
    // `__future__` imports are compiler directives, not real imports. All but
    // `annotations` became mandatory in Python 3.7 or earlier and so are inert
    // in CPython too; `annotations` is a no-op because Monty already stringizes
    // annotations. Rejecting any of them would break otherwise-valid code.
    for feature in ["division", "print_function", "generator_stop", "annotations"] {
        let code = format!("from __future__ import {feature}\nx = 1");
        let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
        assert!(result.is_ok(), "`{feature}` should compile as a no-op");
    }
}

#[test]
fn unsupported_future_import_returns_not_implemented_error() {
    // `barry_as_FLUFL` (PEP 401) is one of only two `__future__` features still
    // meaningful in Python 3, and Monty does not implement it — it makes `<>`
    // the inequality operator and `!=` a SyntaxError. Rejected rather than
    // ignored, so the import cannot quietly fail to do what it says. CPython
    // accepts it, so this is a deliberate divergence.
    let err = get_parse_err("from __future__ import barry_as_FLUFL");
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    assert_snapshot!(
        err.message().unwrap(),
        @"The monty syntax parser does not yet support the 'barry_as_FLUFL' future feature"
    );
}

#[test]
fn aliased_future_import_returns_not_implemented_error() {
    // The no-op binds nothing, so accepting an alias would leave the name
    // undefined and surface as a `NameError` far from the import. CPython binds
    // a `__future__._Feature` object, so this is a deliberate divergence.
    let err = get_parse_err("from __future__ import annotations as ann");
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    assert_snapshot!(
        err.message().unwrap(),
        @"The monty syntax parser does not yet support aliasing a `__future__` feature"
    );
}

#[test]
fn undefined_future_import_returns_syntax_error() {
    // A name that is not a `__future__` feature at all, matching CPython's
    // message. See `test_cases/import__future_unknown_feature.py` for the
    // dual-run traceback test.
    let err = get_parse_err("from __future__ import teleportation");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"future feature teleportation is not defined");
}

#[test]
fn async_with_statement_returns_not_implemented_error() {
    // Plain `with` is supported (see `test_cases/with__all.py`); only `async with`
    // is still rejected at parse time.
    let result = MontyRun::new(
        "async def f():\n    async with open('f') as g: pass\n".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    let err = result.expect_err("expected parse error");
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
}

#[test]
fn error_display_format() {
    // Verify the Display format matches Python's exception output with traceback
    let err = get_parse_err("type Alias = int");
    assert_snapshot!(err, @r#"
    Traceback (most recent call last):
      File "test.py", line 1, in <module>
        type Alias = int
        ~~~~~~~~~~~~~~~~
    NotImplementedError: The monty syntax parser does not yet support type aliases
    "#);
}

/// Tests that syntax errors return `SyntaxError` exceptions.

#[test]
fn invalid_fstring_format_spec_returns_syntax_error() {
    let err = get_parse_err("f'{1:10xyz}'");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Invalid format specifier '10xyz'");
}

#[test]
fn invalid_fstring_format_spec_str_returns_syntax_error() {
    let err = get_parse_err("f'{\"hello\":abc}'");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Invalid format specifier 'abc'");
}

#[test]
fn format_spec_width_overflow_returns_syntax_error() {
    // 22 nines overflows usize; verify the parser surfaces this rather than
    // silently clamping to 0.
    let result = MontyRun::new(
        "f'{42:9999999999999999999999d}'".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    let exc = result.expect_err("expected parse error");
    assert_eq!(exc.exc_type(), ExcType::SyntaxError);
    assert!(
        exc.message().is_some_and(|m| m.contains("overflows usize")),
        "message should mention overflow, got: {exc}"
    );
}

#[test]
fn syntax_error_display_format() {
    let err = get_parse_err("f'{1:10xyz}'");
    assert_snapshot!(err, @r#"
    Traceback (most recent call last):
      File "test.py", line 1
        f'{1:10xyz}'
             ~~~~~
    SyntaxError: Invalid format specifier '10xyz'
    "#);
}

#[test]
fn deeply_nested_tuples_exceed_limit() {
    // Build nested tuple like ((((x,),),),) with depth > 200
    let mut code = "x".to_string();
    for _ in 0..250 {
        code = format!("({code},)");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn nested_tuples_within_limit_succeed() {
    // Build nested tuple with depth = 20, which is well under the 200 limit.
    // We use a small value because the ruff parser uses significant stack
    // space per nesting level in debug builds.
    let mut code = "x".to_string();
    for _ in 0..20 {
        code = format!("({code},)");
    }
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok(), "nesting within limit should succeed");
}

#[test]
fn deeply_nested_unpack_assignment_exceeds_limit() {
    // Build nested unpack assignment like ((((x,),),),) = value with depth > 200
    let mut target = "x".to_string();
    for _ in 0..250 {
        target = format!("({target},)");
    }
    let err = get_parse_err(format!("{target} = (1,)"));
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_lists_exceed_limit() {
    // Build nested list like [[[[[x]]]]]
    let mut code = "x".to_string();
    for _ in 0..250 {
        code = format!("[{code}]");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_dicts_exceed_limit() {
    // Build nested dict like {'a': {'a': {'a': ...}}}
    let mut code = "1".to_string();
    for _ in 0..250 {
        code = format!("{{'a': {code}}}");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_function_calls_exceed_limit() {
    // Build nested calls like f(f(f(f(x))))
    let mut code = "x".to_string();
    for _ in 0..250 {
        code = format!("f({code})");
    }
    let err = get_parse_err(format!("def f(x): return x\n{code}"));
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_binary_ops_exceed_limit() {
    // Build nested binary ops like ((((x + 1) + 1) + 1) + 1)
    let mut code = "x".to_string();
    for _ in 0..250 {
        code = format!("({code} + 1)");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_ternary_if_exceed_limit() {
    // Build nested ternary like (1 if (1 if (1 if ... else 0) else 0) else 0)
    let mut code = "x".to_string();
    for _ in 0..250 {
        code = format!("(1 if {code} else 0)");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_subscripts_exceed_limit() {
    // Build nested subscripts like a[b[c[d[...]]]]
    let mut code = "0".to_string();
    for _ in 0..250 {
        code = format!("a[{code}]");
    }
    let err = get_parse_err(format!("a = [1]\n{code}"));
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_list_comprehension_exceed_limit() {
    // Build nested list comprehension like [x for x in [y for y in [...]]]
    let mut code = "[1]".to_string();
    for _ in 0..250 {
        code = format!("[x for x in {code}]");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_if_statements_exceed_limit() {
    // Build nested if statements
    let mut code = "x = 1\n".to_string();
    for i in 0..250 {
        let indent = "    ".repeat(i);
        writeln!(code, "{indent}if 1:").unwrap();
    }
    write!(code, "{}pass", "    ".repeat(250)).unwrap();
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_while_loops_exceed_limit() {
    // Build nested while loops
    let mut code = String::new();
    for i in 0..250 {
        let indent = "    ".repeat(i);
        writeln!(code, "{indent}while True:").unwrap();
    }
    write!(code, "{}break", "    ".repeat(250)).unwrap();
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

/// A loop's `else` suite is outside that loop for `break` and `continue`.
#[test]
fn control_flow_in_loop_else_requires_an_enclosing_loop() {
    for (code, expected) in [
        ("for x in []:\n    pass\nelse:\n    break", "'break' outside loop"),
        (
            "while False:\n    pass\nelse:\n    continue",
            "'continue' not properly in loop",
        ),
    ] {
        let err = get_parse_err(code);
        assert_eq!(err.exc_type(), ExcType::SyntaxError);
        assert_eq!(err.message().unwrap(), expected);
    }
}

#[test]
fn deeply_nested_for_loops_exceed_limit() {
    // Build nested for loops
    let mut code = String::new();
    for i in 0..250 {
        let indent = "    ".repeat(i);
        writeln!(code, "{indent}for x in [1]:").unwrap();
    }
    write!(code, "{}pass", "    ".repeat(250)).unwrap();
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_try_except_exceed_limit() {
    // Build nested try/except blocks
    let mut code = String::new();
    for i in 0..250 {
        let indent = "    ".repeat(i);
        writeln!(code, "{indent}try:").unwrap();
    }
    writeln!(code, "{}pass", "    ".repeat(250)).unwrap();
    for i in (0..250).rev() {
        let indent = "    ".repeat(i);
        writeln!(code, "{indent}except: pass").unwrap();
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_function_defs_exceed_limit() {
    // Build nested function definitions
    let mut code = String::new();
    for i in 0..250 {
        let indent = "    ".repeat(i);
        writeln!(code, "{indent}def f():").unwrap();
    }
    write!(code, "{}pass", "    ".repeat(250)).unwrap();
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_attribute_access_exceed_limit() {
    // Build chained attribute access like a.b.c.d.e...
    let mut code = "a".to_string();
    for _ in 0..250 {
        code.push_str(".x");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_lambdas_exceed_limit() {
    // Build nested lambdas like (lambda: (lambda: (lambda: ... x)))
    let mut code = "x".to_string();
    for _ in 0..250 {
        code = format!("(lambda: {code})");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_unary_not_exceed_limit() {
    // Build nested not operators like not (not (not ... True))
    let mut code = "True".to_string();
    for _ in 0..250 {
        code = format!("not ({code})");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_unary_minus_exceed_limit() {
    // Build nested unary minus like -(-(-... 1))
    let mut code = "1".to_string();
    for _ in 0..250 {
        code = format!("-({code})");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_walrus_operator_exceed_limit() {
    // Build nested walrus operators like (a := (b := (c := ... 1)))
    let mut code = "1".to_string();
    for i in 0..250 {
        code = format!("(x{i} := {code})");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_await_exceed_limit() {
    // Build nested await like await (await (await ... x))
    // We need this in an async function context
    let mut code = "x".to_string();
    for _ in 0..250 {
        code = format!("await ({code})");
    }
    let err = get_parse_err(format!("async def f():\n    {code}"));
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_boolean_and_exceed_limit() {
    // Build nested boolean and like (True and (True and (True and ...)))
    let mut code = "True".to_string();
    for _ in 0..250 {
        code = format!("(True and {code})");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_boolean_or_exceed_limit() {
    // Build nested boolean or like (False or (False or (False or ...)))
    let mut code = "True".to_string();
    for _ in 0..250 {
        code = format!("(False or {code})");
    }
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn delete_debug_is_a_syntax_error() {
    allow_duplicates! {
        for source in ["del __debug__", "del obj.__debug__"] {
            let err = get_parse_err(source);
            assert_eq!(err.exc_type(), ExcType::SyntaxError);
            assert_snapshot!(err.message().unwrap(), @"cannot delete __debug__");
        }
    }
}

#[test]
fn invalid_delete_targets_return_syntax_error() {
    allow_duplicates! {
        for source in ["del *x", "del 1", "del f()"] {
            let err = get_parse_err(source);
            assert_eq!(err.exc_type(), ExcType::SyntaxError);
            assert_snapshot!(err.message().unwrap(), @"Invalid delete target");
        }
    }
}

#[test]
fn duplicate_parameter_returns_syntax_error() {
    // https://github.com/pydantic/monty/issues/377
    //
    // Ruff's parser accepts `def f(x, x)` though CPython rejects it at compile time.
    // Without an explicit check, `Prepare::new_function` would size the frame from
    // the unique-name count (HashMap::len) while resolving the duplicate to a
    // positional NamespaceId that points past the allocated stack region, panicking
    // `load_local` at call time.
    for code in [
        "def f(x, x): return x\nf(1, 2)",
        "def f(*, x, x): return x",
        "def f(x, *, x=1): return x",
        "f = lambda x, x: x",
    ] {
        let exc = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default())
            .expect_err("expected compile error");
        assert_eq!(exc.exc_type(), ExcType::SyntaxError, "{code}");
        assert_eq!(
            exc.message(),
            Some("duplicate parameter 'x' in function definition"),
            "{code}"
        );
    }
}

#[test]
fn long_source_line_does_not_overflow_column() {
    // https://github.com/pydantic/monty/issues/341
    //
    // (code locations was previously limited to u16 values for line / col)
    let code = format!("x = \"{}\"\nassert len(x) == 65530", "a".repeat(65530));
    let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default())
        .expect("long line should parse without panicking");
    let result = run.run_no_limits(vec![]);
    assert!(result.is_ok(), "long line should run: {result:?}");
}

// === Parse error messages must not leak ruff_python_ast Debug formatting ===
//
// These snapshot the full error message for each trigger so any future
// regression that reintroduces Debug formatting of AST nodes (struct
// names, `node_index`, `range`, `ctx: Store`, etc.) fails the snapshot
// diff loudly.

#[test]
fn starred_name_target_has_clean_message() {
    // `*a = [1, 2]`: Ruff parses the LHS as a bare starred target, which
    // Monty rejects with CPython's message.
    let result = MontyRun::new("*a = [1, 2]".to_owned(), "test.py", vec![], CompileOptions::default());
    let exc = result.expect_err("expected parse error");
    assert_eq!(exc.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(exc.message().expect("has message"), @"starred assignment target must be in a list or tuple");
}

#[test]
fn starred_attribute_target_has_clean_message() {
    // `*x.y = 1`: starred target wrapping an attribute. Same rejection
    // path, different inner node shape.
    let result = MontyRun::new("*x.y = 1".to_owned(), "test.py", vec![], CompileOptions::default());
    let exc = result.expect_err("expected parse error");
    assert_eq!(exc.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(exc.message().expect("has message"), @"starred assignment target must be in a list or tuple");
}

#[test]
fn starred_subscript_target_has_clean_message() {
    // `*x[0] = 1`: starred target wrapping a subscript.
    let result = MontyRun::new("*x[0] = 1".to_owned(), "test.py", vec![], CompileOptions::default());
    let exc = result.expect_err("expected parse error");
    assert_eq!(exc.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(exc.message().expect("has message"), @"starred assignment target must be in a list or tuple");
}

/// A bare `*a` is rejected as the root target of `for`, `with ... as` and a
/// comprehension, just like in a plain assignment; it stays valid inside a tuple.
#[test]
fn starred_root_targets_are_rejected() {
    for code in [
        "for *a in [[1, 2]]:\n    pass",
        "with cm as *a:\n    pass",
        "[a for *a in [[1, 2]]]",
    ] {
        let result = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default());
        let exc = result.expect_err("expected parse error");
        assert_eq!(exc.exc_type(), ExcType::SyntaxError, "{code}");
        assert_eq!(
            exc.message().expect("has message"),
            "starred assignment target must be in a list or tuple",
            "{code}"
        );
    }
    let ok = MontyRun::new(
        "for *a, in [[1, 2]]:\n    pass".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    ok.expect("starred target inside a tuple is valid");
}

#[test]
fn comprehension_attribute_target_is_rejected() {
    // `[i for x.y in [1]]`: CPython allows an attribute as a comprehension
    // target; Monty's comp vars are operand-stack slots, so it does not.
    let result = MontyRun::new(
        "[i for x.y in [1]]".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    let exc = result.expect_err("expected parse error");
    assert_eq!(exc.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(
        exc.message().expect("has message"),
        @"comprehension target must be a name, not an attribute"
    );
}

#[test]
fn comprehension_subscript_target_is_rejected() {
    // The subscript form of the same restriction.
    let result = MontyRun::new(
        "[i for x[0] in [1]]".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    );
    let exc = result.expect_err("expected parse error");
    assert_eq!(exc.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(
        exc.message().expect("has message"),
        @"comprehension target must be a name, not a subscript"
    );
}

#[test]
fn many_elif_clauses_exceed_limit() {
    // A long flat chain of `elif` clauses folds into a deeply right-nested
    // `Node::If` tree that the prepare and compile phases walk recursively.
    // Each clause is counted against the parser's nesting-depth budget so the
    // result is a SyntaxError rather than a native stack overflow downstream.
    let mut code = "if 0:\n    pass\n".to_owned();
    for _ in 0..400 {
        code.push_str("elif 0:\n    pass\n");
    }
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected parse error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(
        err.message(),
        Some("Source is too deeply nested"),
        "error message should match the parser depth-limit message, got: {:?}",
        err.message()
    );
}

#[test]
fn moderate_elif_chain_within_limit() {
    let mut code = "if 0:\n    pass\n".to_owned();
    for _ in 0..20 {
        code.push_str("elif 0:\n    pass\n");
    }
    code.push_str("else:\n    pass\n");
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok(), "moderate elif chain should succeed: {result:?}");
}

#[test]
fn many_with_items_exceed_limit() {
    // A single syntactically-flat `with` statement with many items lowers to
    // nested `Node::With` values. The synthetic nesting must consume the same
    // parser depth budget as explicit nesting so we fail with SyntaxError
    // instead of overflowing the host stack in prepare/compile.
    let mut code = "with 0".to_owned();
    for _ in 0..400 {
        code.push_str(", 0");
    }
    code.push_str(":\n    pass\n");
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected parse error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(
        err.message(),
        Some("Source is too deeply nested"),
        "error message should match the parser depth-limit message, got: {:?}",
        err.message()
    );
}

#[test]
fn moderate_with_items_within_limit() {
    let mut code = "with 0".to_owned();
    for _ in 0..20 {
        code.push_str(", 0");
    }
    code.push_str(":\n    pass\n");
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok(), "moderate with-item chain should succeed: {result:?}");
}

#[test]
fn many_bool_op_operands_exceed_limit() {
    // A long chain of `and`/`or` operands folds into a deeply right-nested
    // `Expr::Op` tree. Each fold step is counted against the parser's
    // nesting-depth budget.
    let mut code = "x = 1".to_owned();
    for _ in 0..400 {
        code.push_str(" and 1");
    }
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected parse error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
}

#[test]
fn moderate_bool_op_chain_within_limit() {
    let mut code = "1".to_owned();
    for _ in 0..20 {
        code.push_str(" and 1");
    }
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok(), "moderate bool-op chain should succeed: {result:?}");
}

/// A flat-looking expression ruff parses without recursing, so only an explicit
/// depth check stops a later recursive walk overflowing the host stack.
fn deep_attribute_chain() -> String {
    let mut chain = "a".to_owned();
    for _ in 0..2_000 {
        chain.push_str(".x");
    }
    chain
}

#[test]
fn deeply_nested_class_annotation_exceeds_limit() {
    // Stringized, never parsed, so `parse_expression`'s budget never sees it.
    let code = format!("class C:\n    y: {}\n", deep_attribute_chain());
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_class_var_value_exceeds_limit() {
    // The class-scope walrus search walks the value before it is parsed.
    let code = format!("class C:\n    y = {}\n", deep_attribute_chain());
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn deeply_nested_method_default_exceeds_limit() {
    // Parameter defaults go through the same pre-parse walrus search.
    let code = format!("class C:\n    def m(self, x={}): pass\n", deep_attribute_chain());
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"Source is too deeply nested");
}

#[test]
fn moderate_class_annotation_within_limit() {
    // The new checks must not reject annotations of ordinary depth.
    let code = "class C:\n    y: dict[str, list[int]]\n    z: a.b.c = 1\n\
                assert C.__annotations__ == {'y': 'dict[str, list[int]]', 'z': 'a.b.c'}\n";
    let result = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok(), "ordinary class annotations should compile: {result:?}");
}

#[test]
fn function_with_oversized_jump_offset_returns_syntax_error() {
    let mut code = "def f(x):\n    if x:\n".to_owned();
    for i in 0..20_000 {
        writeln!(code, "        a{i} = 1").unwrap();
    }
    code.push_str("    return 0\n");
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected compile error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(err.message(), Some("function too large: jump offset exceeds i16 range"));
}

#[test]
fn module_with_too_many_names_returns_syntax_error() {
    // 70 000 distinct top-level names is enough to overflow u16 even after
    // any future small per-module reservations.
    let mut code = String::with_capacity(700_000);
    for i in 0..70_000 {
        writeln!(code, "a{i} = 1").unwrap();
    }
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected compile error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(
        err.message(),
        Some("too many distinct names in scope; maximum is 65536 per scope"),
    );
}

#[test]
fn module_with_too_many_interned_strings_returns_syntax_error() {
    // 66 000 distinct attribute references push the executor-local interner
    // beyond the bytecode format's `u16` ID range.
    let mut code = "x = None\n".to_owned();
    for i in 0..66_000 {
        writeln!(code, "x.a{i}").unwrap();
    }
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected compile error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(
        err.message(),
        Some("module has too many distinct names; the bytecode format supports up to 65536 interned strings"),
    );
}

#[test]
fn dotted_import_with_too_many_components_returns_syntax_error() {
    // each component interns the path through it, so the chain is capped
    let code = format!("import a{}", ".a".repeat(32));
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected compile error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(err.message(), Some("dotted import has more than 32 components"));
    let code = format!("from a{} import b", ".a".repeat(31));
    MontyRun::new(code, "test.py", vec![], CompileOptions::default()).expect("32 components compile");
}

#[test]
fn oversized_tuple_literal_returns_syntax_error() {
    let mut code = "x = (".to_owned();
    for _ in 0..70_000 {
        code.push_str("1, ");
    }
    code.push_str(")\n");
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected compile error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(
        err.message(),
        Some("function too large: required stack exceeds u16::MAX")
    );
}

#[test]
fn oversized_unpacking_call_returns_syntax_error() {
    let mut code = "def f(*args): return 0\nxs = ()\nf(".to_owned();
    for _ in 0..70_000 {
        code.push_str("1, ");
    }
    code.push_str("*xs)\n");
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected compile error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(
        err.message(),
        Some("function too large: required stack exceeds u16::MAX")
    );
}

#[test]
fn function_with_too_many_defaults_returns_syntax_error() {
    let mut code = "def f(".to_owned();
    for i in 0..256 {
        if i > 0 {
            code.push_str(", ");
        }
        write!(code, "a{i}=0").unwrap();
    }
    code.push_str("): pass\n");
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected compile error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(err.message(), Some("more than 255 default parameter values (256)"));
}

#[test]
fn function_with_too_many_closure_variables_returns_syntax_error() {
    // Each `xN` reference in `inner` captures the enclosing local as a free
    // variable, so 256 distinct references push `MakeClosure`'s cell-count
    // operand past `u8`. Flat per-statement references avoid hitting the
    // parser's nested-parens depth limit before the closure-count limit.
    let mut code = "def outer():\n".to_owned();
    for i in 0..256 {
        writeln!(code, "    x{i} = 0").unwrap();
    }
    code.push_str("    def inner():\n");
    for i in 0..256 {
        writeln!(code, "        _ = x{i}").unwrap();
    }
    let result = MontyRun::new(code, "test.py", vec![], CompileOptions::default());
    let err = result.expect_err("expected compile error");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(err.message(), Some("more than 255 closure variables (256)"));
}

#[test]
fn await_in_sync_function_raises_syntax_error() {
    let err = get_parse_err("def f():\n    await g()");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"'await' outside async function");
}

#[test]
fn await_in_lambda_raises_syntax_error() {
    let err = get_parse_err("f = lambda: await g()");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"'await' outside async function");
}

#[test]
fn await_in_sync_nested_function_inside_async_raises_syntax_error() {
    let code = "\
async def outer():
    def inner():
        return await g()
    return inner()";
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"'await' outside async function");
}

#[test]
fn await_in_sync_comprehension_inside_sync_function_raises_syntax_error() {
    let code = "\
def f():
    return [await g() for _ in [1]]";
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"'await' outside async function");
}

#[test]
fn await_in_class_body_raises_syntax_error() {
    let err = get_parse_err("class C:\n    x = await g()");
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"'await' outside function");
}

#[test]
fn await_in_class_body_inside_async_function_raises_syntax_error() {
    let code = "\
async def f():
    class C:
        x = await g()";
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"'await' outside function");
}

#[test]
fn await_in_sync_method_raises_syntax_error() {
    let code = "\
class C:
    def method(self):
        await g()";
    let err = get_parse_err(code);
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_snapshot!(err.message().unwrap(), @"'await' outside async function");
}

#[test]
fn await_in_async_method_compiles_successfully() {
    let code = "\
class C:
    async def method(self):
        return await g()";
    let result = MontyRun::new(code.to_string(), "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok());
}

#[test]
fn await_in_async_function_compiles_successfully() {
    let code = "\
async def f():
    return await g()";
    let result = MontyRun::new(code.to_string(), "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok());
}

#[test]
fn await_at_script_top_level_compiles_successfully() {
    let code = "x = await g()";
    let result = MontyRun::new(code.to_string(), "test.py", vec![], CompileOptions::default());
    assert!(result.is_ok());
}
