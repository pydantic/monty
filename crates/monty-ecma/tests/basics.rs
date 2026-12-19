//! End-to-end checks of the JavaScript engine: feed a snippet, compare what
//! it printed and returned.

use insta::assert_snapshot;
use monty_ecma::{JsProgress, JsRepl, JsSuspensionKind};
use monty_types::{
    ExcType, ExtFunctionResult, MontyException, MontyObject, NameLookupResult, NamedValues, PrintWriter, ResourceLimits,
};

/// Runs `code` in a fresh session: the printed text, then the completion
/// value or the uncaught error summary.
fn run(code: &str) -> String {
    let repl = JsRepl::new("main.js", ResourceLimits::default()).expect("session");
    let mut output = String::new();
    let mut progress = repl.feed(code, &NamedValues::new(), PrintWriter::collect_string(&mut output));
    // a host that knows no names: unknown names stay unknown
    let tail = loop {
        progress = match progress {
            JsProgress::Complete { value, .. } => break format!("=> {}", value.py_repr()),
            JsProgress::Failed { error, .. } => break format!("!! {}", error.summary()),
            JsProgress::Suspended(mut suspension) => match suspension.kind() {
                JsSuspensionKind::FunctionCall { function_name, .. } => {
                    let name = function_name.to_owned();
                    suspension.resume_call(
                        ExtFunctionResult::NotFound(name),
                        PrintWriter::collect_string(&mut output),
                    )
                }
                JsSuspensionKind::NameLookup { .. } => {
                    suspension.resume_name_lookup(NameLookupResult::Undefined, PrintWriter::collect_string(&mut output))
                }
                JsSuspensionKind::OsCall { .. } => {
                    let exc = MontyException::new(ExcType::Error, Some("no host services OS calls".to_owned()));
                    suspension.abort(&exc, PrintWriter::collect_string(&mut output))
                }
                JsSuspensionKind::ResolveFutures { .. } => {
                    let exc = MontyException::new(ExcType::Error, Some("no host".to_owned()));
                    suspension.abort(&exc, PrintWriter::collect_string(&mut output))
                }
            },
        };
    };
    format!("{output}{tail}")
}

/// The completion value alone.
fn eval(code: &str) -> MontyObject {
    let repl = JsRepl::new("main.js", ResourceLimits::default()).expect("session");
    match repl.feed(code, &NamedValues::new(), PrintWriter::Disabled) {
        JsProgress::Complete { value, .. } => value,
        JsProgress::Failed { error, .. } => panic!("unexpected error: {}", error.summary()),
        JsProgress::Suspended(_) => panic!("unexpected suspension"),
    }
}

#[test]
fn arithmetic_and_strings() {
    assert_eq!(eval("1 + 2 * 3"), MontyObject::int(7));
    assert_eq!(eval("'a' + 1 + 2"), MontyObject::string("a12"));
    assert_eq!(eval("7 % 3 + 2 ** 3"), MontyObject::int(9));
    assert_eq!(eval("0.1 + 0.2"), MontyObject::float(0.300_000_000_000_000_04));
    assert_eq!(eval("'abc'.length"), MontyObject::int(3));
    assert_eq!(eval("`x${1 + 1}y`"), MontyObject::string("x2y"));
}

