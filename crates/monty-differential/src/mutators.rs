//! Mutators: each changes a parsed program in place and reports whether it changed anything.
//!
//! A mutant need not keep the meaning of its parent, since the fuzzer only requires that Monty
//! and CPython agree on what the mutant does. Replacements are written as source and parsed, so
//! a mutator never builds a syntax node by hand.

use std::mem;

use fastrand::Rng;
use ruff_python_ast::{BoolOp, CmpOp, Expr, Operator, Stmt, Suite, UnaryOp, name::Name};

use crate::syntax::{for_each_body, for_each_expr, is_value, parse, parse_expr, write, write_expr};

/// What a mutator works with besides the program.
pub struct Context<'a> {
    pub rng: &'a mut Rng,
    pub donors: &'a Donors,
    /// Whether the program uses NumPy, so that arrays are among the values to try.
    pub numpy: bool,
}

/// Fragments of the seed corpus that mutators splice into other programs.
#[derive(Default)]
pub struct Donors {
    stmts: Vec<Stmt>,
    exprs: Vec<Expr>,
    attrs: Vec<Name>,
    keywords: Vec<String>,
}

impl Donors {
    /// Samples up to `limit` fragments of each kind from a program.
    pub fn add(&mut self, body: &[Stmt], rng: &mut Rng, limit: usize) {
        let mut body: Suite = body.iter().cloned().collect();
        let (mut stmts, mut exprs, mut attrs, mut keywords) = (vec![], vec![], vec![], vec![]);
        for_each_body(&mut body, &mut |block| {
            stmts.extend(block.iter().filter(|stmt| is_simple(stmt)).cloned());
        });
        for_each_expr(&mut body, &mut |expr| {
            match expr {
                Expr::Attribute(attribute) => attrs.push(attribute.attr.id.clone()),
                Expr::Call(call) => {
                    let named = call
                        .arguments
                        .keywords
                        .iter()
                        .filter_map(|keyword| keyword.arg.as_ref());
                    keywords.extend(named.map(|name| name.as_str().to_owned()));
                }
                _ => {}
            }
            if is_value(expr) {
                exprs.push(expr.clone());
            }
            true
        });
        self.stmts.extend(sample(stmts, rng, limit));
        self.exprs.extend(sample(exprs, rng, limit));
        self.attrs.extend(sample(attrs, rng, limit));
        self.keywords.extend(sample(keywords, rng, limit));
    }
}

fn sample<T>(mut items: Vec<T>, rng: &mut Rng, limit: usize) -> Vec<T> {
    rng.shuffle(&mut items);
    items.truncate(limit);
    items
}

/// Whether a statement can be moved into another program: not a definition or an import.
fn is_simple(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Assign(_)
            | Stmt::AugAssign(_)
            | Stmt::Expr(_)
            | Stmt::Assert(_)
            | Stmt::For(_)
            | Stmt::While(_)
            | Stmt::If(_)
            | Stmt::Try(_)
            | Stmt::With(_)
    )
}

pub type Mutator = fn(&mut Suite, &mut Context) -> bool;

/// Every mutator, by name.
pub const MUTATORS: &[(&str, Mutator)] = &[
    ("swap_operator", swap_operator),
    ("swap_operands", swap_operands),
    ("replace_constant", replace_constant),
    ("confuse_type", confuse_type),
    ("splice_expression", splice_expression),
    ("rename_name", rename_name),
    ("swap_builtin", swap_builtin),
    ("swap_method", swap_method),
    ("probe_attribute", probe_attribute),
    ("mutate_arguments", mutate_arguments),
    ("morph_container", morph_container),
    ("wrap_expression", wrap_expression),
    ("mutate_subscript", mutate_subscript),
    ("edit_statements", edit_statements),
    ("wrap_statement", wrap_statement),
    ("inject_failure", inject_failure),
    ("mutate_assignment", mutate_assignment),
];

