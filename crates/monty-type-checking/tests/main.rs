use std::{collections::BTreeMap, thread};

use insta::assert_snapshot;
use monty_type_checking::{
    ImportedModule, SnippetImports, SourceFile, TypeCheckContext, TypeChecker, scan_imports, top_level_names,
};
use monty_types::{
    CHECKER_MODULE_NAMES, ModuleFile, ModuleStub, ModuleStubError, SANDBOX_MODULE_NAMES, TypeCheckingConfig,
    TypeCheckingFormat,
};

/// Type-checks one snippet with a throwaway checker, rendered in `Full`.
fn check(code: &str, path: &str) -> Option<String> {
    render(code, path, TypeCheckingConfig::default())
}

/// The `Concise` rendering of one snippet — one line per diagnostic, which
/// keeps multi-diagnostic snapshots readable.
fn check_concise(code: &str, path: &str) -> Option<String> {
    render(code, path, concise())
}

/// Diagnostics borrow the checker, so every helper renders before returning.
fn render(code: &str, path: &str, config: TypeCheckingConfig) -> Option<String> {
    let mut checker = TypeChecker::default();
    checker
        .run(&SourceFile::new(code, path), None, config)
        .expect("type check should not fail internally")
        .map(|diagnostics| diagnostics.to_string())
}

fn concise() -> TypeCheckingConfig {
    TypeCheckingConfig {
        format: TypeCheckingFormat::Concise,
        color: false,
    }
}

#[test]
fn type_checking_success() {
    let code = r"
def add(x: int, y: int) -> int:
    return x + y

result = add(1, 2)
    ";

    assert!(check(code, "main.py").is_none());
}

#[test]
fn narrowed_stdlib_stubs_accept_supported_calls() {
    let code = r"
import asyncio
import base64
import csv
import functools
import hashlib
import itertools
import os
import random
import sys
import time
import tomllib
from typing import Any, Literal, assert_type

assert_type(sys.platform, Literal['monty'])
assert_type(asyncio.__all__, list[str])
assert_type(base64.__all__, list[str])
assert_type(os.path.__all__, list[str])
assert_type(next(os.scandir()).name, str)
assert_type(next(os.walk('.')), tuple[str, list[str], list[str]])
assert_type(time.localtime()[0], int)
assert_type(time.localtime()[10], str | None)
assert_type(random.choices([1, 2], cum_weights=(float(i) for i in [1, 2])), list[int])
assert_type(tomllib.load(open('config.toml', 'rb')), dict[str, Any])
assert_type(csv.reader(['a,b']).dialect.delimiter, str)
assert_type(hashlib.sha256().copy().digest(), bytes)
assert_type(hashlib.shake_128().hexdigest(3), str)

class Seconds:
    def __float__(self) -> float:
        return 0.0

assert_type(time.ctime(Seconds()), str)
assert_type(time.gmtime(Seconds()).tm_year, int)
assert_type(time.localtime(Seconds()).tm_year, int)
assert_type(time.sleep(Seconds()), None)

def add(acc: int, n: int) -> int:
    return acc + n

assert_type(functools.reduce(add, [1, 2], initial=0), int)

@functools.cache
def identity(n: int) -> int:
    return n

assert_type(identity.cache_info().hits, int)
assert_type(identity(3), int)

for _, group in itertools.groupby([1, 2]):
    assert_type(next(group), int)
assert_type(next(itertools.tee([1, 2])[0]), int)

async def main() -> int:
    task = asyncio.create_task(asyncio.sleep(0, int('1')))
    done, pending = await asyncio.wait({task}, return_when=asyncio.ALL_COMPLETED)
    assert_type(next(iter(done)).result(), int)
    result = await asyncio.gather(task, asyncio.sleep(0, int('2')))
    assert_type(result, list[int])
    result.append(3)
    try:
        return task.result()
    except asyncio.InvalidStateError:
        return 0

assert_type(asyncio.run(main()), int)
";
    let diagnostics = check_concise(code, "supported.py");
    assert_eq!(diagnostics, None);
}