#[test]
fn console_log_formatting() {
    assert_snapshot!(run(r"
console.log('hello', 1, true, null, undefined);
console.log([1, 'two', [3]], { a: 1, b: 'x', c: { d: [] } });
console.log(-0, 1e21, 1e-7, 0.5, NaN);
console.log(function f() {}, () => 1, Math.max);
console.log([1, 2, 3, 4, 5, 6, 7]);
console.log('%s is %d years', 'Bob', 42);
"), @"
    hello 1 true null undefined
    [ 1, 'two', [ 3 ] ] { a: 1, b: 'x', c: { d: [] } }
    -0 1e+21 1e-7 0.5 NaN
    [Function: f] [Function (anonymous)] [Function: max]
    [
      1, 2, 3, 4,
      5, 6, 7
    ]
    Bob is 42 years
    => None
    ");
}

#[test]
fn closures_and_scopes() {
    assert_snapshot!(run(r"
function counter() {
  let n = 0;
  return () => ++n;
}
const c = counter();
c(); c();
console.log(c());

const fns = [];
for (let i = 0; i < 3; i++) {
  fns.push(() => i);
}
console.log(fns.map(f => f()));

var v = 1;
{
  let v = 2;
  console.log(v);
}
console.log(v);
"), @"
    3
    [ 0, 1, 2 ]
    2
    1
    => None
    ");
}

#[test]
fn exceptions() {
    assert_snapshot!(run(r"
function f() {
  try {
    throw new TypeError('bad');
  } catch (e) {
    console.log(e instanceof TypeError, e.message);
  } finally {
    console.log('finally');
  }
}
f();
try {
  null.x;
} catch (e) {
  console.log(e.constructor === TypeError, e.message);
}
undefinedVariable;
"), @"
    true bad
    finally
    true Cannot read properties of null (reading 'x')
    !! ReferenceError: undefinedVariable is not defined
    ");
}

#[test]
fn tdz_and_const() {
    assert_snapshot!(run("{ console.log(x); let x = 1; }"), @"!! ReferenceError: Cannot access 'x' before initialization");
    assert_snapshot!(run("const k = 1; k = 2;"), @"!! TypeError: Assignment to constant variable.");
}

#[test]
fn objects_and_arrays() {
    assert_snapshot!(run(r#"
const o = { a: 1, 'b c': 2, [1 + 1]: 3, get g() { return 'got'; }, m() { return this.a; } };
console.log(o, o.g, o.m(), Object.keys(o));
const arr = [3, 1, 2];
arr.sort();
console.log(arr, arr.includes(2), arr.indexOf(3), [1, [2, [3, [4]]]].flat(2));
console.log(JSON.stringify({ x: [1, { y: null }], s: 'q"' }), JSON.parse('{"a":[1,2,{"b":true}]}'));
for (const k in { p: 1, q: 2 }) console.log(k);
for (const ch of 'hé') console.log(ch);
console.log([...'ab', ...[1, 2]], { ...o, z: 9 }.z);
"#), @r#"
    { '2': 3, a: 1, 'b c': 2, g: [Getter], m: [Function: m] } got 1 [ '2', 'a', 'b c', 'g', 'm' ]
    [ 1, 2, 3 ] true 2 [ 1, 2, 3, [ 4 ] ]
    {"x":[1,{"y":null}],"s":"q\""} { a: [ 1, 2, { b: true } ] }
    p
    q
    h
    é
    [ 'a', 'b', 1, 2 ] 9
    => None
    "#);
}

#[test]
fn session_persists_bindings() {
    let repl = JsRepl::new("main.js", ResourceLimits::default()).expect("session");
    let JsProgress::Complete { repl, .. } = repl.feed(
        "let total = 1; function add(n) { total += n; }",
        &NamedValues::new(),
        PrintWriter::Disabled,
    ) else {
        panic!("first feed failed");
    };
    let JsProgress::Complete { value, .. } = repl.feed("add(41); total", &NamedValues::new(), PrintWriter::Disabled)
    else {
        panic!("second feed failed");
    };
    assert_eq!(value, MontyObject::int(42));
}

#[test]
fn syntax_error() {
    assert_snapshot!(run("let x = ;"), @"!! SyntaxError: Unexpected token");
    assert_snapshot!(run("with (a) {}"), @"!! SyntaxError: 'with' statements are not allowed");
}

#[test]
fn inputs_are_script_bindings() {
    let repl = JsRepl::new("main.js", ResourceLimits::default()).expect("session");
    let mut inputs = NamedValues::new();
    inputs.push(
        "data",
        MontyObject::list([MontyObject::int(1), MontyObject::string("x")]),
    );
    inputs.push("Math", MontyObject::int(7));
    let code = "`${data.length + data[0] + Math} ${'data' in globalThis} ${typeof globalThis.Math}`";
    let JsProgress::Complete { repl, value } = repl.feed(code, &inputs, PrintWriter::Disabled) else {
        panic!("feed failed");
    };
    assert_eq!(value, MontyObject::string("10 false object".to_owned()));
    // they persist, can be reassigned, and a later feed's input replaces them
    let mut inputs = NamedValues::new();
    inputs.push("Math", MontyObject::int(1));
    let JsProgress::Complete { value, .. } =
        repl.feed("data = data.length; data + Math", &inputs, PrintWriter::Disabled)
    else {
        panic!("feed failed");
    };
    assert_eq!(value, MontyObject::int(3));
}

#[test]
fn bytes_cross_as_uint8_array() {
    let repl = JsRepl::new("main.js", ResourceLimits::default()).expect("session");
    let mut inputs = NamedValues::new();
    inputs.push("data", MontyObject::bytes(vec![1, 2, 255]));
    let code = "[data instanceof Uint8Array, data[2], data.length].join() + ':' + data.reverse().join()";
    let JsProgress::Complete { value, .. } = repl.feed(code, &inputs, PrintWriter::Disabled) else {
        panic!("feed failed");
    };
    assert_eq!(value, MontyObject::string("true,255,3:255,2,1".to_owned()));
    assert_eq!(eval("new Uint8Array([1, 300])"), MontyObject::bytes(vec![1, 44]));
    assert_eq!(
        eval("new Uint8Array([7, 8, 9]).subarray(1).buffer"),
        MontyObject::bytes(vec![7, 8, 9])
    );
    assert_eq!(
        eval("new Int16Array([-1, 2])"),
        MontyObject::list([MontyObject::int(-1), MontyObject::int(2)])
    );
}

#[test]
fn a_mismatched_answer_ends_the_feed_instead_of_panicking() {
    let repl = JsRepl::new("main.js", ResourceLimits::default()).expect("session");
    let JsProgress::Suspended(suspension) = repl.feed("fetch(1)", &NamedValues::new(), PrintWriter::Disabled) else {
        panic!("expected a host call");
    };
    let JsProgress::Failed { error, repl } = suspension.resume_futures(Vec::new(), PrintWriter::Disabled) else {
        panic!("expected the feed to fail");
    };
    assert_snapshot!(error.summary(), @"RuntimeError: protocol misuse: future results for another suspension");
    let JsProgress::Complete { value, .. } = repl.feed("1 + 1", &NamedValues::new(), PrintWriter::Disabled) else {
        panic!("the session should survive");
    };
    assert_eq!(value, MontyObject::int(2));
}

#[test]
fn futures_for_unknown_calls_end_the_feed() {
    let repl = JsRepl::new("main.js", ResourceLimits::default()).expect("session");
    let code = "const p = fetch(1); await p";
    let JsProgress::Suspended(suspension) = repl.feed(code, &NamedValues::new(), PrintWriter::Disabled) else {
        panic!("expected a host call");
    };
    let JsProgress::Suspended(mut suspension) =
        suspension.resume_call(ExtFunctionResult::Future(7), PrintWriter::Disabled)
    else {
        panic!("expected to wait on the future");
    };
    assert!(matches!(suspension.kind(), JsSuspensionKind::ResolveFutures { .. }));
    let results = vec![(8, ExtFunctionResult::Return(MontyObject::int(1)))];
    let JsProgress::Failed { error, .. } = suspension.resume_futures(results, PrintWriter::Disabled) else {
        panic!("expected the feed to fail");
    };
    assert_snapshot!(error.summary(), @"RuntimeError: unknown call_id 8, expected one of: [7]");
}