/// Values at the edges of each type, and one of every kind of object.
#[rustfmt::skip]
const VALUES: &[&str] = &[
    "None", "True", "False", "0", "1", "-1", "2", "255", "2**63 - 1", "-(2**63)", "2**63", "2**64", "10**30",
    "0.0", "-0.0", "0.5", "1.5", "-2.5", "1e308", "5e-324", "float('nan')", "float('inf')", "float('-inf')",
    "''", "'a'", "'abc'", "'é'", "' x '", "'a,b'", "'%s'", "'{}'", "'\\n'", "b''", "b'x'", "b'\\x00\\xff'",
    "[]", "[1, 2, 3]", "['a', 'b']", "[[1, 2], [3, 4]]", "[None]", "()", "(1,)", "(1, 2)", "{}", "{'a': 1}",
    "{1: 2, 3: 4}", "set()", "{1, 2}", "frozenset({1})", "range(3)", "range(0)", "range(5, 0, -2)", "1j",
    "slice(1, None)", "...", "int", "str", "len", "lambda x: x", "lambda *a, **k: (a, k)",
];
#[rustfmt::skip]
const NUMPY_VALUES: &[&str] = &[
    "np.arange(6)", "np.arange(12).reshape(3, 4)", "np.arange(12).reshape(3, 4).T",
    "np.arange(24).reshape(2, 3, 4)", "np.arange(6)[::-2]", "np.array([1.5, -2.0, 0.0, np.nan, np.inf])",
    "np.array([True, False, True])", "np.array([])", "np.zeros((0, 3))", "np.array(5)",
    "np.array([2**62, -(2**62)])", "np.eye(3)", "np.nan", "np.inf", "np.float64", "np.linspace(0, 1, 5)",
];
#[rustfmt::skip]
const SLICES: &[&str] = &[
    "[::-1]", "[1:]", "[:-1]", "[::2]", "[-1]", "[0]", "[:0]", "[5:1:-2]", "[1:2]", "[-2:]", "[...]", "[None]",
];
/// An attribute to read or a method to call without arguments, after the `.`.
#[rustfmt::skip]
const PROBES: &[&str] = &[
    "copy()", "keys()", "values()", "items()", "upper()", "lower()", "strip()", "split()", "pop()", "sort()",
    "reverse()", "bit_length()", "is_integer()", "hex()", "conjugate()", "isoformat()", "sum()", "mean()", "max()",
    "min()", "tolist()", "ravel()", "flatten()", "T", "shape", "real", "imag", "encode()", "decode()", "title()",
    "casefold()", "as_integer_ratio()", "astype(int)", "astype(float)", "cumsum()", "argmax()", "any()", "all()",
    "squeeze()", "nonzero()", "dtype",
];
/// Constructs to pass an expression through; `$` stands for the expression.
#[rustfmt::skip]
const WRAPPERS: &[&str] = &[
    "(lambda: $)()", "[$ for _fz in range(1)][0]", "($ if True else None)", "($,)[0]", "($ or $)", "($ and $)",
    "str($)", "repr($)", "list($)", "tuple($)", "bool($)", "len($)", "iter($)", "next(iter($))", "-$", "not $",
    "~$", "$ * 2", "$ + $", "[$] * 2", "{$: $}", "(*$,)", "[*$, *$]", "{**$}", "sorted($)", "set($)", "$ == $",
    "type($)", "isinstance($, int)", "int($)", "float($)", "abs($)", "round($)",
];
#[rustfmt::skip]
const FORMATS: &[&str] = &[
    "f'{$}'", "f'{$!r}'", "f'{$!s}'", "f'{$:>10}'", "f'{$:<6}'", "f'{$:^7}'", "f'{$:.3f}'", "f'{$:08.2e}'",
    "f'{$:,}'", "f'{$:x}'", "f'{$:b}'", "f'{$:+d}'", "f'{$:%}'", "f'{$:10.4}'", "f'{$:_}'", "'%s' % $",
    "'%r' % ($,)", "'{}'.format($)",
];
/// Builtins that can stand in for one another.
#[rustfmt::skip]
const BUILTINS: &[&[&str]] = &[
    &["len", "sum", "min", "max", "sorted", "reversed", "list", "tuple", "set", "frozenset", "iter", "any", "all"],
    &["str", "repr", "ascii", "int", "float", "bool", "bytes", "abs", "type", "complex"],
    &["enumerate", "zip", "map", "filter", "range", "dict"],
    &["isinstance", "issubclass", "hasattr", "getattr", "divmod", "pow", "round"],
    &["ValueError", "TypeError", "KeyError", "IndexError", "Exception", "RuntimeError", "ArithmeticError"],
];
#[rustfmt::skip]
const RAISES: &[&str] = &[
    "raise ValueError('boom')", "raise KeyError(1)", "1 / 0", "[][0]", "{}['k']", "int('x')", "assert False",
    "raise TypeError('a', 2)", "raise StopIteration", "None.x", "raise Exception('é\\n')", "undefined_name",
];
/// Blocks to move a statement into; `_fz_hole` stands for the statement.
const BLOCKS: &[&str] = &[
    "for _fz in range(2):\n    _fz_hole",
    "if True:\n    _fz_hole",
    "try:\n    _fz_hole\nfinally:\n    pass",
    "while True:\n    _fz_hole\n    break",
    "def _fz_f():\n    _fz_hole\n_fz_f()",
    "class _FzC:\n    _fz_hole",
    "try:\n    _fz_hole\nexcept (ValueError, TypeError) as _fz_e:\n    print(type(_fz_e).__name__)",
    "for _fz in [1]:\n    _fz_hole\nelse:\n    pass",
    "def _fz_g():\n    _fz_hole\n    yield 1\nlist(_fz_g())",
    "if not []:\n    _fz_hole\nelse:\n    pass",
    "with _fz_cm():\n    _fz_hole",
    "def _fz_h(a=1, *b, c=2, **d):\n    _fz_hole\n_fz_h(1, 2, c=3, e=4)",
];
#[rustfmt::skip]
const BINARY: &[Operator] = &[
    Operator::Add, Operator::Sub, Operator::Mult, Operator::Div, Operator::FloorDiv, Operator::Mod, Operator::Pow,
    Operator::LShift, Operator::RShift, Operator::BitOr, Operator::BitXor, Operator::BitAnd, Operator::MatMult,
];
/// Without `is`: whether two equal ints or strings are one object is an implementation detail.
#[rustfmt::skip]
const COMPARISONS: &[CmpOp] = &[
    CmpOp::Eq, CmpOp::NotEq, CmpOp::Lt, CmpOp::LtE, CmpOp::Gt, CmpOp::GtE, CmpOp::In, CmpOp::NotIn,
];
const UNARY: &[UnaryOp] = &[UnaryOp::UAdd, UnaryOp::USub, UnaryOp::Not, UnaryOp::Invert];

