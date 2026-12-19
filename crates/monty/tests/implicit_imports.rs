//! An implicit import serves a listed module name for a global the host leaves undefined.

use std::fmt::Write as _;

use monty::{Dump, MontyRepl, MontyRun, ReplProgress, Session, SessionRef, dump};
use monty_types::{
    CompileOptions, ExcType, IMPLICIT_IMPORT_MODULES, MontyException, MontyObject, NameLookupResult, PrintWriter,
    ResourceTracker, SANDBOX_MODULE_NAMES,
};

fn implicit_import_options() -> CompileOptions {
    CompileOptions {
        implicit_imports: true,
        ..CompileOptions::default()
    }
}

fn implicit_import_repl() -> MontyRepl {
    MontyRepl::new("test.py", ResourceTracker::default(), implicit_import_options())
}

/// Reloads a suspended session, as a host that stores it between turns would.
fn restore(progress: ReplProgress) -> ReplProgress {
    let bytes = dump("test.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
    drop(progress.into_repl());
    let Session::Suspended(progress) = Dump::load(&bytes).unwrap().state else {
        panic!("expected suspended state")
    };
    *progress
}

/// Feeds `code`, answering each name lookup from `host`, and returns the names the host was asked for.
fn feed(
    repl: MontyRepl,
    code: &str,
    host: &[(&str, MontyObject)],
) -> (MontyRepl, Result<MontyObject, MontyException>, Vec<String>) {
    let mut lookups = Vec::new();
    let mut progress = match repl.feed_start(code, vec![], PrintWriter::Disabled) {
        Ok(progress) => progress,
        Err(err) => return (err.repl, Err(err.error), lookups),
    };
    loop {
        progress = match restore(progress) {
            ReplProgress::NameLookup(lookup) => {
                lookups.push(lookup.name.clone());
                let answer = host
                    .iter()
                    .find(|(name, _)| *name == lookup.name)
                    .map_or(NameLookupResult::Undefined, |(_, value)| {
                        NameLookupResult::Value(value.clone())
                    });
                match lookup.resume(answer, PrintWriter::Disabled) {
                    Ok(progress) => progress,
                    Err(err) => return (err.repl, Err(err.error), lookups),
                }
            }
            ReplProgress::Complete { repl, value } => return (repl, Ok(value), lookups),
            _ => panic!("unexpected suspension"),
        };
    }
}

#[test]
fn disabled_by_default() {
    let mut run = MontyRun::new("json".to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let error = run.run_no_limits(vec![]).unwrap_err();
    assert_eq!(error.exc_type(), ExcType::NameError);
    assert_eq!(
        error.message(),
        Some("name 'json' is not defined. Did you forget to import 'json'?")
    );
}

#[test]
fn unserved_lookup_falls_back_to_an_implicit_import() {
    let code = "def f(): return json.loads('[1]')\n(f(), math.floor(2.5), [json.dumps(i) for i in range(2)])";
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], implicit_import_options()).unwrap();
    assert_eq!(run.run_no_limits(vec![]).unwrap().to_string(), "([1], 2, ['0', '1'])");
}

#[test]
fn host_is_asked_once_then_the_module_is_bound() {
    let code = "for _ in range(3):\n    json.loads('1')\nimport json as explicit\njson is explicit";
    let (repl, result, lookups) = feed(implicit_import_repl(), code, &[]);
    assert_eq!(result.unwrap(), MontyObject::bool(true));
    assert_eq!(lookups, ["json"]);
    // The binding lasts for the session, like `import json`.
    let (_, result, lookups) = feed(repl, "json.dumps([1])", &[]);
    assert_eq!(result.unwrap(), MontyObject::string("[1]"));
    assert_eq!(lookups, [] as [&str; 0]);
}

#[test]
fn host_value_wins_over_an_implicit_import() {
    let host = [("time", MontyObject::int(7))];
    let (repl, result, lookups) = feed(implicit_import_repl(), "time", &host);
    assert_eq!(result.unwrap(), MontyObject::int(7));
    assert_eq!(lookups, ["time"]);
    // The host's value was cached in the slot, so a later feed without it still sees it.
    let (repl, result, _) = feed(repl, "time", &[]);
    assert_eq!(result.unwrap(), MontyObject::int(7));
    // Deleting the global reveals the module once the host declines the name.
    let (_, result, lookups) = feed(repl, "del time\ntype(time).__name__", &[]);
    assert_eq!(result.unwrap(), MontyObject::string("module"));
    assert_eq!(lookups, ["time"]);
}

#[test]
fn first_binding_wins_across_feeds() {
    let (repl, result, _) = feed(implicit_import_repl(), "type(time).__name__", &[]);
    assert_eq!(result.unwrap(), MontyObject::string("module"));
    let (_, result, lookups) = feed(repl, "type(time).__name__", &[("time", MontyObject::int(7))]);
    assert_eq!(result.unwrap(), MontyObject::string("module"));
    assert_eq!(lookups, [] as [&str; 0]);
}

#[test]
fn vendored_module_runs_its_body_and_binds() {
    let code = "def f(): return textwrap.dedent('  hello')";
    let (repl, result, lookups) = feed(implicit_import_repl(), code, &[]);
    result.unwrap();
    assert_eq!(lookups, [] as [&str; 0]);
    assert!(!repl.is_file_module_cached("textwrap"));
    let (repl, result, lookups) = feed(repl, "(f(), f(), type(textwrap).__name__)", &[]);
    assert_eq!(result.unwrap().to_string(), "('hello', 'hello', 'module')");
    assert_eq!(lookups, ["textwrap"]);
    assert!(repl.is_file_module_cached("textwrap"));
}