#[test]
fn commonprefix_is_deprecated() {
    let code = r"
import os
from pathlib import Path
from typing import LiteralString, assert_type

assert_type(os.path.commonprefix(['ab', 'ac']), LiteralString)
assert_type(os.path.commonprefix([Path('ab'), 'ac']), str)
";
    let diagnostic = check_concise(code, "deprecated.py").expect("expected deprecation warnings");
    assert_snapshot!(diagnostic, @"
    deprecated.py:6:13: warning[deprecated] The overload of `commonprefix` is deprecated: Deprecated since Python 3.15; use os.path.commonpath() for path prefixes.
    deprecated.py:7:13: warning[deprecated] The overload of `commonprefix` is deprecated: Deprecated since Python 3.15; use os.path.commonpath() for path prefixes.
    ");
}

#[test]
fn narrowed_stdlib_stubs_reject_unsupported_calls() {
    let code = r"
import asyncio
import csv
import datetime
import functools
import hashlib
import io
import itertools
import tomllib
from typing import Generator
from typing_extensions import type_repr

class CustomAwaitable:
    def __await__(self) -> Generator[None, None, int]:
        raise ValueError()

class CustomReader:
    def read(self, length: int = -1, /) -> bytes:
        return b'x = 1'

class CustomDialect(csv.Dialect): ...
class CustomDictReader(csv.DictReader[str]): ...
class CustomDictWriter(csv.DictWriter[str]): ...

csv.Reader
csv.Writer
functools._lru_cache_wrapper
functools._CacheInfo
hashlib.HASH
hashlib.HASHXOF
itertools._tee
datetime.datetime(2026, 1, 1).utctimetuple()
tomllib.load(CustomReader())
io.IOBase
io.TextIOBase
io.FileIO
io.IncrementalNewlineDecoder
io.Reader

async def main() -> None:
    await asyncio.gather(CustomAwaitable())
    await asyncio.gather(return_exceptions=False)

asyncio.run(main(), debug=True)

frozendict()
sentinel('missing')
raise ImportCycleError()
";
    assert_snapshot!(check_concise(code, "unsupported.py").expect("expected type errors"), @"
    unsupported.py:11:31: error[missing-module-member] Module `typing_extensions` has no member `type_repr`
    unsupported.py:21:21: error[subclass-of-final-class] Class `CustomDialect` cannot inherit from final class `Dialect`
    unsupported.py:22:24: error[subclass-of-final-class] Class `CustomDictReader` cannot inherit from final class `DictReader`
    unsupported.py:23:24: error[subclass-of-final-class] Class `CustomDictWriter` cannot inherit from final class `DictWriter`
    unsupported.py:25:1: error[missing-attribute] Module `csv` has no member `Reader`
    unsupported.py:26:1: error[missing-attribute] Module `csv` has no member `Writer`
    unsupported.py:27:1: error[missing-attribute] Module `functools` has no member `_lru_cache_wrapper`
    unsupported.py:28:1: error[missing-attribute] Module `functools` has no member `_CacheInfo`
    unsupported.py:29:1: error[missing-attribute] Module `hashlib` has no member `HASH`
    unsupported.py:30:1: error[missing-attribute] Module `hashlib` has no member `HASHXOF`
    unsupported.py:31:1: error[missing-attribute] Module `itertools` has no member `_tee`
    unsupported.py:32:1: error[missing-attribute] Object of type `datetime[None]` has no attribute `utctimetuple`
    unsupported.py:33:14: error[invalid-argument-type] Argument to function `load` is incorrect: Expected `BinaryIO`, found `CustomReader`
    unsupported.py:34:1: error[missing-attribute] Module `io` has no member `IOBase`
    unsupported.py:35:1: error[missing-attribute] Module `io` has no member `TextIOBase`
    unsupported.py:36:1: error[missing-attribute] Module `io` has no member `FileIO`
    unsupported.py:37:1: error[missing-attribute] Module `io` has no member `IncrementalNewlineDecoder`
    unsupported.py:38:1: error[missing-attribute] Module `io` has no member `Reader`
    unsupported.py:41:26: error[invalid-argument-type] Argument to function `gather` is incorrect: Expected `_Future[Unknown] | Coroutine[Any, Any, Unknown]`, found `CustomAwaitable`
    unsupported.py:42:26: error[unknown-argument] Argument `return_exceptions` does not match any known parameter of function `gather`
    unsupported.py:44:21: error[unknown-argument] Argument `debug` does not match any known parameter of function `run`
    unsupported.py:46:1: error[unresolved-reference] Name `frozendict` used when not defined
    unsupported.py:47:1: error[unresolved-reference] Name `sentinel` used when not defined
    unsupported.py:48:7: error[unresolved-reference] Name `ImportCycleError` used when not defined
    ");
}

#[test]
fn bytearray_construction_and_buffers() {
    let code = r"
from typing import Any, assert_type
from pathlib import Path
import base64
import binascii
import hashlib
import random
import re

data = bytearray()
data = bytearray(b'abc')
data = bytearray([97, 98])
data = bytearray('abc', 'utf-8')
data = bytearray(source=b'abc')
assert_type(data < bytearray(), bool)
assert_type(data.center(4, bytearray(b' ')), bytearray)
assert_type(b'cat'.center(4, bytearray(b'c')), bytes)
binary = re.search(b'a', data)
assert binary is not None
assert_type(binary.string, bytes | bytearray | memoryview[Any])
assert_type(binary.group(), bytes)
text = re.search('a', 'abc')
assert text is not None
assert_type(text.string, str)
assert_type(base64.b64encode(data), bytes)
assert_type(base64.b64encode(data, altchars=bytearray(b'-_')), bytes)
assert_type(base64.b64decode(data), bytes)
assert_type(binascii.hexlify(data), bytes)
digest = hashlib.sha256(data)
digest.update(data)
random.Random(data).seed(data)
random.seed(data)
random.Random(1).shuffle(data)
random.shuffle(data)
data[0] = 120
data[1:] = b'yz'
data += b'!'
assert_type(data.copy(), bytearray)
assert_type(data.split(b','), list[bytearray])
assert_type(data.replace(b'a', b'b', count=1), bytearray)
assert_type(b'abc'.partition(data)[1], bytes | bytearray)
assert_type(b'abc'.rpartition(b'a')[1], bytes)
data.translate(bytearray.maketrans(b'a', b'z'))
assert_type(b','.join([data]), bytes)
assert_type(Path('/data').write_bytes(data), int)
with open('/data', 'wb') as f:
    assert_type(f.write(data), int)
";
    assert_eq!(check(code, "bytearray.py"), None);
    let diagnostics = check("float.fromhex(bytearray(b'1a'))", "bytearray.py").expect("float.fromhex takes str");
    assert!(diagnostics.contains("invalid-argument-type"), "{diagnostics}");
}

#[test]
fn type_checking_error() {
    let code = "\
def add(x: int, y: int) -> int:
    return x + y

result = add(1, '2')
    ";

    let error_diagnostics = check(code, "main.py").expect("expected type errors");
    assert_snapshot!(error_diagnostics, @r#"
    error[invalid-argument-type]: Argument to function `add` is incorrect
     --> main.py:4:17
      |
    2 |     return x + y
    3 |
    4 | result = add(1, '2')
      |                 ^^^ Expected `int`, found `Literal["2"]`
    info: Function defined here
     --> main.py:1:5
      |
    1 | def add(x: int, y: int) -> int:
      |     ^^^         ------ Parameter declared here
    2 |     return x + y
      |
    "#);
}

#[test]
fn type_checking_error_stubs() {
    let stubs = "\
from dataclasses import dataclass

@dataclass
class User:
    name: str
    age: int
";
    let code = "\
def add(x: int, y: int) -> int:
    return x + y

result = add(1, '2')";

    let mut checker = TypeChecker::default();
    let error_diagnostics = checker
        .run(
            &SourceFile::new(code, "main.py"),
            Some(&SourceFile::new(stubs, "type_stubs.pyi")),
            TypeCheckingConfig::default(),
        )
        .unwrap()
        .expect("expected type errors")
        .to_string();
    assert_snapshot!(error_diagnostics, @r#"
    error[invalid-argument-type]: Argument to function `add` is incorrect
     --> main.py:4:17
      |
    2 |     return x + y
    3 |
    4 | result = add(1, '2')
      |                 ^^^ Expected `int`, found `Literal["2"]`
    info: Function defined here
     --> main.py:1:5
      |
    1 | def add(x: int, y: int) -> int:
      |     ^^^         ------ Parameter declared here
    2 |     return x + y
      |
    "#);
}

/// The format is chosen before the check runs, because the diagnostics borrow
/// the checker's database and so cannot be re-rendered by a caller that only
/// holds the returned string.
#[test]
fn type_checking_error_concise() {
    let code = r"
def add(x: int, y: int) -> int:
    return x + y

result = add(1, '2')
    ";

    assert_snapshot!(
        check_concise(code, "main.py").expect("expected type errors"),
        @r#"main.py:5:17: error[invalid-argument-type] Argument to function `add` is incorrect: Expected `int`, found `Literal["2"]`"#
    );
}

/// Colour is part of the same up-front choice; only `Full` and `Concise`
/// render any.
#[test]
fn type_checking_error_color() {
    let code = "x: int = 'nope'\n";

    let colored = render(
        code,
        "main.py",
        TypeCheckingConfig {
            color: true,
            ..concise()
        },
    )
    .expect("expected type errors");
    assert!(colored.starts_with('\u{1b}'), "expected ANSI escapes, got: {colored}");
}

/// Every format name round-trips through the checker; the machine-readable
/// ones are what a host parses instead of scraping `Full`.
#[test]
fn every_format_renders() {
    let code = "x: int = 'nope'\n";

    let rendered =
        |format| render(code, "main.py", TypeCheckingConfig { format, color: false }).expect("expected type errors");

    assert_snapshot!(rendered(TypeCheckingFormat::Concise), @r#"main.py:1:10: error[invalid-assignment] Object of type `Literal["nope"]` is not assignable to `int`"#);
    assert_snapshot!(rendered(TypeCheckingFormat::Pylint), @r#"main.py:1: [invalid-assignment] Object of type `Literal["nope"]` is not assignable to `int`"#);
    // Ruff renders absolute filenames with the host's path separator in CI annotations.
    let annotation = |format| rendered(format).replace(r"\main.py", "/main.py");
    assert_snapshot!(annotation(TypeCheckingFormat::Azure), @r#"##vso[task.logissue type=error;sourcepath=/main.py;linenumber=1;columnnumber=10;code=invalid-assignment;]Object of type `Literal["nope"]` is not assignable to `int`"#);
    assert_snapshot!(annotation(TypeCheckingFormat::Github), @r#"::error title=monty (invalid-assignment),file=/main.py,line=1,col=10,endLine=1,endColumn=16::main.py:1:10: invalid-assignment: Object of type `Literal["nope"]` is not assignable to `int`%0A  main.py:1:4: Declared type"#);
    assert!(rendered(TypeCheckingFormat::Json).starts_with('['));
    assert!(rendered(TypeCheckingFormat::JsonLines).starts_with('{'));
    assert!(rendered(TypeCheckingFormat::Rdjson).starts_with('{'));
    assert!(rendered(TypeCheckingFormat::Gitlab).starts_with('['));
}

#[test]
fn stdlib_datetime_resolves() {
    let code = "import datetime\nprint(datetime.datetime.now())";

    let result = check(code, "main.py");
    assert!(result.is_none(), "Expected no type errors, got: {result:#?}");
}

/// Test that good_types.py type-checks without errors.
///
/// This file uses `assert_type` from typing to verify that inferred types match expected types.
#[test]
fn type_good_types() {
    let result = check(include_str!("good_types.py"), "good_types.py");
    assert!(result.is_none(), "Expected no type errors, got: {result:#?}");
}

/// Test that bad_types.py produces the expected type errors.
///
/// Snapshot stored in `tests/snapshots/main__type_bad_types.snap`.
/// Run `cargo insta review` (or `cargo insta test --accept`) to update.
#[test]
fn type_bad_types() {
    let actual = check_concise(include_str!("bad_types.py"), "bad_types.py").expect("Expected type errors");
    assert_snapshot!(actual);
}

/// Security-critical: a checker reused across runs must evaluate each run
/// against its own source. This is the session case — every feed rewrites the
/// same script path — so a stale Salsa memo would let a name defined by an
/// earlier snippet keep resolving after it was edited away.
#[test]
fn same_path_rerun_does_not_see_previous_source() {
    let mut checker = TypeChecker::default();
    let first = checker
        .run(
            &SourceFile::new("GOOD: int = 1\nresult = GOOD + 1\n", "main.py"),
            None,
            concise(),
        )
        .unwrap()
        .map(|d| d.to_string());
    assert!(first.is_none(), "first run should succeed: {first:#?}");

    // Same path, new source: `GOOD` existed only in the previous run.
    let second = checker
        .run(&SourceFile::new("x: int = GOOD\n", "main.py"), None, concise())
        .unwrap()
        .expect("second run must error — `GOOD` was only defined in the first run")
        .to_string();
    assert_snapshot!(second, @"main.py:1:10: error[unresolved-reference] Name `GOOD` used when not defined");
}

/// The warm-up snippet must stay clean against the stubs, and leave later checks
/// reporting exactly what a fresh checker reports.
#[test]
fn warm_up_leaves_diagnostics_unchanged() {
    let mut checker = TypeChecker::default();
    checker.warm_up().unwrap();

    let code = include_str!("bad_types.py");
    let warm = checker
        .run(&SourceFile::new(code, "bad_types.py"), None, concise())
        .unwrap()
        .map(|diagnostics| diagnostics.to_string());
    assert_eq!(warm, check_concise(code, "bad_types.py"));
}

/// Security-critical: checkers hold no shared state, so concurrent sessions
/// (workers in one process, or just several threads) must never observe each
/// other's files. Guards against a process-wide cache creeping back in.
#[test]
fn concurrent_checkers_stay_isolated() {
    thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|thread_idx| {
                scope.spawn(move || {
                    let mut checker = TypeChecker::default();
                    for iter in 0..5 {
                        let defines = format!("T_{thread_idx}_{iter}: int = 1\n");
                        let ok = checker
                            .run(&SourceFile::new(&defines, "main.py"), None, concise())
                            .unwrap()
                            .map(|d| d.to_string());
                        assert!(ok.is_none(), "ok run must succeed: {ok:#?}");

                        // Same path, so the previous run's definition is gone;
                        // another thread's would only show up through shared state.
                        let probe = format!("x: int = T_{thread_idx}_{iter}\n");
                        let diagnostics = checker
                            .run(&SourceFile::new(&probe, "main.py"), None, concise())
                            .unwrap()
                            .expect("leak probe must error — prior run's name must not be visible")
                            .to_string();
                        assert_eq!(
                            diagnostics,
                            format!(
                                "main.py:1:10: error[unresolved-reference] Name `T_{thread_idx}_{iter}` used when not defined\n"
                            ),
                        );
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
}

/// Snapshot stored in `tests/snapshots/main__reveal_types.snap`.
/// Run `cargo insta review` (or `cargo insta test --accept`) to update.
#[test]
fn test_reveal_types() {
    let actual = check_concise(include_str!("reveal_types.py"), "reveal_types.py").expect("Expected type errors");
    assert_snapshot!(actual);
}

/// ruff grows its parser stack on demand, so the type checker accepts nesting
/// the interpreter rejects; hosts reject such sources before type checking
/// (`monty::type_check_nesting_exception`) rather than rely on a limit here.
#[test]
fn deeply_nested_parentheses_type_check_without_overflow() {
    let depth = 500;
    let mut code = String::with_capacity(depth * 2 + 1);
    for _ in 0..depth {
        code.push('(');
    }
    code.push('1');
    for _ in 0..depth {
        code.push(')');
    }

    assert_eq!(check_concise(&code, "main.py"), None);
}

/// Regression test for issue #799: attribute access on a `TypedDict` value must
/// be rejected (only subscript access works at runtime). ty synthesizes
/// TypedDict members from `_typeshed._type_checker_internals.TypedDictFallback`;
/// if the vendored typeshed drops that file, attribute access silently resolves
/// to `Unknown` and this test fails with no diagnostics at all.
#[test]
fn typed_dict_attribute_access_is_rejected() {
    let stubs = "\
from typing import TypedDict

class Change(TypedDict):
    field_diffs: dict[str, object]

def get_change() -> Change: ...
";
    let code = "\
change = get_change()
ok = change['field_diffs']
bad = change.field_diffs
";
    let mut checker = TypeChecker::default();
    let diagnostics = checker
        .run(
            &SourceFile::new(code, "main.py"),
            Some(&SourceFile::new(stubs, "type_stubs.pyi")),
            concise(),
        )
        .unwrap()
        .expect("attribute access on a TypedDict must be a type error")
        .to_string();
    assert_snapshot!(diagnostics, @"main.py:3:7: error[missing-attribute] Object of type `Change` has no attribute `field_diffs`");
}

#[test]
fn collections_implemented_names_type_check() {
    let code = r"
from collections import deque, Counter, defaultdict, namedtuple
from typing import Never, assert_type

assert_type(Counter.fromkeys(['a']), Never)
";
    let result = check(code, "main.py");
    assert!(result.is_none(), "expected no type errors, got: {result:?}");
}

/// Conversely, names Monty does not implement (`OrderedDict`, `ChainMap`, the
/// `User*` wrappers) are removed from the stub, so importing them is a type
/// error rather than passing the checker and then failing at runtime with
/// `ImportError`.
#[test]
fn collections_unimplemented_names_are_unresolved() {
    let code = "from collections import OrderedDict, ChainMap, UserDict, UserList, UserString\n";
    let diagnostics = check(code, "main.py").expect("expected missing-module-member errors");
    assert_snapshot!(diagnostics, @"
    error[missing-module-member]: Module `collections` has no member `OrderedDict`
     --> main.py:1:25
      |
    1 | from collections import OrderedDict, ChainMap, UserDict, UserList, UserString
      |                         ^^^^^^^^^^^

    error[missing-module-member]: Module `collections` has no member `ChainMap`
     --> main.py:1:38
      |
    1 | from collections import OrderedDict, ChainMap, UserDict, UserList, UserString
      |                                      ^^^^^^^^

    error[missing-module-member]: Module `collections` has no member `UserDict`
     --> main.py:1:48
      |
    1 | from collections import OrderedDict, ChainMap, UserDict, UserList, UserString
      |                                                ^^^^^^^^

    error[missing-module-member]: Module `collections` has no member `UserList`
     --> main.py:1:58
      |
    1 | from collections import OrderedDict, ChainMap, UserDict, UserList, UserString
      |                                                          ^^^^^^^^

    error[missing-module-member]: Module `collections` has no member `UserString`
     --> main.py:1:68
      |
    1 | from collections import OrderedDict, ChainMap, UserDict, UserList, UserString
      |                                                                    ^^^^^^^^^^
    ");
}

/// A script named like the stubs file would overwrite them and import itself, so
/// stub names vanish and spans inside the injected import underflowed (#717).
/// The db normalises paths, hence the `./` and `..` spellings.
#[test]
fn script_colliding_with_stubs_is_rejected() {
    for script_name in ["type_stubs.pyi", "./type_stubs.pyi", "sub/../type_stubs.pyi"] {
        let mut checker = TypeChecker::default();
        let error = checker
            .run(
                &SourceFile::new("from typing import TypeVar\nT = TypeVar('T\n", script_name),
                Some(&SourceFile::new("x: int\n", "type_stubs.pyi")),
                concise(),
            )
            .map(|diagnostics| diagnostics.map(|d| d.to_string()))
            .expect_err("a script colliding with the stubs file must be rejected");
        assert_eq!(
            error,
            format!("script `{script_name}` collides with the type stubs file `type_stubs.pyi`"),
        );
    }
}

#[test]
fn previously_discovered_source_does_not_make_a_missing_package_resolve() {
    let mut checker = TypeChecker::default();
    let code = SourceFile::new("import pkg", "main.py");
    let packages = BTreeMap::from([(
        "pkg".to_owned(),
        ModuleFile {
            path: "/mnt/pkg/__init__.py".to_owned(),
            source: String::new(),
        },
    )]);
    assert!(
        checker
            .run_with_imports(&code, &TypeCheckContext::default(), &packages, concise())
            .unwrap()
            .is_none()
    );
    let diagnostics = checker.run(&code, None, concise()).unwrap().unwrap().to_string();
    assert_snapshot!(diagnostics, @"main.py:1:8: error[import-not-found] Cannot resolve imported module `pkg`");
}

// Host module stubs and the import prelude

/// The `Concise` rendering of one snippet checked with `context`.
fn render_with(checker: &mut TypeChecker, code: &str, context: &TypeCheckContext<'_>) -> Option<String> {
    checker
        .run_with(&SourceFile::new(code, "main.py"), context, concise())
        .expect("type check should not fail internally")
        .map(|diagnostics| diagnostics.to_string())
}

fn tools_stub() -> ModuleStub {
    ModuleStub::new("tools", "async def add(*, a: int, b: int) -> int: ...\n").unwrap()
}

#[test]
fn a_module_stub_resolves_the_module_import() {
    let stubs = [tools_stub()];
    let context = TypeCheckContext {
        module_stubs: &stubs,
        ..TypeCheckContext::default()
    };
    let mut checker = TypeChecker::default();
    let ok = render_with(&mut checker, "import tools\nawait tools.add(a=1, b=2)\n", &context);
    assert!(ok.is_none(), "the stubbed module should resolve: {ok:#?}");
    let wrong = render_with(&mut checker, "from tools import add\nawait add(a='x', b=2)\n", &context);
    assert_snapshot!(wrong.unwrap(), @r#"main.py:2:11: error[invalid-argument-type] Argument to function `add` is incorrect: Expected `int`, found `Literal["x"]`"#);
}

#[test]
fn a_module_stub_is_not_star_imported() {
    let stubs = [tools_stub()];
    let context = TypeCheckContext {
        module_stubs: &stubs,
        ..TypeCheckContext::default()
    };
    let mut checker = TypeChecker::default();
    let unresolved = render_with(&mut checker, "add(a=1, b=2)\n", &context);
    assert_snapshot!(unresolved.unwrap(), @"main.py:1:1: error[unresolved-reference] Name `add` used when not defined");
}

/// A `.pyi` re-exports an import only as `import x as x`, so the committed
/// snippets' star import loses `import math`; the prelude restores it.
#[test]
fn the_prelude_carries_a_committed_import_into_the_next_snippet() {
    let committed = SourceFile::new("import math\nfrom tools import add as plus\n", "repl_type_stubs.pyi");
    let stubs = [tools_stub()];
    let mut checker = TypeChecker::default();

    let without = TypeCheckContext {
        stubs: Some(&committed),
        module_stubs: &stubs,
        prelude: "",
    };
    let lost = render_with(&mut checker, "math.sqrt(4)\n", &without);
    assert_snapshot!(lost.unwrap(), @"main.py:1:1: error[unresolved-reference] Name `math` used when not defined");

    let prelude = scan_imports(committed.source_code).prelude;
    let with = TypeCheckContext {
        prelude: &prelude,
        ..without
    };
    let ok = render_with(&mut checker, "math.sqrt(4)\nawait plus(a=1, b=2)\n", &with);
    assert!(ok.is_none(), "the prelude should bind `math` and `plus`: {ok:#?}");
    // Diagnostics retain the snippet's original line numbers.
    let wrong = render_with(&mut checker, "x = 1\nmath.sqrt('4')\n", &with);
    assert_snapshot!(wrong.unwrap(), @r#"main.py:2:11: error[invalid-argument-type] Argument to function `sqrt` is incorrect: Expected `SupportsFloat | SupportsIndex`, found `Literal["4"]`"#);
}

/// Replaying imports drops `# type: ignore`; suppress the resulting diagnostics while keeping names bound.
/// Imports committed with type checking skipped also remain accepted.
#[test]
fn an_unresolved_import_in_the_prelude_is_not_reported_again() {
    let committed = SourceFile::new("import requests\n", "repl_type_stubs.pyi");
    let prelude = scan_imports("import requests  # type: ignore\n").prelude;
    assert_eq!(prelude, "import requests\n");
    let context = TypeCheckContext {
        stubs: Some(&committed),
        module_stubs: &[],
        prelude: &prelude,
    };
    let mut checker = TypeChecker::default();
    let ok = render_with(&mut checker, "x = 1\nrequests.get('/')\n", &context);
    assert!(ok.is_none(), "the prelude's own diagnostics must not surface: {ok:#?}");
    // The snippet's own unresolved imports must still be reported.
    let wrong = render_with(&mut checker, "x = 1\nimport requests\n", &context);
    assert_snapshot!(wrong.unwrap(), @"main.py:2:8: error[import-not-found] Cannot resolve imported module `requests`");
}

/// The injected lines must not push a snippet's leading `__future__` imports off the top of the file.
#[test]
fn leading_future_imports_stay_first_behind_the_prelude() {
    let context = TypeCheckContext {
        stubs: None,
        module_stubs: &[],
        prelude: "import math\n",
    };
    let mut checker = TypeChecker::default();
    let future = "from __future__ import annotations\n";
    let ok = render_with(
        &mut checker,
        &format!("\"\"\"doc\"\"\"\n{future}math.sqrt(4)\n"),
        &context,
    );
    assert!(ok.is_none(), "a leading directive is still first: {ok:#?}");
    // Diagnostics keep the snippet's own positions.
    let wrong = render_with(&mut checker, &format!("{future}math.sqrt('4')\n"), &context);
    assert_snapshot!(wrong.unwrap(), @r#"main.py:2:11: error[invalid-argument-type] Argument to function `sqrt` is incorrect: Expected `SupportsFloat | SupportsIndex`, found `Literal["4"]`"#);
    // A directive after other code is still an error, as it is at runtime.
    let late = render_with(&mut checker, &format!("x = 1\n{future}"), &context);
    assert_snapshot!(late.unwrap(), @"main.py:2:1: error[invalid-syntax] __future__ imports must be at the top of the file");
    // A relative `.__future__` is an ordinary import, so a directive after it is late.
    let relative = render_with(
        &mut checker,
        &format!("from .__future__ import annotations  # ty: ignore[import-not-found]\n{future}"),
        &context,
    );
    assert_snapshot!(relative.unwrap(), @"main.py:2:1: error[invalid-syntax] __future__ imports must be at the top of the file");
}

#[test]
fn top_level_names_lists_what_stubs_bind() {
    let source = "\
import os.path, json as j
from tools import add, sub as minus
def time() -> int: ...
class Clock: ...
limit: int
zone = 'UTC'
type Pair = tuple[int, int]
if limit:
    hidden = 1
";
    let names: Vec<String> = top_level_names(source).into_iter().collect();
    assert_eq!(
        names,
        ["Clock", "Pair", "add", "j", "limit", "minus", "os", "time", "zone"]
    );
    assert!(top_level_names("def (").is_empty());
}

/// Module-level branches may bind globals; function and class imports only bind locally.
#[test]
fn scan_imports_keeps_aliases_and_drops_the_rest() {
    let source = "\
from __future__ import annotations
import math, json as j
from tools import add, sub as minus
from . import sibling
x = 1
def f():
    import re
    return re
class C:
    import re as class_re
if x:
    import os
else:
    import sys
for _ in ():
    import time
try:
    import fast
except ImportError:
    import slow as fast
finally:
    import datetime
with open('f'):
    import random
match x:
    case 1:
        import asyncio
";
    let imports = scan_imports(source);
    assert_snapshot!(imports.prelude, @r"
    import math, json as j
    from tools import add, sub as minus
    import os
    import sys
    import time
    import fast
    import slow as fast
    import datetime
    import random
    import asyncio
    ");
    let modules: Vec<_> = imports.modules.iter().map(|module| module.name.as_str()).collect();
    assert_eq!(
        modules,
        [
            "math", "json", "tools", "os", "sys", "time", "fast", "slow", "datetime", "random", "asyncio"
        ]
    );
    assert_eq!(scan_imports("x = (\n"), SnippetImports::default());

    // Dotted imports share their top-level module's first import location.
    let imports = scan_imports("import a.b\nfrom a.c import d\nimport a\n");
    assert_eq!(imports.modules.len(), 1);
    let ImportedModule { name, range } = &imports.modules[0];
    assert_eq!(name, "a");
    assert_eq!(&"import a.b\nfrom a.c import d\nimport a\n"[*range], "import a.b");
}

#[test]
fn module_stub_names_are_validated() {
    let stub = |name: &str| ModuleStub::new(name, "").map(|_| ()).unwrap_err();
    assert_eq!(stub("1tools"), ModuleStubError::InvalidName("1tools".to_owned()));
    assert_eq!(stub("class"), ModuleStubError::InvalidName("class".to_owned()));
    assert_eq!(stub("a.1b"), ModuleStubError::InvalidName("a.1b".to_owned()));
    assert_eq!(stub("a."), ModuleStubError::InvalidName("a.".to_owned()));
    assert_eq!(stub("json"), ModuleStubError::ReservedName("json".to_owned()));
    assert_eq!(stub("json.decoder"), ModuleStubError::ReservedName("json".to_owned()));
    assert_eq!(stub("builtins"), ModuleStubError::ReservedName("builtins".to_owned()));
    assert_snapshot!(stub("a.1b").to_string(), @r#"module name "a.1b" is not a valid identifier"#);
    assert_snapshot!(stub("json").to_string(), @r#"module "json" is provided by the sandbox or its type checker and cannot be replaced"#);
    assert_eq!(ModuleStub::new("stripe", "x: int\n").unwrap().module(), "stripe");
    // Only top-level names are reserved.
    assert_eq!(ModuleStub::new("stripe.json", "").unwrap().module(), "stripe.json");
}

/// Missing ancestors become empty packages; submodule members stay separate from parent members.
#[test]
fn dotted_module_stubs_form_a_package() {
    let stubs = [
        ModuleStub::new("pkg", "VERSION: int\n").unwrap(),
        ModuleStub::new("pkg.tools", "def add(a: int, b: int) -> int: ...\n").unwrap(),
        ModuleStub::new("bare.sub", "x: str\n").unwrap(),
    ];
    let context = TypeCheckContext {
        module_stubs: &stubs,
        ..TypeCheckContext::default()
    };
    let mut checker = TypeChecker::default();
    let code = "import pkg.tools\nfrom pkg.tools import add\nfrom pkg import tools, VERSION\nimport bare.sub\n[pkg.tools.add(1, 2), add(3, 4), tools.add(5, 6), VERSION, bare.sub.x]\n";
    let ok = render_with(&mut checker, code, &context);
    assert!(ok.is_none(), "the package stubs should resolve: {ok:#?}");
    let wrong = render_with(&mut checker, "from pkg.tools import add\nadd('x', 2)\n", &context);
    assert_snapshot!(wrong.unwrap(), @r#"main.py:2:5: error[invalid-argument-type] Argument to function `add` is incorrect: Expected `int`, found `Literal["x"]`"#);
    let unresolved = render_with(&mut checker, "from pkg import add\n", &context);
    assert_snapshot!(unresolved.unwrap(), @"main.py:1:17: error[missing-module-member] Module `pkg` has no member `add`");
}

/// Host stubs must not shadow the checker's vendored typeshed definitions.
#[test]
fn reserved_names_cover_the_vendored_typeshed() {
    let versions = monty_typeshed::file_system()
        .read_to_string("stdlib/VERSIONS")
        .expect("the vendored typeshed lists its modules");
    for line in versions.lines() {
        let entry = line.split('#').next().unwrap_or_default().trim();
        let Some((module, _)) = entry.split_once(':') else {
            continue;
        };
        let top_level = module.split('.').next().unwrap_or_default();
        assert!(
            SANDBOX_MODULE_NAMES.contains(&top_level) || CHECKER_MODULE_NAMES.contains(&top_level),
            "typeshed module {top_level} is missing from SANDBOX_MODULE_NAMES and CHECKER_MODULE_NAMES"
        );
    }
    // Keep runtime and checker-only reservations separate.
    for name in CHECKER_MODULE_NAMES {
        assert!(!SANDBOX_MODULE_NAMES.contains(name), "{name} is in both lists");
    }
}

#[test]
fn bisect_star_import_exports_the_public_functions() {
    let code = "\
from bisect import *
assert bisect_left([1, 2], 2) == 1
assert bisect_right([1, 2], 2) == 2
assert bisect([1, 2], 2) == 2
insort_left([1, 2], 2)
insort_right([1, 2], 2)
insort([1, 2], 2)
";
    assert!(check(code, "main.py").is_none());
}

#[test]
fn bisect_does_not_declare_runtime_all_metadata() {
    let diagnostics = check_concise("import bisect\nbisect.__all__", "main.py").expect("__all__ is absent at runtime");
    assert_snapshot!(diagnostics, @"main.py:2:1: error[missing-attribute] Module `bisect` has no member `__all__`");
}

#[test]
fn errno_constants_and_reverse_lookup_type_check() {
    let code = r"
from collections.abc import Mapping
from errno import EACCES, EHWPOISON, errorcode
from typing import assert_type

assert_type(EHWPOISON, int)
assert_type(errorcode, Mapping[int, str])
assert_type(errorcode[EACCES], str)
assert_type(errorcode.get(EACCES), str | None)
";
    assert_eq!(check_concise(code, "main.py"), None);
}

/// The bundled `pydantic` stub covers `TypeAdapter` and `ValidationError`, so
/// code using them type-checks, and a misuse is reported.
#[test]
fn pydantic_stub() {
    let code = "\
from pydantic import PydanticSchemaGenerationError, PydanticUserError, TypeAdapter, ValidationError

adapter = TypeAdapter(list[int])
PydanticUserError('message', code=None)
PydanticSchemaGenerationError('message')
try:
    values = adapter.validate_python(['1', 2], experimental_allow_partial=False)
    adapter.validate_json('[1, 2]', experimental_allow_partial='off')
except ValidationError as exc:
    count = exc.error_count()
    details = exc.errors(include_url=False)
    text = exc.json(indent=2)
    print(exc.title)
    ";
    assert!(check(code, "main.py").is_none());

    let code = "\
from pydantic import PydanticSchemaGenerationError, PydanticUserError, TypeAdapter

adapter = TypeAdapter(int)
adapter.validate(1)
PydanticUserError('message')
PydanticSchemaGenerationError()
    ";
    let error_diagnostics = check_concise(code, "main.py").expect("expected type errors");
    assert_snapshot!(error_diagnostics, @"
    main.py:4:1: error[missing-attribute] Object of type `TypeAdapter[int]` has no attribute `validate`
    main.py:5:1: error[missing-argument] No argument provided for required parameter `code` of `PydanticUserError.__init__`
    main.py:6:1: error[missing-argument] No argument provided for required parameter `message` of `PydanticSchemaGenerationError.__init__`
    ");
}

#[test]
fn memoryview_builtin_types() {
    let source = "from typing import Any, assert_type\na = bytearray(b'abc')\nv = memoryview(a)\nassert_type(v, memoryview[int])\nassert_type(v.tolist(), Any)\nv[0] = 65\nv.release()";
    assert!(check(source, "main.py").is_none());
}

#[test]
fn memoryview_numeric_cast_types() {
    let source = "from typing import Any, assert_type\nv = memoryview(bytearray(8))\nassert_type(v.cast('Q'), memoryview[int])\nassert_type(v.cast('N').tolist(), Any)\nassert_type(v.cast('e'), memoryview[float])\nassert_type(v.cast('@?'), memoryview[bool])\nv.cast('H', shape=[2, 2])[1, 1] = 5";
    assert!(check(source, "main.py").is_none());
}

#[test]
fn bytearray_supported_surface() {
    let valid = check(
        "from typing import assert_type\na = bytearray(b'abc')\na.append(1)\na[0] = 2\na[:] = b'x'\nassert_type(a % (), bytearray)\nb''.join([memoryview(bytearray(8)).cast('d')])\n",
        "main.py",
    );
    assert!(valid.is_none(), "{valid:?}");
    for expression in [
        "del a[0]",
        "a.__buffer__(0)",
        "a.__release_buffer__(memoryview(a))",
        "a.__alloc__()",
    ] {
        let source = format!("a = bytearray()\n{expression}");
        let diagnostics = check_concise(&source, "main.py").expect("expected unsupported API diagnostic");
        let rule = if expression.starts_with("del ") {
            "not-subscriptable"
        } else {
            "missing-attribute"
        };
        assert!(diagnostics.contains(rule), "{expression}: {diagnostics}");
    }
}

#[test]
fn native_buffer_consumers_and_scalar_types() {
    let source = r"
from typing import Any, assert_type
import base64
import binascii
import hashlib
owner = bytearray(8)
view = memoryview(owner).cast('d')
assert_type(view.tolist(), Any)
assert_type(view.toreadonly(), memoryview[float])
assert_type(memoryview(object=owner).tobytes(order=None), bytes)
assert_type(memoryview(owner).cast('Zf'), memoryview[complex])
assert_type(memoryview(bytearray(16)).cast('@Zd')[0], complex)
assert_type(int(memoryview(b'123')), int)
assert_type(memoryview(owner).cast('c').tolist(), Any)
assert_type(memoryview(owner).cast('?').toreadonly(), memoryview[bool])
assert_type(hashlib.sha256(view).digest(), bytes)
hashlib.sha256().update(owner)
assert_type(hashlib.blake2b(view, key=owner, salt=view, person=owner).digest(), bytes)
assert_type(hashlib.pbkdf2_hmac('sha256', owner, view, 2), bytes)
assert_type(base64.b64encode(view, altchars=bytearray(b'-_')), bytes)
assert_type(base64.b64decode(memoryview(b'AAAA')), bytes)
assert_type(binascii.hexlify(owner, sep=b':'), bytes)
assert_type(binascii.crc32(view), int)
";
    assert!(check(source, "main.py").is_none());
    for expression in [
        "hashlib.sha256('text')",
        "binascii.hexlify(owner, sep=owner)",
        "view.__buffer__(0)",
        "view.__release_buffer__(view)",
    ] {
        let code =
            format!("import hashlib\nimport binascii\nowner = bytearray()\nview = memoryview(owner)\n{expression}");
        let diagnostics = check_concise(&code, "main.py").expect("expected invalid buffer diagnostic");
        let rule = if expression.starts_with("view.") {
            "missing-attribute"
        } else {
            "invalid-argument-type"
        };
        assert!(diagnostics.contains(rule), "{expression}: {diagnostics}");
    }
}

#[test]
fn memoryview_zero_dimensional_ellipsis_types() {
    let source = "from typing import assert_type\nv = memoryview(bytearray(8)).cast('d', [])\nassert_type(v[...], memoryview[float])\nv[...] = 1.25\nassert_type(v[()], float)";
    let result = check(source, "main.py");
    assert!(result.is_none(), "{result:?}");
}

#[test]
fn buffer_sequence_consumer_types() {
    let source = "import bisect\nimport random\nfrom typing import assert_type\na = bytearray([1, 3])\nbisect.insort(a, 2)\nbisect.insort_left(a, 2, key=lambda x: x)\nassert_type(bisect.bisect(memoryview(a), 2), int)\nassert_type(random.sample(a, 1), list[int])\nassert_type(random.sample(memoryview(a), 1), list[int])\nrandom.Random(a).seed(a)";
    let result = check(source, "main.py");
    assert!(result.is_none(), "{result:?}");
}

#[test]
fn native_buffer_shuffle_types() {
    let source = "import random\na = bytearray([1, 2, 3, 4])\nrandom.shuffle(a)\nrandom.Random(3).shuffle(memoryview(a).cast('H'))";
    let result = check(source, "main.py");
    assert!(result.is_none(), "{result:?}");
    let diagnostics =
        check_concise("import random\nrandom.shuffle(b'abc')", "main.py").expect("immutable bytes rejected");
    assert!(diagnostics.contains("invalid-argument-type"), "{diagnostics}");
}

#[test]
fn memoryview_tolist_all_shapes() {
    let source = "from typing import Any, assert_type\nv = memoryview(bytearray(8)).cast('d')\nassert_type(v.tolist(), Any)\nassert_type(v.cast('B').cast('d', []).tolist(), Any)\nassert_type(memoryview(bytearray(8)).cast('B', [2, 4]).tolist(), Any)";
    assert!(check(source, "main.py").is_none());
}