fn pick<T: Copy>(rng: &mut Rng, items: &[T]) -> T {
    items[rng.usize(..items.len())]
}

/// Applies `edit` to one expression that `wanted` accepts, chosen at random.
fn edit_expr(
    body: &mut [Stmt],
    cx: &mut Context,
    wanted: fn(&Expr) -> bool,
    mut edit: impl FnMut(&mut Expr, &mut Context) -> bool,
) -> bool {
    let mut count = 0;
    for_each_expr(body, &mut |expr| {
        count += usize::from(wanted(expr));
        true
    });
    if count == 0 {
        return false;
    }
    let (target, mut seen, mut changed) = (cx.rng.usize(..count), 0, false);
    for_each_expr(body, &mut |expr| {
        if wanted(expr) {
            if seen == target {
                changed = edit(expr, cx);
            }
            seen += 1;
        }
        // The chosen expression lies behind: nothing after it is of interest.
        seen <= target
    });
    changed
}

/// Replaces one expression that `wanted` accepts by the expression whose source `source` gives.
fn replace_expr(
    body: &mut [Stmt],
    cx: &mut Context,
    wanted: fn(&Expr) -> bool,
    source: impl Fn(&Expr, &mut Context) -> Option<String>,
) -> bool {
    edit_expr(body, cx, wanted, |expr, cx| {
        let new = source(expr, cx).and_then(|source| parse_expr(&source));
        new.is_some_and(|new| {
            *expr = new;
            true
        })
    })
}

/// Applies `edit` to one statement list of the program, chosen at random.
fn edit_body(body: &mut Suite, cx: &mut Context, edit: impl FnOnce(&mut Suite, &mut Context) -> bool) -> bool {
    let mut count = 0;
    for_each_body(body, &mut |_| count += 1);
    if count == 0 {
        return false;
    }
    let (target, mut seen, mut changed, mut edit) = (cx.rng.usize(..count), 0, false, Some(edit));
    for_each_body(body, &mut |block| {
        if seen == target
            && let Some(edit) = edit.take()
        {
            changed = edit(block, cx);
        }
        seen += 1;
    });
    changed
}

fn value(cx: &mut Context) -> String {
    let numpy = cx.numpy && cx.rng.bool();
    pick(cx.rng, if numpy { NUMPY_VALUES } else { VALUES }).to_owned()
}