#[test]
fn unlisted_names_still_raise() {
    for (code, message) in [
        ("pathlib.Path('a')", "name 'pathlib' is not defined"),
        ("jsonn.loads('1')", "name 'jsonn' is not defined"),
    ] {
        let (_, result, _) = feed(implicit_import_repl(), code, &[]);
        let error = result.unwrap_err();
        assert_eq!(error.exc_type(), ExcType::NameError, "{code}");
        assert_eq!(error.message(), Some(message), "{code}");
    }
}

#[test]
fn call_position_is_a_host_function_call() {
    let progress = implicit_import_repl()
        .feed_start("time()", vec![], PrintWriter::Disabled)
        .unwrap();
    let ReplProgress::FunctionCall(call) = progress else {
        panic!("expected a host function call")
    };
    assert_eq!(call.function_name, "time");
}

#[test]
fn assignment_shadows_and_the_error_is_catchable() {
    let code = r#"
errors = []
json = 1
assert json == 1
del json
assert json.loads('2') == 2
try:
    pathlib
except NameError as exc:
    assert str(exc) == "name 'pathlib' is not defined"
else:
    raise AssertionError('pathlib is not listed')
for source in ["json.loads('1')", "datetime.now()"]:
    try:
        exec(source, {}) if source.startswith('json') else eval(source)
    except (NameError, AttributeError) as exc:
        errors.append(f'{type(exc).__name__}: {exc}')
assert errors == [
    "NameError: name 'json' is not defined. Did you forget to import 'json'?",
    "AttributeError: module 'datetime' has no attribute 'now'",
], errors
def local():
    x = re.compile('a')
    re = 1
try:
    local()
except UnboundLocalError:
    pass
else:
    raise AssertionError('a function local never imports')
"#;
    let (_, result, _) = feed(implicit_import_repl(), code, &[]);
    result.unwrap();
}

#[test]
fn every_listed_module_is_a_sandbox_module_and_loads() {
    let mut code = String::new();
    for name in IMPLICIT_IMPORT_MODULES {
        assert!(SANDBOX_MODULE_NAMES.contains(name), "{name}");
        writeln!(
            code,
            "module = {name}\nimport {name} as explicit\nassert module is explicit"
        )
        .unwrap();
    }
    let mut run = MontyRun::new(code, "test.py", vec![], implicit_import_options()).unwrap();
    run.run_no_limits(vec![]).unwrap();
}

/// Native code that calls back into Python cannot ask the host, so the import runs there directly.
#[test]
fn native_callbacks_import_without_a_host() {
    let code = r#"
class Point:
    def __init__(self, x):
        self.x = x

    def __repr__(self):
        return json.dumps(self.x)

    def __eq__(self, other):
        return math.isclose(self.x, other.x)

    def __lt__(self, other):
        return operator_lt(self.x, other.x)

    def __hash__(self):
        return hashlib.sha256(str(self.x).encode()).digest()[0]

def operator_lt(a, b):
    return bisect.bisect_left([b], a) == 0 and a != b

assert sorted([2.5, 1.5], key=lambda x: statistics.mean([x])) == [1.5, 2.5]
assert max(['  bb', ' a'], key=lambda s: len(textwrap.dedent(s))) == '  bb'
assert repr(Point(1)) == '1'
assert Point(1) == Point(1)
assert sorted([Point(2), Point(1)])[0].x == 1
assert len({Point(1), Point(1)}) == 1
for name in ['statistics', 'textwrap', 'json', 'math', 'bisect', 'hashlib']:
    assert type(eval(name)).__name__ == 'module', name

try:
    sorted([1], key=lambda x: pathlib.Path(x))
except NameError as exc:
    assert str(exc) == "name 'pathlib' is not defined"
else:
    raise AssertionError('pathlib is not listed')
"#;
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], implicit_import_options()).unwrap();
    run.run_no_limits(vec![]).unwrap();
    let mut run = MontyRun::new(
        "sorted([1], key=lambda x: math.floor(x))".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    let error = run.run_no_limits(vec![]).unwrap_err();
    assert_eq!(error.message(), Some("name 'math' is not defined"));
}

#[test]
fn host_driven_calls_import_without_a_host() {
    let mut repl = implicit_import_repl();
    repl.feed_run(
        "def dump(x): return json.dumps(x)\ndef wrap(s): return textwrap.dedent(s)",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
    let dumped = repl
        .call_function("dump", vec![MontyObject::int(1)], PrintWriter::Disabled)
        .unwrap();
    assert_eq!(dumped, MontyObject::string("1"));
    let wrapped = repl
        .call_function("wrap", vec![MontyObject::string("  a")], PrintWriter::Disabled)
        .unwrap();
    assert_eq!(wrapped, MontyObject::string("a"));
}

#[test]
fn class_bodies_generators_and_async_tasks_import() {
    let code = r"
class Config:
    pattern = re.compile('a+')

def squares():
    for i in range(3):
        yield itertools.repeat(i, 2)

async def one():
    return base64.b64encode(b'a')

async def main():
    return await asyncio.gather(one(), one())

(Config.pattern.fullmatch('aa') is not None, [list(r) for r in squares()], await main())
";
    let (_, result, lookups) = feed(implicit_import_repl(), code, &[]);
    assert_eq!(
        result.unwrap().to_string(),
        "(True, [[0, 0], [1, 1], [2, 2]], [b'YQ==', b'YQ=='])"
    );
    assert_eq!(lookups, ["re", "itertools", "asyncio", "base64"]);
}