/// Changes one arithmetic, comparison, boolean or unary operator to another.
fn swap_operator(body: &mut Suite, cx: &mut Context) -> bool {
    let wanted = |expr: &Expr| {
        matches!(
            expr,
            Expr::BinOp(_) | Expr::Compare(_) | Expr::BoolOp(_) | Expr::UnaryOp(_)
        )
    };
    edit_expr(body, cx, wanted, |expr, cx| {
        match expr {
            Expr::BinOp(binary) => binary.op = pick(cx.rng, BINARY),
            Expr::Compare(compare) => {
                let at = cx.rng.usize(..compare.ops.len());
                compare.ops[at] = pick(cx.rng, COMPARISONS);
            }
            Expr::BoolOp(boolean) => {
                boolean.op = if boolean.op == BoolOp::And {
                    BoolOp::Or
                } else {
                    BoolOp::And
                }
            }
            Expr::UnaryOp(unary) => unary.op = pick(cx.rng, UNARY),
            _ => return false,
        }
        true
    })
}

/// Exchanges the two sides of a binary operation or comparison.
fn swap_operands(body: &mut Suite, cx: &mut Context) -> bool {
    edit_expr(
        body,
        cx,
        |expr| matches!(expr, Expr::BinOp(_) | Expr::Compare(_)),
        |expr, _| {
            match expr {
                Expr::BinOp(binary) => mem::swap(&mut binary.left, &mut binary.right),
                Expr::Compare(compare) => compare.operands.swap(0, 1),
                _ => return false,
            }
            true
        },
    )
}

/// Replaces a literal with a value at the edge of some type.
fn replace_constant(body: &mut Suite, cx: &mut Context) -> bool {
    replace_expr(body, cx, Expr::is_literal_expr, |_, cx| Some(value(cx)))
}

/// Replaces any expression with a value of an arbitrary type.
fn confuse_type(body: &mut Suite, cx: &mut Context) -> bool {
    replace_expr(body, cx, is_value, |_, cx| Some(value(cx)))
}

/// Replaces an expression with one taken from another program.
fn splice_expression(body: &mut Suite, cx: &mut Context) -> bool {
    edit_expr(body, cx, is_value, |expr, cx| {
        let donor = (!cx.donors.exprs.is_empty()).then(|| &cx.donors.exprs[cx.rng.usize(..cx.donors.exprs.len())]);
        donor.is_some_and(|donor| {
            *expr = donor.clone();
            true
        })
    })
}

/// Makes one use of a name refer to another name of the program.
fn rename_name(body: &mut Suite, cx: &mut Context) -> bool {
    let mut names = vec![];
    for_each_expr(body, &mut |expr| {
        if let Expr::Name(name) = expr {
            names.push(name.id.clone());
        }
        true
    });
    edit_expr(body, cx, Expr::is_name_expr, |expr, cx| {
        if let Expr::Name(name) = expr {
            name.id = names[cx.rng.usize(..names.len())].clone();
        }
        true
    })
}

fn builtin_group(expr: &Expr) -> Option<&'static [&'static str]> {
    let Expr::Name(name) = expr else { return None };
    BUILTINS.iter().find(|group| group.contains(&name.id.as_str())).copied()
}

/// Replaces a builtin with a related one.
fn swap_builtin(body: &mut Suite, cx: &mut Context) -> bool {
    edit_expr(
        body,
        cx,
        |expr| builtin_group(expr).is_some(),
        |expr, cx| {
            if let (Some(group), Expr::Name(name)) = (builtin_group(expr), expr) {
                name.id = Name::new(pick(cx.rng, group));
            }
            true
        },
    )
}

/// Replaces an attribute name with one used elsewhere in the corpus.
fn swap_method(body: &mut Suite, cx: &mut Context) -> bool {
    edit_expr(body, cx, Expr::is_attribute_expr, |expr, cx| match expr {
        Expr::Attribute(attribute) if !cx.donors.attrs.is_empty() => {
            attribute.attr.id = cx.donors.attrs[cx.rng.usize(..cx.donors.attrs.len())].clone();
            true
        }
        _ => false,
    })
}

/// Reads an attribute of, or calls a method without arguments on, some expression.
fn probe_attribute(body: &mut Suite, cx: &mut Context) -> bool {
    replace_expr(body, cx, is_value, |expr, cx| {
        Some(format!("({}).{}", write_expr(expr), pick(cx.rng, PROBES)))
    })
}

/// Drops, repeats, reorders, adds or unpacks the arguments of a call.
fn mutate_arguments(body: &mut Suite, cx: &mut Context) -> bool {
    replace_expr(body, cx, Expr::is_call_expr, |expr, cx| {
        let Expr::Call(call) = expr else { return None };
        let mut args: Vec<_> = call.arguments.args.iter().map(write_expr).collect();
        let mut keywords: Vec<_> = (call.arguments.keywords.iter())
            .map(|keyword| match &keyword.arg {
                Some(name) => format!("{name}={}", write_expr(&keyword.value)),
                None => format!("**{}", write_expr(&keyword.value)),
            })
            .collect();
        match cx.rng.usize(..7) {
            0 if !args.is_empty() => drop(args.remove(cx.rng.usize(..args.len()))),
            1 if !args.is_empty() => args.insert(cx.rng.usize(..=args.len()), args[cx.rng.usize(..args.len())].clone()),
            2 if args.len() > 1 => cx.rng.shuffle(&mut args),
            3 => args.insert(cx.rng.usize(..=args.len()), value(cx)),
            4 if !args.is_empty() => args = vec![format!("*[{}]", args.join(", "))],
            5 if !cx.donors.keywords.is_empty() => {
                let name = &cx.donors.keywords[cx.rng.usize(..cx.donors.keywords.len())];
                keywords.push(format!("{name}={}", value(cx)));
            }
            6 if !keywords.is_empty() => {
                let at = cx.rng.usize(..keywords.len());
                if let Some((name, value)) = keywords[at].clone().split_once('=') {
                    keywords[at] = format!("**{{'{name}': {value}}}");
                }
            }
            _ => return None,
        }
        args.extend(keywords);
        Some(format!("({})({})", write_expr(&call.func), args.join(", ")))
    })
}

/// Turns a list, tuple or set display, or a comprehension, into another kind.
fn morph_container(body: &mut Suite, cx: &mut Context) -> bool {
    let wanted = |expr: &Expr| {
        let display = matches!(expr, Expr::List(_) | Expr::Tuple(_) | Expr::Set(_));
        (display && is_value(expr)) || matches!(expr, Expr::ListComp(_) | Expr::SetComp(_) | Expr::Generator(_))
    };
    replace_expr(body, cx, wanted, |expr, cx| {
        let inside = match expr {
            Expr::List(list) => list.elts.iter().map(write_expr).collect::<Vec<_>>().join(", "),
            Expr::Tuple(tuple) => tuple.elts.iter().map(write_expr).collect::<Vec<_>>().join(", "),
            Expr::Set(set) => set.elts.iter().map(write_expr).collect::<Vec<_>>().join(", "),
            // A comprehension is written inside its brackets.
            _ => {
                let source = write_expr(expr);
                source[1..source.len() - 1].to_owned()
            }
        };
        let comprehension = matches!(expr, Expr::ListComp(_) | Expr::SetComp(_) | Expr::Generator(_));
        match cx.rng.usize(..3) {
            0 => Some(format!("[{inside}]")),
            1 if comprehension => Some(format!("({inside})")),
            1 => Some(format!("({inside},)")),
            _ if inside.is_empty() => None,
            _ => Some(format!("{{{inside}}}")),
        }
    })
}

/// Passes an expression through a slice, a conversion, a closure or another construct.
fn wrap_expression(body: &mut Suite, cx: &mut Context) -> bool {
    replace_expr(body, cx, is_value, |expr, cx| {
        let inner = format!("({})", write_expr(expr));
        Some(match cx.rng.usize(..10) {
            0 => pick(cx.rng, FORMATS).replace('$', &inner),
            1..=3 => format!("{inner}{}", pick(cx.rng, SLICES)),
            _ => pick(cx.rng, WRAPPERS).replace('$', &inner),
        })
    })
}

/// Replaces the index of a subscript with another index or slice.
fn mutate_subscript(body: &mut Suite, cx: &mut Context) -> bool {
    let wanted = |expr: &Expr| expr.is_subscript_expr() && is_value(expr);
    replace_expr(body, cx, wanted, |expr, cx| {
        let Expr::Subscript(subscript) = expr else { return None };
        let index = if cx.rng.usize(..10) < 7 {
            pick(cx.rng, SLICES).to_owned()
        } else {
            format!("[{}]", value(cx))
        };
        Some(format!("({}){index}", write_expr(&subscript.value)))
    })
}

/// Deletes, repeats or moves a statement, or brings one in from another program.
fn edit_statements(body: &mut Suite, cx: &mut Context) -> bool {
    edit_body(body, cx, |block, cx| {
        let at = cx.rng.usize(..block.len());
        match cx.rng.usize(..4) {
            0 if block.len() > 1 => drop(block.remove(at)),
            1 => block.insert(cx.rng.usize(..=block.len()), block[at].clone()),
            2 if block.len() > 1 => {
                let stmt = block.remove(at);
                block.insert(cx.rng.usize(..=block.len()), stmt);
            }
            3 if !cx.donors.stmts.is_empty() => {
                block.insert(at, cx.donors.stmts[cx.rng.usize(..cx.donors.stmts.len())].clone());
            }
            _ => return false,
        }
        true
    })
}

/// Moves a statement into a loop, a branch, a handler, a function or a class body.
fn wrap_statement(body: &mut Suite, cx: &mut Context) -> bool {
    edit_body(body, cx, |block, cx| {
        let at = cx.rng.usize(..block.len());
        let Some(mut wrapper) = parse(pick(cx.rng, BLOCKS)) else {
            return false;
        };
        let mut stmt = Some(block[at].clone());
        for_each_body(&mut wrapper, &mut |inner| {
            for slot in inner {
                let is_hole = matches!(slot, Stmt::Expr(expr) if matches!(&*expr.value, Expr::Name(name) if name.id.as_str() == "_fz_hole"));
                if is_hole && let Some(stmt) = stmt.take() {
                    *slot = stmt;
                }
            }
        });
        block.splice(at..=at, wrapper);
        true
    })
}

/// Inserts a statement that raises, to drive the handlers and unwinding around it.
fn inject_failure(body: &mut Suite, cx: &mut Context) -> bool {
    edit_body(body, cx, |block, cx| {
        let at = cx.rng.usize(..=block.len());
        parse(pick(cx.rng, RAISES)).is_some_and(|raise| {
            block.splice(at..at, raise);
            true
        })
    })
}

/// Turns the assignment of a name into an augmented, unpacking or chained one.
fn mutate_assignment(body: &mut Suite, cx: &mut Context) -> bool {
    let is_simple = |stmt: &Stmt| matches!(stmt, Stmt::Assign(assign) if matches!(&*assign.targets, [Expr::Name(_)]));
    let mut count = 0;
    for_each_body(body, &mut |block| {
        count += block.iter().filter(|stmt| is_simple(stmt)).count();
    });
    if count == 0 {
        return false;
    }
    let (mut left, mut changed) = (cx.rng.usize(..count), false);
    for_each_body(body, &mut |block| {
        for stmt in block.iter_mut().filter(|stmt| is_simple(stmt)) {
            if let (0, Stmt::Assign(assign)) = (left, &*stmt) {
                let (target, value) = (write_expr(&assign.targets[0]), write_expr(&assign.value));
                let source = match cx.rng.usize(..4) {
                    0 => format!("{target} {}= {value}", pick(cx.rng, BINARY).as_str()),
                    1 => format!("{target}, *_fz_rest = {value}"),
                    2 => format!("{target}, _fz_b = {value}"),
                    _ => format!("{target} = _fz_c = {value}"),
                };
                if let Some(new) = parse(&source).and_then(|mut new| new.pop()) {
                    *stmt = new;
                    changed = true;
                }
            }
            left = left.wrapping_sub(1);
        }
    });
    changed
}

/// Applies between one and four mutators to a program; the source of the mutant and the names of
/// the mutators that changed it, or `None` if none did.
pub fn mutate(source: &str, rng: &mut Rng, donors: &Donors, weights: &[f64]) -> Option<(String, Vec<&'static str>)> {
    let mut body = parse(source)?;
    let mut cx = Context {
        rng,
        donors,
        numpy: source.contains("numpy"),
    };
    let mut applied = vec![];
    for _ in 0..pick(cx.rng, &[1, 1, 2, 2, 3, 4]) {
        // Mostly the mutators that have found the most, sometimes any of them.
        let at = if cx.rng.f64() < 0.3 {
            cx.rng.usize(..MUTATORS.len())
        } else {
            weighted(cx.rng, weights)
        };
        let (name, mutator) = MUTATORS[at];
        if mutator(&mut body, &mut cx) {
            applied.push(name);
        }
    }
    (!applied.is_empty()).then(|| (write(&body), applied))
}

fn weighted(rng: &mut Rng, weights: &[f64]) -> usize {
    let mut left = rng.f64() * weights.iter().sum::<f64>();
    weights
        .iter()
        .position(|weight| {
            left -= weight;
            left <= 0.0
        })
        .unwrap_or(weights.len() - 1)
}
