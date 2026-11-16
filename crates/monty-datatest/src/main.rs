//! Data-driven test harness: runs every Python file in
//! `crates/monty/test_cases/` against both Monty and CPython (via pyo3) and
//! compares the results. Run via `make test-cases`; see `AGENTS.md` for the
//! test-case file conventions. `make test-cpython` type-checks and runs
//! selected upstream CPython suites.

#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(windows)]
use std::os::windows::fs::symlink_file;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    convert::Infallible,
    env,
    error::Error,
    ffi::CString,
    fmt,
    fs::{self, canonicalize},
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    process, str,
    sync::{
        Arc, LazyLock, Mutex, OnceLock, PoisonError,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

use ahash::AHashMap;
// only the dump round-trip needs these, and it is skipped under memory-model-checks
#[cfg(not(feature = "memory-model-checks"))]
use monty::{Dump, MontyRepl, Session, SessionRef, dump};
use monty::{MontyRun, RunProgress};
use monty_fixture::{Header, Interpreter};
use monty_fs::{MountCallOutcome, MountMode, MountTable, OverlayState};
use monty_types::{
    CallArgs, CompileOptions, ExcType, ExtFunctionResult, FileMode, IMPORT_CALL, MontyException, MontyFileHandle,
    MontyObject, MontyType, MontyUuid, NameLookupResult, OsFunctionCall, OsPolicy, PrintWriter, ResourceLimits,
    ResourceTracker, SandboxTimeZone, TypeHintsTarget, dir_stat, file_stat, find_module_file,
    scan::{EntryInfo, Listing, ScanSource, collect_scan},
};
use pyo3::{exceptions::PyImportError, prelude::*, types::PyDict};
use similar::TextDiff;

#[cfg(feature = "cpython-tests")]
mod stdlib_suite;
#[cfg(feature = "cpython-tests")]
use stdlib_suite::{
    STDLIB_TESTS_DIR, run_test_cases_cpython_stdlib, run_test_cases_monty_stdlib, run_type_check_stdlib, suite_pattern,
};

const SCRIPTS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts");
const TEST_CASES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../monty/test_cases");
const WORKSPACE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const TEST_CASES_RELATIVE_DIR: &str = "crates/monty/test_cases";

static CANONICAL_WS_DIR: LazyLock<PathBuf> =
    LazyLock::new(|| canonicalize(WORKSPACE_ROOT).expect("Failed to canonicalize workspace root"));

/// Older CPython patches lack the float-precision overflow checks our fixtures exercise.
static CPYTHON_VERSION_CHECK: LazyLock<Result<(), String>> = LazyLock::new(|| {
    Python::attach(|py| {
        let version = py.version_info();
        if version >= (3, 14, 8) {
            Ok(())
        } else {
            Err(format!(
                "CPython fixture tests require Python 3.14.8 or newer; linked interpreter is {}.{}.{}. \
                 Rebuild with PYO3_PYTHON=/path/to/python3.14 cargo run -p monty-datatest. \
                 Use a current 3.14 interpreter; older patches lack the float-precision overflow checks.",
                version.major, version.minor, version.patch,
            ))
        }
    })
});

/// Recursion limit for test execution.
///
/// Used for both Monty and CPython tests. CPython needs ~5 extra frames
/// for runpy overhead, which is added in run_file_and_get_traceback.
///
/// NOTE this value is chosen to avoid both:
/// * other recursion errors in python (if it's too low)
/// * and, stack overflows in debug rust (if it's too high)
const TEST_RECURSION_LIMIT: usize = 50;

/// The `ResourceLimits` applied to every datatest run when the fixture's header
/// omits `gc-interval`.
///
/// Caps recursion at `TEST_RECURSION_LIMIT` and otherwise leaves limits at their
/// builder defaults. Fixtures that need a tighter recursion ceiling call
/// `sys.setrecursionlimit(N)` at the top — that hook is available on both
/// Monty (under `test-hooks`) and CPython, so it works symmetrically.
///
/// The underlying default GC interval is `GC_INTERVAL` in
/// `crates/monty/src/heap/mod.rs`, which is 1 under `memory-model-checks` and
/// `monty_types::DEFAULT_GC_INTERVAL` (100_000) otherwise — tests that need a larger value to stay within the
/// timeout opt into it via `gc-interval = <N>`.
fn default_test_limits() -> ResourceLimits {
    ResourceLimits::default().max_recursion_depth(TEST_RECURSION_LIMIT)
}

/// Builds a `MontyRun` with production-default [`CompileOptions`] so fixtures
/// exercise the same bytecode real embedders run. Fixtures with a *failing*
/// assert whose message diverges from CPython can't live in `test_cases/` —
/// they belong in `crates/monty/tests/assert_messages.rs`.
fn new_monty_run(code: &str, test_name: &str, config: &TestConfig) -> Result<MontyRun, MontyException> {
    MontyRun::new(code.to_owned(), test_name, vec![], CompileOptions::default())
        .map(|run| run.with_os_policy(config.os_policy.clone()))
}

/// How to run one test case, derived from its `# /// monty` header (see `monty_fixture::Header`
/// for the keys). Without a header, the case runs on both interpreters in standard mode.
///
/// `xfail` is strict: a case marked to fail on an interpreter is an error if it passes there.
#[derive(Debug, Clone)]
#[expect(clippy::struct_excessive_bools)]
struct TestConfig {
    /// When true, test is expected to fail on Monty (strict xfail).
    xfail_monty: bool,
    /// When true, test is expected to fail on CPython (strict xfail).
    xfail_cpython: bool,
    /// When true, use MontyRun with external function support instead of MontyRun.
    iter_mode: bool,
    /// When true, wrap code in async context for CPython execution.
    /// Used for tests with top-level await which Monty supports but CPython doesn't.
    async_mode: bool,
    /// When true, create a temporary directory with a known structure and mount it.
    /// For Monty: mounted at `/mnt` with `OverlayMemory` mode.
    /// For CPython: passed as real path. `root` variable injected into both.
    mount_fs: bool,
    /// When true, skip CPython test on Windows. Used for tests that rely on POSIX
    /// path semantics (e.g. pathlib tests using `/` paths) which are correct for
    /// Monty's always-POSIX sandbox but behave differently on Windows CPython.
    skip_cpython_windows: bool,
    /// The case asserts behavior specific to CPython's `_decimal` accelerator.
    cpython_requires_decimal: bool,
    /// When true, seed CPython globals with script-style `__name__ = '__main__'`.
    /// This is intentionally opt-in because doing it globally changes CPython's
    /// function error messages to include `__main__.` qualifiers.
    cpython_main_module: bool,
    /// Resource limits applied to this test's Monty run. Defaults to
    /// `default_test_limits()`; the header's `gc-interval` overrides
    /// the interval in `parse_fixture`. The recursion ceiling is tightened from the
    /// fixture itself via `sys.setrecursionlimit(N)` (works on both Monty
    /// under `test-hooks` and CPython), so neither runner needs a special
    /// header key for it.
    limits: ResourceLimits,
    /// Session policies for this test's Monty run; the header's `timezone`
    /// sets the zone, which `cpython_timezone` mirrors onto `TZ`.
    os_policy: OsPolicy,
    /// The zone the header's `timezone` named, for the CPython side and the
    /// Windows skip. `None` leaves both sides on their default.
    timezone: Option<String>,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            xfail_monty: false,
            xfail_cpython: false,
            iter_mode: false,
            async_mode: false,
            mount_fs: false,
            skip_cpython_windows: false,
            cpython_requires_decimal: false,
            cpython_main_module: false,
            limits: default_test_limits(),
            os_policy: OsPolicy::default(),
            timezone: None,
        }
    }
}

/// Represents the expected outcome of a test fixture
#[derive(Debug, Clone)]
enum Expectation {
    /// Expect exception (parse-time or runtime) with specific message
    Raise(String),
    /// Expect successful execution, check py_str() output
    ReturnStr(String),
    /// Expect successful execution, check py_repr() output
    Return(String),
    /// Expect successful execution, check py_type() output
    ReturnType(String),
    /// Expect successful execution, check ref counts of named variables.
    /// Only used when `ref-count-return` feature is enabled; skipped otherwise.
    RefCounts(#[cfg_attr(not(feature = "ref-count-return"), expect(dead_code))] AHashMap<String, usize>),
    /// Expect exception with full traceback comparison.
    /// The expected traceback string should match exactly between Monty and CPython.
    Traceback(String),
    /// Expect successful execution without raising an exception (no return value check).
    /// Used for tests that rely on asserts or just verify code runs.
    NoException,
}

impl Expectation {
    /// Returns the expected value string
    fn expected_value(&self) -> &str {
        match self {
            Self::Raise(s) | Self::ReturnStr(s) | Self::Return(s) | Self::ReturnType(s) | Self::Traceback(s) => s,
            Self::RefCounts(_) | Self::NoException => "",
        }
    }
}

/// Parse a Python fixture file into code, expected outcome, and test configuration.
///
/// The file may open with a `# /// monty` header, read by `monty_fixture::Header::parse`.
///
/// The file may have an expectation comment as the LAST line:
/// - `# Raise=ExceptionType('message')` - Exception (parse-time or runtime)
/// - `# Return.str=value` - Check py_str() output
/// - `# Return=value` - Check py_repr() output
/// - `# Return.type=typename` - Check py_type() output
/// - `# ref-counts={'var': count, ...}` - Check ref counts of named heap variables
///
/// Or a traceback expectation as a triple-quoted string at the end (uses actual test filename):
/// ```text
/// """TRACEBACK:
/// Traceback (most recent call last):
///   File "my_test.py", line 4, in <module>
///     foo()
/// ValueError: message
/// """
/// ```
///
/// If no expectation comment is present, the test just verifies the code runs without exception.
///
/// Panics on a malformed header: headers are author-controlled, so that's a test bug.
fn parse_fixture(content: &str) -> (String, Expectation, TestConfig) {
    let lines: Vec<&str> = content.lines().collect();

    assert!(!lines.is_empty(), "Empty fixture file");

    let header = Header::parse(content).unwrap_or_else(|err| panic!("invalid `# /// monty` header: {err}"));
    let mut config = TestConfig {
        xfail_monty: header.xfails(Interpreter::Monty),
        xfail_cpython: header.xfails(Interpreter::Cpython),
        iter_mode: header.call_external || header.mount_fs,
        async_mode: header.run_async,
        mount_fs: header.mount_fs,
        skip_cpython_windows: header.skip_cpython_windows,
        cpython_requires_decimal: header.cpython_requires_decimal,
        cpython_main_module: header.cpython_main_module,
        ..Default::default()
    };
    // Overrides one field, keeping the standard test recursion cap; the recursion
    // ceiling is tightened from Python instead, via `sys.setrecursionlimit(N)`.
    if let Some(interval) = header.gc_interval {
        config.limits.gc_interval = Some(interval);
    }
    if let Some(name) = header.timezone {
        config.os_policy.timezone =
            SandboxTimeZone::named(&name).unwrap_or_else(|e| panic!("invalid timezone {name:?}: {e}"));
        config.timezone = Some(name);
    }

    // Check for TRACEBACK expectation (triple-quoted string at end of file)
    // Format: """TRACEBACK:\n...\n"""
    if let Some((code, traceback)) = parse_traceback_expectation(content) {
        return (code, Expectation::Traceback(traceback), config);
    }

    // Get the last line and check if it's an expectation comment
    let last_line = lines.last().unwrap();

    // Parse expectation from comment line if present
    // Note: Check more specific patterns first (Return.str, Return.type, ref-counts) before general Return
    let (expectation, code_lines) = if let Some(expected) = last_line.strip_prefix("# ref-counts=") {
        (
            Expectation::RefCounts(parse_ref_counts(expected)),
            &lines[..lines.len() - 1],
        )
    } else if let Some(expected) = last_line.strip_prefix("# Return.str=") {
        (Expectation::ReturnStr(expected.to_string()), &lines[..lines.len() - 1])
    } else if let Some(expected) = last_line.strip_prefix("# Return.type=") {
        (Expectation::ReturnType(expected.to_string()), &lines[..lines.len() - 1])
    } else if let Some(expected) = last_line.strip_prefix("# Return=") {
        (Expectation::Return(expected.to_string()), &lines[..lines.len() - 1])
    } else if let Some(expected) = last_line.strip_prefix("# Raise=") {
        (Expectation::Raise(expected.to_string()), &lines[..lines.len() - 1])
    } else {
        // No expectation comment - just run and check it doesn't raise
        (Expectation::NoException, &lines[..])
    };

    // The header stays in the code, so traceback line numbers match the file
    let code = code_lines.join("\n");

    (code, expectation, config)
}

/// Parses a TRACEBACK expectation from the end of a fixture file.
///
/// Looks for a triple-quoted string starting with `"""TRACEBACK:` at the end of the file.
/// Returns `Some((code, expected_traceback))` if found, `None` otherwise.
///
/// The traceback string should contain the full expected output including the
/// "Traceback (most recent call last):" header and the exception line.
fn parse_traceback_expectation(content: &str) -> Option<(String, String)> {
    const MARKER: &str = "\"\"\"\nTRACEBACK:\n";

    // Normalize \r\n to \n so this works on Windows where git may check out
    // files with CRLF line endings.
    let content = content.replace("\r\n", "\n");

    // Find the TRACEBACK marker
    let marker_pos = content.find(MARKER)?;

    // Extract the code before the marker
    let code_part = &content[..marker_pos];
    let lines: Vec<&str> = code_part.lines().collect();
    let code = lines.join("\n").trim_end().to_string();

    // Extract the traceback content between the markers
    let after_marker = &content[marker_pos + MARKER.len()..];

    // Find the closing triple quotes (preceded by newline)
    let end_pos = after_marker.find("\n\"\"\"")?;
    let traceback_content = &after_marker[..end_pos];

    Some((code, traceback_content.to_string()))
}

/// Parses the ref-counts format: {'var': count, 'var2': count2}
///
/// Supports both single and double quotes for variable names.
/// Example: {'x': 2, 'y': 1} or {"x": 2, "y": 1}
fn parse_ref_counts(s: &str) -> AHashMap<String, usize> {
    let mut counts = AHashMap::new();
    let trimmed = s.trim().trim_start_matches('{').trim_end_matches('}');
    for pair in trimmed.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let parts: Vec<&str> = pair.split(':').collect();
        assert!(
            parts.len() == 2,
            "Invalid ref-counts pair format: {pair}. Expected 'name': count"
        );
        let name = parts[0].trim().trim_matches('\'').trim_matches('"');
        let count: usize = parts[1]
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("Invalid ref count value: {}", parts[1]));
        counts.insert(name.to_string(), count);
    }
    counts
}

// Shared CPython-side fixtures (external function implementations for iter
// mode tests) live in `scripts/test_fixtures.py`. The module is imported once via pyo3
// (cached in `sys.modules`) and its `exported_globals` dict is merged into
// each CPython test's globals — see `import_shared_test_globals`.

/// Creates a temporary directory with a known structure for `mount-fs` tests.
///
/// The directory layout is:
/// ```text
/// tmpdir/
///   hello.txt          -> "hello world\n"
///   empty.txt          -> ""
///   data.bin           -> b"\x00\x01\x02\x03"
///   subdir/
///     nested.txt       -> "nested content"
///     deep/
///       file.txt       -> "deep file"
///       dangling       -> symlink to the missing "missing" (where the host allows symlinks)
///   readonly.txt       -> "readonly content"
/// ```
fn create_mount_fs_tempdir() -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("failed to create temp dir for mount-fs test");
    let p = dir.path();

    fs::write(p.join("hello.txt"), "hello world\n").unwrap();
    fs::write(p.join("empty.txt"), "").unwrap();
    fs::write(p.join("data.bin"), b"\x00\x01\x02\x03").unwrap();
    fs::create_dir_all(p.join("subdir/deep")).unwrap();
    fs::write(p.join("subdir/nested.txt"), "nested content").unwrap();
    fs::write(p.join("subdir/deep/file.txt"), "deep file").unwrap();
    fs::write(p.join("readonly.txt"), "readonly content").unwrap();
    dangling_symlink("missing", &p.join("subdir/deep/dangling"));

    dir
}

/// Creates a file symlink to a target that does not exist, so cases can tell
/// `lexists` from `exists`. Windows refuses symlinks without Developer Mode
/// or elevation, so a failure leaves the link absent and the cases skip it by
/// checking `os.path.islink` first.
fn dangling_symlink(target: &str, link: &Path) {
    #[cfg(unix)]
    let _ = symlink(target, link);
    #[cfg(windows)]
    let _ = symlink_file(target, link);
}

/// Pre-imports Python modules that can cause race conditions during parallel test execution.
///
/// Python's import machinery isn't fully thread-safe during module initialization.
/// When multiple tests try to import modules like `typing` or `dataclasses` simultaneously,
/// one thread may see a partially initialized module, causing `AttributeError`.
///
/// This function must be called once before any parallel test execution to ensure
/// all relevant modules are fully initialized.
pub(crate) fn ensure_python_modules_imported() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        Python::attach(|py| {
            // Upstream tests launch child interpreters through sys.executable.
            // Embedded CPython can initialize it to the datatest binary.
            if let Some(executable) = option_env!("MONTY_TEST_PYTHON") {
                py.import("sys")
                    .and_then(|sys| sys.setattr("executable", executable))
                    .expect("failed to set the CPython executable");
            }

            // Import modules that are used by test_fixtures.py and can cause race conditions.
            // The order matters: import dependencies first.
            py.import("typing").expect("Failed to import typing");
            py.import("dataclasses").expect("Failed to import dataclasses");
            py.import("pathlib").expect("Failed to import pathlib");
            py.import("stat").expect("Failed to import stat");
            py.import("asyncio").expect("Failed to import asyncio");
            py.import("traceback").expect("Failed to import traceback");
            add_site_packages(py);

            // Also pre-import `test_fixtures` once so its module-level
            // code (dataclass definitions, `os.environ` monkey-patch) runs
            // before any test thread races on it. Per-test injection then
            // just reads the cached `exported_globals` attribute — see
            // `import_shared_test_globals`.
            import_shared_test_globals(py);
        });
    });
}

/// Appends the dev virtualenv's `site-packages` to CPython's `sys.path`, so cases can
/// `import pydantic` there. The embedded interpreter is the one pyo3 linked, not the
/// virtualenv's, so the packages `uv sync` installs are otherwise invisible to it. The
/// virtualenv is `VIRTUAL_ENV` when set, else `.venv` in the workspace root; a missing
/// `site-packages` is a setup error (`make install-py`).
fn add_site_packages(py: Python<'_>) {
    let venv = env::var_os("VIRTUAL_ENV").map_or_else(|| CANONICAL_WS_DIR.join(".venv"), PathBuf::from);
    let venv = venv.to_str().expect("virtualenv path is not UTF-8");
    let vars = PyDict::new(py);
    vars.set_item("base", venv).expect("failed to build sysconfig vars");
    vars.set_item("platbase", venv).expect("failed to build sysconfig vars");
    let kwargs = PyDict::new(py);
    kwargs.set_item("vars", vars).expect("failed to build sysconfig kwargs");
    let path: String = py
        .import("sysconfig")
        .and_then(|sysconfig| sysconfig.call_method("get_path", ("purelib", "venv"), Some(&kwargs)))
        .and_then(|path| path.extract())
        .expect("sysconfig.get_path failed");
    assert!(
        Path::new(&path).is_dir(),
        "the CPython side needs the dev virtualenv's {path}: run `make install-py`"
    );
    py.import("sys")
        .and_then(|sys| sys.getattr("path"))
        .and_then(|sys_path| sys_path.call_method1("append", (path,)))
        .expect("Failed to add site-packages to sys.path");
}

/// Result from dispatching an external function call.
///
/// Distinguishes between synchronous calls (return immediately) and
/// asynchronous calls (return a future that needs later resolution), and
/// further splits async calls into success and failure variants so the
/// harness can exercise both `ExtFunctionResult::Return` and
/// `ExtFunctionResult::Error` resolution paths for external futures.
enum DispatchResult {
    /// Synchronous result - pass directly to `state.run()`.
    Sync(ExtFunctionResult),
    /// Asynchronous call - use `state.run_pending()` and resolve later
    /// with `ExtFunctionResult::Return(value)`.
    Async(MontyObject),
    /// Asynchronous call that fails - use `state.run_pending()` and
    /// resolve later with `ExtFunctionResult::Error(exception)`.
    AsyncFail(MontyException),
}

/// Dispatches an external function call to the appropriate test implementation.
///
/// Returns `DispatchResult::Sync` for synchronous calls or `DispatchResult::Async`
/// for coroutine calls that should use `run_pending()`.
///
/// # Panics
/// Panics if the function name is unknown or arguments are invalid types.
fn dispatch_external_call(name: &str, call: &CallArgs, registry: &mut FixtureRegistry) -> DispatchResult {
    let args: Vec<MontyObject> = call.args().map(|arg| arg.to_owned()).collect();
    match name {
        "add_ints" => {
            assert!(args.len() == 2, "add_ints requires 2 arguments");
            let a = i64::try_from(&args[0]).expect("add_ints: first arg must be int");
            let b = i64::try_from(&args[1]).expect("add_ints: second arg must be int");
            DispatchResult::Sync(MontyObject::int(a + b).into())
        }
        "concat_strings" => {
            assert!(args.len() == 2, "concat_strings requires 2 arguments");
            let a = String::try_from(&args[0]).expect("concat_strings: first arg must be str");
            let b = String::try_from(&args[1]).expect("concat_strings: second arg must be str");
            DispatchResult::Sync(MontyObject::string(a + &b).into())
        }
        "return_value" => {
            assert!(args.len() == 1, "return_value requires 1 argument");
            DispatchResult::Sync(args.into_iter().next().unwrap().into())
        }
        "get_list" => {
            assert!(args.is_empty(), "get_list requires no arguments");
            DispatchResult::Sync(
                MontyObject::list([MontyObject::int(1), MontyObject::int(2), MontyObject::int(3)]).into(),
            )
        }
        "raise_error" => {
            // raise_error(exc_type: str, message: str) -> raises exception
            assert!(args.len() == 2, "raise_error requires 2 arguments");
            let exc_type_str = String::try_from(&args[0]).expect("raise_error: first arg must be str");
            let message = String::try_from(&args[1]).expect("raise_error: second arg must be str");
            let exc_type = match exc_type_str.as_str() {
                "ValueError" => ExcType::ValueError,
                "TypeError" => ExcType::TypeError,
                "KeyError" => ExcType::KeyError,
                "RuntimeError" => ExcType::RuntimeError,
                _ => panic!("raise_error: unsupported exception type: {exc_type_str}"),
            };
            DispatchResult::Sync(MontyException::new(exc_type, Some(message)).into())
        }
        "make_point" => {
            assert!(args.is_empty(), "make_point requires no arguments");
            // Register and return a Point(x=1, y=2)
            DispatchResult::Sync(registry.make_point(1, 2).into())
        }
        "make_mutable_point" => {
            assert!(args.is_empty(), "make_mutable_point requires no arguments");
            // Register and return a MutablePoint(x=1, y=2)
            DispatchResult::Sync(
                registry
                    .register(Fixture {
                        class_name: "MutablePoint",
                        type_id: 2, // distinct per fixture class (real hosts pass the Python type id)
                        attrs: vec![("x", MontyObject::int(1)), ("y", MontyObject::int(2))],
                    })
                    .into(),
            )
        }
        "make_user" => {
            assert!(args.len() == 1, "make_user requires 1 argument");
            let name = String::try_from(&args[0]).expect("make_user: first arg must be str");
            // Register and return a User(name=name, active=True)
            DispatchResult::Sync(
                registry
                    .register(Fixture {
                        class_name: "User",
                        type_id: 3, // distinct per fixture class (real hosts pass the Python type id)
                        attrs: vec![("name", MontyObject::string(name)), ("active", MontyObject::bool(true))],
                    })
                    .into(),
            )
        }
        "make_empty" => {
            assert!(args.is_empty(), "make_empty requires no arguments");
            // Register and return an empty dataclass with no fields
            DispatchResult::Sync(
                registry
                    .register(Fixture {
                        class_name: "Empty",
                        type_id: 4, // distinct per fixture class (real hosts pass the Python type id)
                        attrs: vec![],
                    })
                    .into(),
            )
        }
        "async_call" => {
            // async_call(x) -> coroutine that returns x
            // This is an async function - use run_pending() and resolve later
            assert!(args.len() == 1, "async_call requires 1 argument");
            DispatchResult::Async(args.into_iter().next().unwrap())
        }
        "async_fail" => {
            // async_fail(exc_type: str, message: str) -> coroutine that raises.
            // Mirrors `raise_error` for the async path.
            assert!(args.len() == 2, "async_fail requires 2 arguments");
            let exc_type_str = String::try_from(&args[0]).expect("async_fail: first arg must be str");
            let message = String::try_from(&args[1]).expect("async_fail: second arg must be str");
            let exc_type = match exc_type_str.as_str() {
                "ValueError" => ExcType::ValueError,
                "TypeError" => ExcType::TypeError,
                "KeyError" => ExcType::KeyError,
                "RuntimeError" => ExcType::RuntimeError,
                _ => panic!("async_fail: unsupported exception type: {exc_type_str}"),
            };
            DispatchResult::AsyncFail(MontyException::new(exc_type, Some(message)))
        }
        _ => panic!("Unknown external function: {name}"),
    }
}

/// Host-side store of the class-instance fixtures handed to the sandbox,
/// keyed by `instance_id` — the datatest analog of a real host holding its
/// objects and routing wire calls by uuid.
///
/// Ids are deterministic `MontyUuid::from_u128` values (never random) so
/// fixtures and expected output stay reproducible.
///
/// Registered instances are snapshots: sandbox-side `setattr` mutates the
/// sandbox copy only, exactly like a real host's own objects.
struct FixtureRegistry {
    /// Next id counter to hand out; starts at 1.
    next_id: u128,
    instances: HashMap<MontyUuid, Fixture>,
}

/// One registered host instance: its class identity and eager attrs.
struct Fixture {
    class_name: &'static str,
    type_id: u64,
    attrs: Vec<(&'static str, MontyObject)>,
}

impl FixtureRegistry {
    fn new() -> Self {
        Self {
            next_id: 1,
            instances: HashMap::new(),
        }
    }

    /// Registers a fixture and returns the `ClassInstance` value to send.
    fn register(&mut self, fixture: Fixture) -> MontyObject {
        let instance_id = MontyUuid::from_u128(0x1000 + self.next_id);
        self.next_id += 1;
        let value = MontyObject::class_instance(
            MontyObject::class_type(
                fixture.class_name.to_string(),
                MontyUuid::from_u128(u128::from(fixture.type_id)),
                true,
                true,
                [],
            ),
            instance_id,
            fixture
                .attrs
                .iter()
                .map(|(k, v)| (MontyObject::string((*k).to_string()), v.clone()))
                .collect::<Vec<_>>(),
        );
        self.instances.insert(instance_id, fixture);
        value
    }

    /// The host module `import tools` binds: its attrs are the fixture
    /// functions, so `tools.add_ints(1, 2)` dispatches like a bare `add_ints(1, 2)`.
    fn make_tools_module() -> MontyObject {
        // `tools.nested`: a submodule, reached as an attribute of its parent
        let nested = MontyObject::module(
            "tools.nested",
            MontyUuid::from_u128(6),
            [
                (
                    MontyObject::string("return_value"),
                    MontyObject::function("return_value", None),
                ),
                (MontyObject::string("VERSION"), MontyObject::int(7)),
            ],
        );
        let functions = [
            "add_ints",
            "concat_strings",
            "return_value",
            "get_list",
            "raise_error",
            "async_call",
            "async_fail",
        ];
        MontyObject::module(
            "tools",
            MontyUuid::from_u128(5),
            functions
                .iter()
                .map(|name| (MontyObject::string(*name), MontyObject::function(*name, None)))
                .chain([(MontyObject::string("nested"), nested)]),
        )
    }

    /// Registers and returns a `Point(x, y)` (type_id 1).
    fn make_point(&mut self, x: i64, y: i64) -> MontyObject {
        self.register(Fixture {
            class_name: "Point",
            type_id: 1, // distinct per fixture class (real hosts pass the Python type id)
            attrs: vec![("x", MontyObject::int(x)), ("y", MontyObject::int(y))],
        })
    }

    /// The registered fixture for `instance_id`, if the harness handed it out.
    fn get(&self, instance_id: MontyUuid) -> Option<&Fixture> {
        self.instances.get(&instance_id)
    }
}

impl Fixture {
    /// The named attr as an i64; panics if missing or not an int.
    fn int_attr(&self, name: &str) -> i64 {
        let value = self.attr(name).unwrap_or_else(|| panic!("no '{name}' attr"));
        i64::try_from(value).unwrap_or_else(|_| panic!("'{name}' must be int"))
    }

    fn attr(&self, name: &str) -> Option<&MontyObject> {
        self.attrs.iter().find(|(k, _)| *k == name).map(|(_, v)| v)
    }
}

/// Dispatches a method call on a host class instance, routed by
/// `instance_id` — the receiver is NOT in `args`. Known methods mirror the
/// Python dataclass methods in `test_fixtures.py`; unknown methods return
/// `AttributeError`.
fn dispatch_method_call(
    method_name: &str,
    instance_id: MontyUuid,
    call: &CallArgs,
    registry: &mut FixtureRegistry,
) -> ExtFunctionResult {
    let args: Vec<MontyObject> = call.args().map(|arg| arg.to_owned()).collect();
    let Some(fixture) = registry.get(instance_id) else {
        // Mirror a real host's store miss (e.g. a class-uuid receiver from
        // `type(point).m()` — the harness registers no class types) so test
        // cases see the documented RuntimeError instead of a harness panic.
        let message = format!("no host object registered for method call '{method_name}' (id {instance_id})");
        return MontyException::new(ExcType::RuntimeError, Some(message)).into();
    };
    let class_name = fixture.class_name;

    match (class_name, method_name) {
        // The host decides callability; none of these fixtures is callable.
        (_, "__call__") => {
            let message = format!("'{class_name}' object is not callable");
            MontyException::new(ExcType::TypeError, Some(message)).into()
        }
        // Point.sum(self) -> int
        ("Point" | "MutablePoint", "sum") => MontyObject::int(fixture.int_attr("x") + fixture.int_attr("y")).into(),
        // Point.add(self, dx, dy) -> Point
        ("Point", "add") => {
            assert!(args.len() == 2, "Point.add requires dx, dy");
            let (x, y) = (fixture.int_attr("x"), fixture.int_attr("y"));
            let dx = i64::try_from(&args[0]).expect("dx must be int");
            let dy = i64::try_from(&args[1]).expect("dy must be int");
            registry.make_point(x + dx, y + dy).into()
        }
        // Point.scale(self, factor) -> Point
        ("Point", "scale") => {
            assert!(args.len() == 1, "Point.scale requires factor");
            let (x, y) = (fixture.int_attr("x"), fixture.int_attr("y"));
            let factor = i64::try_from(&args[0]).expect("factor must be int");
            registry.make_point(x * factor, y * factor).into()
        }
        // Point.describe(self, label='point') -> str
        ("Point", "describe") => {
            let (x, y) = (fixture.int_attr("x"), fixture.int_attr("y"));
            // Check positional arg first, then kwargs, then default
            let label = if !args.is_empty() {
                String::try_from(&args[0]).expect("label must be str")
            } else if let Some(kw_label) = call
                .kwarg("label")
                .and_then(|label| label.as_str().map(ToOwned::to_owned))
            {
                kw_label
            } else {
                "point".to_string()
            };
            MontyObject::string(format!("{label}({x}, {y})")).into()
        }
        // MutablePoint.shift(self, dx, dy) -> None (mutates in-place via host)
        // Note: the mutation happens to the host-side object only; the
        // sandbox's eager-attr copy is a snapshot, so it does not see it.
        ("MutablePoint", "shift") => MontyObject::none().into(),
        // User.greeting(self) -> str
        ("User", "greeting") => {
            let name = String::try_from(fixture.attr("name").expect("User has 'name'")).expect("name must be str");
            MontyObject::string(format!("Hello, {name}!")).into()
        }
        // Unknown method — return AttributeError
        _ => {
            let message = format!("'{class_name}' object has no attribute '{method_name}'");
            MontyException::new(ExcType::AttributeError, Some(message)).into()
        }
    }
}

/// Answers `typing.get_type_hints()` of a fixture function or class as the Python binding
/// would for the annotations in `test_fixtures.py`: modeled builtin types cross as type
/// objects, anything else as text. Class targets are keyed by the fixture `type_id`.
fn fixture_type_hints(target: &TypeHintsTarget) -> MontyObject {
    let ty = MontyObject::type_object;
    let text = MontyObject::string;
    let hints: Vec<(&str, MontyObject)> = match target {
        TypeHintsTarget::Function(name) => match name.as_str() {
            "add_ints" => vec![
                ("a", ty(MontyType::Int)),
                ("b", ty(MontyType::Int)),
                ("return", ty(MontyType::Int)),
            ],
            "concat_strings" => vec![
                ("a", ty(MontyType::Str)),
                ("b", ty(MontyType::Str)),
                ("return", ty(MontyType::Str)),
            ],
            "return_value" => vec![("x", ty(MontyType::Object)), ("return", ty(MontyType::Object))],
            "get_list" => vec![("return", text("list[int]"))],
            "raise_error" => vec![
                ("exc_type", ty(MontyType::Str)),
                ("message", ty(MontyType::Str)),
                ("return", ty(MontyType::NoneType)),
            ],
            "make_point" => vec![("return", text("test_fixtures.Point"))],
            "make_mutable_point" => vec![("return", text("test_fixtures.MutablePoint"))],
            "make_user" => vec![("name", ty(MontyType::Str)), ("return", text("test_fixtures.User"))],
            "make_empty" => vec![("return", text("test_fixtures.Empty"))],
            "async_call" => vec![("x", ty(MontyType::Object)), ("return", text("asyncio.Future[object]"))],
            "async_fail" => vec![
                ("exc_type", ty(MontyType::Str)),
                ("message", ty(MontyType::Str)),
                ("return", text("asyncio.Future[None]")),
            ],
            _ => panic!("Unknown external function: {name}"),
        },
        // `Point` and `MutablePoint` (type ids 1 and 2) share their fields
        TypeHintsTarget::Class(id) if [1, 2].map(MontyUuid::from_u128).contains(id) => {
            vec![("x", ty(MontyType::Int)), ("y", ty(MontyType::Int))]
        }
        TypeHintsTarget::Class(id) if *id == MontyUuid::from_u128(3) => {
            vec![("name", ty(MontyType::Str)), ("active", ty(MontyType::Bool))]
        }
        // `Empty`, and any class the harness never registered, as a host store miss
        TypeHintsTarget::Class(_) => vec![],
    };
    MontyObject::dict(hints.into_iter().map(|(name, hint)| (MontyObject::string(name), hint)))
}

/// Answers a lazy attribute lookup on a host class instance (`NameLookup`
/// with an instance id): class attributes and properties the eager attrs do
/// not carry. Mirrors the class attributes in `test_fixtures.py`.
fn dispatch_instance_attr(name: &str, instance_id: MontyUuid, registry: &FixtureRegistry) -> NameLookupResult {
    let Some(fixture) = registry.get(instance_id) else {
        return NameLookupResult::Undefined;
    };
    match (fixture.class_name, name) {
        // Class attribute mirrored by `dimensions = 2` on the Python fixtures
        ("Point" | "MutablePoint", "dimensions") => NameLookupResult::from(MontyObject::int(2)),
        // The `MutablePoint.boom` property raises KeyError('boom') on the
        // host; the sandbox raises it where the attribute was read
        ("MutablePoint", "boom") => MontyException::new(ExcType::KeyError, Some("boom".to_owned())).into(),
        // Anything else is genuinely absent -> AttributeError in the sandbox
        _ => NameLookupResult::Undefined,
    }
}

// =============================================================================
// Virtual Filesystem for OS Call Tests
// =============================================================================

/// Virtual file entry for OS call tests (static VFS).
struct StaticVirtualFile {
    content: &'static [u8],
    mode: i64,
}

/// Virtual file entry (owned, for unified VFS lookups).
struct VirtualFile {
    content: Vec<u8>,
    mode: i64,
}

/// Virtual filesystem modification time (arbitrary fixed timestamp).
const VFS_MTIME: f64 = 1_700_000_000.0;

/// Virtual filesystem for testing Path methods.
///
/// Structure:
/// ```text
/// /virtual/
/// ├── file.txt           (file, 644, "hello world\n")
/// ├── data.bin           (file, 644, b"\x00\x01\x02\x03")
/// ├── empty.txt          (file, 644, "")
/// ├── subdir/
/// │   ├── nested.txt     (file, 644, "nested content")
/// │   └── deep/
/// │       └── file.txt   (file, 644, "deep")
/// └── readonly.txt       (file, 444, "readonly")
///
/// /nonexistent           (does not exist)
/// ```
fn get_static_virtual_file(path: &str) -> Option<StaticVirtualFile> {
    match path {
        "/virtual/file.txt" => Some(StaticVirtualFile {
            content: b"hello world\n",
            mode: 0o644,
        }),
        "/virtual/data.bin" => Some(StaticVirtualFile {
            content: b"\x00\x01\x02\x03",
            mode: 0o644,
        }),
        "/virtual/empty.txt" => Some(StaticVirtualFile {
            content: b"",
            mode: 0o644,
        }),
        "/virtual/subdir/nested.txt" => Some(StaticVirtualFile {
            content: b"nested content",
            mode: 0o644,
        }),
        "/virtual/subdir/deep/file.txt" => Some(StaticVirtualFile {
            content: b"deep",
            mode: 0o644,
        }),
        "/virtual/readonly.txt" => Some(StaticVirtualFile {
            content: b"readonly",
            mode: 0o444,
        }),
        _ => None,
    }
}

/// Gets a virtual file, checking the mutable layer first, then falling back to static.
fn get_virtual_file(path: &str) -> Option<VirtualFile> {
    // Check mutable layer first
    let mutable_result = MUTABLE_VFS.with(|vfs| {
        let vfs = vfs.borrow();
        // Check if deleted
        if vfs.deleted_files.contains(path) {
            return Some(None);
        }
        // Check if exists in mutable layer
        if let Some((content, mode)) = vfs.files.get(path) {
            return Some(Some(VirtualFile {
                content: content.clone(),
                mode: *mode,
            }));
        }
        None
    });

    match mutable_result {
        Some(Some(file)) => Some(file),
        Some(None) => None, // File was deleted
        None => {
            // Fall back to static VFS
            get_static_virtual_file(path).map(|f| VirtualFile {
                content: f.content.to_vec(),
                mode: f.mode,
            })
        }
    }
}

// =============================================================================
// Mutable VFS Layer (Thread-Local Storage for Write Operations)
// =============================================================================

/// Mutable state for the virtual filesystem, supporting write operations.
///
/// This layer sits on top of the static VFS and allows tests to create, modify, and
/// delete files and directories. The state is thread-local so tests don't interfere
/// with each other.
#[derive(Default)]
struct MutableVfs {
    /// Files created or modified during test execution.
    files: HashMap<String, (Vec<u8>, i64)>, // path -> (content, mode)
    /// Directories created during test execution.
    dirs: HashSet<String>,
    /// Files deleted during test execution (shadows static VFS entries).
    deleted_files: HashSet<String>,
    /// Directories deleted during test execution.
    deleted_dirs: HashSet<String>,
}

thread_local! {
    /// Thread-local mutable VFS state.
    static MUTABLE_VFS: RefCell<MutableVfs> = RefCell::new(MutableVfs::default());
}

/// Resets the mutable VFS state for a new test.
fn reset_mutable_vfs() {
    MUTABLE_VFS.with(|vfs| {
        *vfs.borrow_mut() = MutableVfs::default();
    });
}

/// Check if the given path is a directory in the virtual filesystem.
fn is_virtual_dir(path: &str) -> bool {
    // Check mutable layer first
    let result = MUTABLE_VFS.with(|vfs| {
        let vfs = vfs.borrow();
        if vfs.deleted_dirs.contains(path) {
            return Some(false);
        }
        if vfs.dirs.contains(path) {
            return Some(true);
        }
        None
    });
    if let Some(is_dir) = result {
        return is_dir;
    }
    // Fall back to static VFS
    matches!(path, "/virtual" | "/virtual/subdir" | "/virtual/subdir/deep")
}

/// Reads the virtual filesystem below a scan root for `Path.scan`.
struct VirtualScanSource<'a>(&'a str);

impl VirtualScanSource<'_> {
    /// Absolute virtual path of a path relative to the scan root.
    fn absolute(&self, relative: &str) -> String {
        if relative.is_empty() {
            // The virtual filesystem names directories without a trailing slash.
            let root = self.0.trim_end_matches('/');
            if root.is_empty() {
                "/".to_owned()
            } else {
                root.to_owned()
            }
        } else {
            format!("{}/{relative}", self.0.trim_end_matches('/'))
        }
    }
}

impl ScanSource for VirtualScanSource<'_> {
    type Error = Infallible;

    fn list(&mut self, dir: &str) -> Result<Option<Listing>, Infallible> {
        let listing = get_virtual_dir_entries(&self.absolute(dir)).map(|entries| {
            entries
                .into_iter()
                .map(|entry| {
                    let name = entry
                        .rsplit_once('/')
                        .map_or(entry.as_str(), |(_, name)| name)
                        .to_owned();
                    (name, virtual_entry_info(&entry))
                })
                .collect::<Listing>()
        });
        Ok(listing)
    }

    fn lookup(&mut self, path: &str) -> Result<Option<EntryInfo>, Infallible> {
        let path = self.absolute(path);
        let exists = get_virtual_file(&path).is_some() || is_virtual_dir(&path);
        Ok(exists.then(|| virtual_entry_info(&path)))
    }

    /// Unbounded: the harness runs only checked-in fixtures, whose writes the
    /// test resets, so a scan never sees more than a test created.
    fn visit(&mut self) -> Result<(), Infallible> {
        Ok(())
    }

    /// Free, as [`Self::visit`] is.
    fn charge(&mut self, _bytes: usize) -> Result<(), Infallible> {
        Ok(())
    }
}

/// What the virtual filesystem holds at `path`; it has no symlinks.
fn virtual_entry_info(path: &str) -> EntryInfo {
    EntryInfo {
        is_dir: is_virtual_dir(path),
        is_file: get_virtual_file(path).is_some(),
        is_symlink: false,
    }
}

/// Get directory entries for a virtual directory.
fn get_virtual_dir_entries(path: &str) -> Option<Vec<String>> {
    // First check if the directory exists
    if !is_virtual_dir(path) {
        return None;
    }

    // Get static entries (if any)
    let static_entries: Vec<&'static str> = match path {
        "/virtual" => vec![
            "/virtual/file.txt",
            "/virtual/data.bin",
            "/virtual/empty.txt",
            "/virtual/subdir",
            "/virtual/readonly.txt",
        ],
        "/virtual/subdir" => vec!["/virtual/subdir/nested.txt", "/virtual/subdir/deep"],
        "/virtual/subdir/deep" => vec!["/virtual/subdir/deep/file.txt"],
        _ => vec![],
    };

    // Combine with mutable layer
    MUTABLE_VFS.with(|vfs| {
        let vfs = vfs.borrow();
        let mut entries: HashSet<String> = static_entries
            .iter()
            .filter(|e| {
                let s: &str = e;
                !vfs.deleted_files.contains(s) && !vfs.deleted_dirs.contains(s)
            })
            .map(|e| (*e).to_owned())
            .collect();

        // Add mutable files and dirs in this directory
        let prefix = if path.ends_with('/') {
            path.to_owned()
        } else {
            format!("{path}/")
        };
        for file_path in vfs.files.keys() {
            if file_path.starts_with(&prefix) {
                // Only include direct children (not nested)
                let rest = &file_path[prefix.len()..];
                if !rest.contains('/') {
                    entries.insert(file_path.clone());
                }
            }
        }
        for dir_path in &vfs.dirs {
            if dir_path.starts_with(&prefix) {
                let rest = &dir_path[prefix.len()..];
                if !rest.contains('/') {
                    entries.insert(dir_path.clone());
                }
            }
        }

        Some(entries.into_iter().collect())
    })
}

/// Dispatches an OS function call using the virtual filesystem.
///
/// Receives a `&OsFunctionCall` (the tagged dispatch value) — every variant
/// already carries typed args, so we destructure directly instead of going
/// through `MontyObject` indexing.
#[expect(clippy::cast_possible_wrap)] // Virtual file sizes are tiny, no wrap possible
fn dispatch_os_call(call: &OsFunctionCall) -> ExtFunctionResult {
    match call {
        // Only the tools fixture is available as a host module.
        OsFunctionCall::Import(args) if args.module == "tools" => FixtureRegistry::make_tools_module().into(),
        OsFunctionCall::Import(_) => ExtFunctionResult::NotFound(call.name().to_owned()),
        OsFunctionCall::ImportStubs(_) | OsFunctionCall::ImportTypeFile(_) => {
            unreachable!("{} is asked only by a type-checking worker", call.name())
        }
        OsFunctionCall::GetTypeHints(target) => fixture_type_hints(target).into(),
        // Fixed bytes for `os.urandom()`; fixtures assert invariants because CPython reads real entropy.
        OsFunctionCall::Urandom(args) => MontyObject::bytes(fixture_entropy(args.size)).into(),
        // `OsPolicy::default()` answers the clock and initial random seed in the sandbox.
        OsFunctionCall::DateToday | OsFunctionCall::DateTimeNow(_) | OsFunctionCall::Time(_) => {
            unreachable!("{} is answered in the sandbox", call.name())
        }
        // The sandbox has already capped these delays.
        OsFunctionCall::SystemSleep(delay) | OsFunctionCall::AsyncSystemSleep(delay) => {
            thread::sleep(*delay);
            MontyObject::none().into()
        }
        OsFunctionCall::Sleep(_) | OsFunctionCall::AsyncSleep(_) => {
            unreachable!("{} is the host's own wait under OsPolicy::default()", call.name())
        }
        OsFunctionCall::GetEnviron => {
            let env_dict = vec![
                (
                    MontyObject::string("VIRTUAL_HOME".to_owned()),
                    MontyObject::string("/virtual/home".to_owned()),
                ),
                (
                    MontyObject::string("VIRTUAL_USER".to_owned()),
                    MontyObject::string("testuser".to_owned()),
                ),
                (
                    MontyObject::string("VIRTUAL_EMPTY".to_owned()),
                    MontyObject::string(String::new()),
                ),
            ];
            MontyObject::dict(env_dict).into()
        }
        OsFunctionCall::Exists(p) => {
            let path = p.as_str();
            MontyObject::bool(get_virtual_file(path).is_some() || is_virtual_dir(path)).into()
        }
        OsFunctionCall::IsFile(p) => MontyObject::bool(get_virtual_file(p.as_str()).is_some()).into(),
        OsFunctionCall::IsDir(p) => MontyObject::bool(is_virtual_dir(p.as_str())).into(),
        OsFunctionCall::IsSymlink(_) => MontyObject::bool(false).into(),
        OsFunctionCall::ReadText(p) => {
            let path = p.as_str();
            if let Some(file) = get_virtual_file(path) {
                match str::from_utf8(&file.content) {
                    Ok(text) => MontyObject::string(text.to_owned()).into(),
                    Err(_) => MontyException::new(
                        ExcType::UnicodeDecodeError,
                        Some("'utf-8' codec can't decode bytes".to_owned()),
                    )
                    .into(),
                }
            } else {
                MontyException::new(
                    ExcType::FileNotFoundError,
                    Some(format!("[Errno 2] No such file or directory: '{path}'")),
                )
                .into()
            }
        }
        OsFunctionCall::ReadBytes(p) => {
            let path = p.as_str();
            if let Some(file) = get_virtual_file(path) {
                MontyObject::bytes(file.content).into()
            } else {
                MontyException::new(
                    ExcType::FileNotFoundError,
                    Some(format!("[Errno 2] No such file or directory: '{path}'")),
                )
                .into()
            }
        }
        OsFunctionCall::Stat(p) => {
            let path = p.as_str();
            if let Some(file) = get_virtual_file(path) {
                file_stat(file.mode, file.content.len() as i64, VFS_MTIME).into()
            } else if is_virtual_dir(path) {
                dir_stat(0o755, VFS_MTIME).into()
            } else {
                MontyException::new(
                    ExcType::FileNotFoundError,
                    Some(format!("[Errno 2] No such file or directory: '{path}'")),
                )
                .into()
            }
        }
        OsFunctionCall::Iterdir(p) => {
            let path = p.as_str();
            if let Some(entries) = get_virtual_dir_entries(path) {
                let list: Vec<MontyObject> = entries.into_iter().map(MontyObject::path).collect();
                MontyObject::list(list).into()
            } else {
                MontyException::new(
                    ExcType::FileNotFoundError,
                    Some(format!("[Errno 2] No such file or directory: '{path}'")),
                )
                .into()
            }
        }
        OsFunctionCall::Scan(args) => match collect_scan(args, &mut VirtualScanSource(args.path.as_str())) {
            Ok(Some(reply)) => reply.into_object().into(),
            Ok(None) => MontyException::new(
                ExcType::FileNotFoundError,
                Some(format!("[Errno 2] No such file or directory: '{}'", args.path.as_str())),
            )
            .into(),
        },
        OsFunctionCall::Resolve(p) | OsFunctionCall::Absolute(p) => MontyObject::string(p.as_str().to_owned()).into(),
        OsFunctionCall::CreateExclusive(args) => {
            let path = args.path.as_str().to_owned();
            if let Err(message) = args.validate() {
                return MontyException::new(ExcType::ValueError, Some(message.to_owned())).into();
            }
            if path == "/" || get_virtual_file(&path).is_some() || is_virtual_dir(&path) {
                return MontyException::new(
                    ExcType::FileExistsError,
                    Some(format!("[Errno 17] File exists: '{path}'")),
                )
                .into();
            }
            for (separator, _) in path.match_indices('/').filter(|(index, _)| *index > 0) {
                let parent = &path[..separator];
                let (exc_type, errno, message) = if get_virtual_file(parent).is_some() {
                    (ExcType::NotADirectoryError, 20, "Not a directory")
                } else if !is_virtual_dir(parent) {
                    (ExcType::FileNotFoundError, 2, "No such file or directory")
                } else {
                    continue;
                };
                return MontyException::new(exc_type, Some(format!("[Errno {errno}] {message}: '{path}'"))).into();
            }
            MUTABLE_VFS.with(|vfs| {
                let mut vfs = vfs.borrow_mut();
                vfs.files
                    .insert(path.clone(), (Vec::new(), i64::from(args.permissions)));
                vfs.deleted_files.remove(&path);
            });
            MontyObject::file_handle(MontyFileHandle {
                path,
                mode: args.mode,
                position: 0,
            })
            .into()
        }
        OsFunctionCall::Open(args) => {
            let path = args.path.as_str().to_owned();
            let file_mode = args.mode;
            match file_mode {
                FileMode::Read(_) | FileMode::ReadUpdate(_) => {
                    if get_virtual_file(&path).is_none() {
                        return if is_virtual_dir(&path) {
                            MontyException::new(
                                ExcType::IsADirectoryError,
                                Some(format!("[Errno 21] Is a directory: '{path}'")),
                            )
                            .into()
                        } else {
                            MontyException::new(
                                ExcType::FileNotFoundError,
                                Some(format!("[Errno 2] No such file or directory: '{path}'")),
                            )
                            .into()
                        };
                    }
                }
                FileMode::Write(_) | FileMode::WriteUpdate(_) => MUTABLE_VFS.with(|vfs| {
                    let mut vfs = vfs.borrow_mut();
                    vfs.files.insert(path.clone(), (Vec::new(), 0o644));
                    vfs.deleted_files.remove(&path);
                }),
                FileMode::Append(_) | FileMode::AppendUpdate(_) => MUTABLE_VFS.with(|vfs| {
                    let mut vfs = vfs.borrow_mut();
                    vfs.files.entry(path.clone()).or_insert_with(|| (Vec::new(), 0o644));
                    vfs.deleted_files.remove(&path);
                }),
            }
            MontyObject::file_handle(MontyFileHandle {
                path,
                mode: file_mode,
                position: 0,
            })
            .into()
        }
        OsFunctionCall::Getenv(args) => {
            let value = match args.key.as_str() {
                "VIRTUAL_HOME" => Some("/virtual/home"),
                "VIRTUAL_USER" => Some("testuser"),
                "VIRTUAL_EMPTY" => Some(""),
                _ => None,
            };
            if let Some(v) = value {
                MontyObject::string(v.to_owned()).into()
            } else if args.default == MontyObject::none() {
                MontyObject::none().into()
            } else {
                args.default.clone().into()
            }
        }
        OsFunctionCall::WriteText(args) => {
            let path = args.path.as_str().to_owned();
            let text = args.data.clone();
            MUTABLE_VFS.with(|vfs| {
                let mut vfs = vfs.borrow_mut();
                vfs.files.insert(path.clone(), (text.into_bytes(), 0o644));
                vfs.deleted_files.remove(&path);
            });
            let byte_count = MUTABLE_VFS.with(|vfs| vfs.borrow().files.get(&path).map_or(0, |(c, _)| c.len()));
            MontyObject::int(byte_count as i64).into()
        }
        OsFunctionCall::WriteBytes(args) => {
            let path = args.path.as_str().to_owned();
            let bytes = args.data.clone();
            let byte_count = bytes.len();
            MUTABLE_VFS.with(|vfs| {
                let mut vfs = vfs.borrow_mut();
                vfs.files.insert(path.clone(), (bytes, 0o644));
                vfs.deleted_files.remove(&path);
            });
            MontyObject::int(byte_count as i64).into()
        }
        OsFunctionCall::WriteBytesAt(args) => {
            if let Err(message) = args.validate() {
                return MontyException::new(ExcType::ValueError, Some(message.to_owned())).into();
            }
            let path = args.path.as_str();
            let Some(mut file) = get_virtual_file(path) else {
                let exc = if is_virtual_dir(path) {
                    ExcType::IsADirectoryError
                } else {
                    ExcType::FileNotFoundError
                };
                return MontyException::new(exc, Some(path.to_owned())).into();
            };
            if !args.data.is_empty() {
                let Some(end) = usize::try_from(args.offset)
                    .ok()
                    .and_then(|offset| offset.checked_add(args.data.len()))
                else {
                    return MontyException::new(ExcType::ValueError, Some("write range is too large".to_owned()))
                        .into();
                };
                if end > 50_000_000 {
                    return MontyException::new(
                        ExcType::MemoryError,
                        Some("virtual fixture file is too large".to_owned()),
                    )
                    .into();
                }
                file.content.resize(file.content.len().max(end), 0);
                file.content[end - args.data.len()..end].copy_from_slice(&args.data);
                MUTABLE_VFS.with(|vfs| {
                    vfs.borrow_mut()
                        .files
                        .insert(path.to_owned(), (file.content, file.mode));
                });
            }
            MontyObject::int(args.data.len() as i64).into()
        }
        OsFunctionCall::AppendText(args) => {
            let path = args.path.as_str().to_owned();
            let text = args.data.as_str();
            let char_count = text.chars().count();
            MUTABLE_VFS.with(|vfs| {
                let mut vfs = vfs.borrow_mut();
                let entry = vfs.files.entry(path.clone()).or_insert_with(|| (Vec::new(), 0o644));
                entry.0.extend_from_slice(text.as_bytes());
                vfs.deleted_files.remove(&path);
            });
            MontyObject::int(char_count as i64).into()
        }
        OsFunctionCall::AppendBytes(args) => {
            let path = args.path.as_str().to_owned();
            let bytes = args.data.as_slice();
            let byte_count = bytes.len();
            MUTABLE_VFS.with(|vfs| {
                let mut vfs = vfs.borrow_mut();
                let entry = vfs.files.entry(path.clone()).or_insert_with(|| (Vec::new(), 0o644));
                entry.0.extend_from_slice(bytes);
                vfs.deleted_files.remove(&path);
            });
            MontyObject::int(byte_count as i64).into()
        }
        OsFunctionCall::Mkdir(args) => {
            let path = args.path.as_str().to_owned();
            let parents = args.parents;
            let exist_ok = args.exist_ok;

            if is_virtual_dir(&path) {
                if exist_ok {
                    return MontyObject::none().into();
                }
                return MontyException::new(
                    ExcType::FileExistsError,
                    Some(format!("[Errno 17] File exists: '{path}'")),
                )
                .into();
            }

            let parent = Path::new(&path)
                .parent()
                .map_or_default(|p| p.to_string_lossy().to_string());
            if !parent.is_empty() && !is_virtual_dir(&parent) {
                if parents {
                    create_parent_dirs(&parent);
                } else {
                    return MontyException::new(
                        ExcType::FileNotFoundError,
                        Some(format!("[Errno 2] No such file or directory: '{path}'")),
                    )
                    .into();
                }
            }

            MUTABLE_VFS.with(|vfs| {
                let mut vfs = vfs.borrow_mut();
                vfs.deleted_dirs.remove(&path);
                vfs.dirs.insert(path);
            });
            MontyObject::none().into()
        }
        OsFunctionCall::Unlink(p) => {
            let path = p.as_str().to_owned();
            if get_virtual_file(&path).is_some() {
                MUTABLE_VFS.with(|vfs| {
                    let mut vfs = vfs.borrow_mut();
                    vfs.files.remove(&path);
                    vfs.deleted_files.insert(path);
                });
                MontyObject::none().into()
            } else {
                MontyException::new(
                    ExcType::FileNotFoundError,
                    Some(format!("[Errno 2] No such file or directory: '{path}'")),
                )
                .into()
            }
        }
        OsFunctionCall::Rmdir(p) => {
            let path = p.as_str().to_owned();
            if is_virtual_dir(&path) {
                MUTABLE_VFS.with(|vfs| {
                    let mut vfs = vfs.borrow_mut();
                    vfs.dirs.remove(&path);
                    vfs.deleted_dirs.insert(path);
                });
                MontyObject::none().into()
            } else {
                MontyException::new(
                    ExcType::FileNotFoundError,
                    Some(format!("[Errno 2] No such file or directory: '{path}'")),
                )
                .into()
            }
        }
        OsFunctionCall::Rename(args) => {
            let path = args.src.as_str().to_owned();
            let dest = args.dst.as_str().to_owned();
            if let Some(file) = get_virtual_file(&path) {
                MUTABLE_VFS.with(|vfs| {
                    let mut vfs = vfs.borrow_mut();
                    vfs.files.remove(&path);
                    vfs.deleted_files.insert(path);
                    vfs.files.insert(dest, (file.content, file.mode));
                });
                MontyObject::none().into()
            } else if is_virtual_dir(&path) {
                MUTABLE_VFS.with(|vfs| {
                    let mut vfs = vfs.borrow_mut();
                    vfs.dirs.remove(&path);
                    vfs.deleted_dirs.insert(path);
                    vfs.dirs.insert(dest);
                });
                MontyObject::none().into()
            } else {
                MontyException::new(
                    ExcType::FileNotFoundError,
                    Some(format!("[Errno 2] No such file or directory: '{path}'")),
                )
                .into()
            }
        }
    }
}

/// Answers `os.urandom(size)` with a fixed byte pattern of the requested length.
fn fixture_entropy(size: u64) -> Vec<u8> {
    #[expect(clippy::cast_possible_truncation)] // reduced mod 256 first
    (0..size).map(|i| (i % 256) as u8).collect()
}

/// Helper to create parent directories recursively.
fn create_parent_dirs(path: &str) {
    if is_virtual_dir(path) {
        return;
    }
    // Create parent first
    if let Some(parent) = Path::new(path).parent() {
        let parent_str = parent.to_string_lossy().to_string();
        if !parent_str.is_empty() {
            create_parent_dirs(&parent_str);
        }
    }
    // Create this directory
    MUTABLE_VFS.with(|vfs| {
        let mut vfs = vfs.borrow_mut();
        vfs.dirs.insert(path.to_owned());
    });
}

/// Represents a test failure with details about expected vs actual values.
#[derive(Debug)]
struct TestFailure {
    test_name: String,
    kind: String,
    expected: String,
    actual: String,
}

impl fmt::Display for TestFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "[{}] {} mismatch\ngot {:?}\ndiff:",
            self.test_name, self.kind, self.actual
        )?;

        for change in TextDiff::from_lines(&self.expected, &self.actual).iter_all_changes() {
            write!(f, "{}{}", change.tag(), change)?;
        }
        Ok(())
    }
}

/// Try to run a test, returning Ok(()) on success or Err with failure details.
///
/// This function executes Python code via the MontyRun and validates the result
/// against the expected outcome specified in the fixture.
fn try_run_test(path: &Path, code: &str, expectation: &Expectation, config: &TestConfig) -> Result<(), TestFailure> {
    let test_name = path
        .strip_prefix(TEST_CASES_RELATIVE_DIR)
        .unwrap_or(path)
        .display()
        .to_string();

    // Reset the mutable VFS for each test
    reset_mutable_vfs();

    // Handle ref-count-return tests separately since they need run_ref_counts()
    #[cfg(feature = "ref-count-return")]
    if let Expectation::RefCounts(expected) = expectation {
        match new_monty_run(code, &test_name, config) {
            Ok(mut ex) => {
                let result = ex.run_ref_counts(vec![]);
                match result {
                    Ok(monty::RefCountOutput {
                        counts, unreachable, ..
                    }) => {
                        // Strict matching: every live heap object must be reachable from a
                        // named variable, transitively. Leftovers are leaks — a missed
                        // `drop_with` — and are named here so the culprit is identifiable.
                        if !unreachable.is_empty() {
                            return Err(TestFailure {
                                test_name,
                                kind: "Strict matching".to_string(),
                                expected: "no unreachable heap objects".to_string(),
                                actual: format!("leaked {}: {}", unreachable.len(), unreachable.join(", ")),
                            });
                        }
                        if &counts != expected {
                            return Err(TestFailure {
                                test_name,
                                kind: "ref-counts".to_string(),
                                expected: format!("{expected:?}"),
                                actual: format!("{counts:?}"),
                            });
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        return Err(TestFailure {
                            test_name,
                            kind: "Runtime".to_string(),
                            expected: "success".to_string(),
                            actual: e.to_string(),
                        });
                    }
                }
            }
            Err(parse_err) => {
                return Err(TestFailure {
                    test_name,
                    kind: "Parse".to_string(),
                    expected: "success".to_string(),
                    actual: parse_err.to_string(),
                });
            }
        }
    }

    match new_monty_run(code, &test_name, config) {
        Ok(mut ex) => {
            let result = ex.run(vec![], ResourceTracker::new(config.limits.clone()), PrintWriter::Stdout);
            match result {
                Ok(obj) => match expectation {
                    Expectation::ReturnStr(expected) => {
                        let output = obj.to_string();
                        if output != *expected {
                            return Err(TestFailure {
                                test_name,
                                kind: "str()".to_string(),
                                expected: expected.clone(),
                                actual: output,
                            });
                        }
                    }
                    Expectation::Return(expected) => {
                        let output = obj.py_repr();
                        if output != *expected {
                            return Err(TestFailure {
                                test_name,
                                kind: "py_repr()".to_string(),
                                expected: expected.clone(),
                                actual: output,
                            });
                        }
                    }
                    Expectation::ReturnType(expected) => {
                        let output = obj.type_name();
                        if output != expected {
                            return Err(TestFailure {
                                test_name,
                                kind: "type_name()".to_string(),
                                expected: expected.clone(),
                                actual: output.to_string(),
                            });
                        }
                    }
                    #[cfg(not(feature = "ref-count-return"))]
                    Expectation::RefCounts(_) => {
                        // Skip ref-count tests when feature is disabled
                    }
                    Expectation::NoException => {
                        // Success - code ran without exception as expected
                    }
                    Expectation::Raise(expected) | Expectation::Traceback(expected) => {
                        return Err(TestFailure {
                            test_name,
                            kind: "Exception".to_string(),
                            expected: expected.clone(),
                            actual: "no exception raised".to_string(),
                        });
                    }
                    #[cfg(feature = "ref-count-return")]
                    Expectation::RefCounts(_) => unreachable!(),
                },
                Err(e) => {
                    if let Expectation::Raise(expected) = expectation {
                        let output = e.py_repr();
                        if output != *expected {
                            return Err(TestFailure {
                                test_name,
                                kind: "Exception".to_string(),
                                expected: expected.clone(),
                                actual: output,
                            });
                        }
                    } else if let Expectation::Traceback(expected) = expectation {
                        let output = e.to_string();
                        if output != *expected {
                            return Err(TestFailure {
                                test_name,
                                kind: "Traceback".to_string(),
                                expected: expected.clone(),
                                actual: output,
                            });
                        }
                    } else {
                        return Err(TestFailure {
                            test_name,
                            kind: "Unexpected error".to_string(),
                            expected: "success".to_string(),
                            actual: e.to_string(),
                        });
                    }
                }
            }
        }
        Err(parse_err) => {
            if let Expectation::Raise(expected) = expectation {
                let output = parse_err.py_repr();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "Parse error".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
            } else if let Expectation::Traceback(expected) = expectation {
                let output = parse_err.to_string();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "Traceback".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
            } else {
                return Err(TestFailure {
                    test_name,
                    kind: "Unexpected parse error".to_string(),
                    expected: "success".to_string(),
                    actual: parse_err.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Try to run a test using MontyRun with external function support.
///
/// This function handles tests whose header sets `call-external` by using the
/// iterative executor API and providing implementations for predefined external functions.
fn try_run_iter_test(
    path: &Path,
    code: &str,
    expectation: &Expectation,
    config: &TestConfig,
) -> Result<(), TestFailure> {
    let test_name = path
        .strip_prefix(TEST_CASES_RELATIVE_DIR)
        .unwrap_or(path)
        .display()
        .to_string();

    // Reset the mutable VFS for each test
    reset_mutable_vfs();

    // Ref-counting tests not supported in iter mode
    #[cfg(feature = "ref-count-return")]
    if matches!(expectation, Expectation::RefCounts(_)) {
        return Err(TestFailure {
            test_name,
            kind: "Configuration".to_string(),
            expected: "non-refcount test".to_string(),
            actual: "ref-counts tests are not supported in iter mode".to_string(),
        });
    }

    let exec = match new_monty_run(code, &test_name, config) {
        Ok(e) => e,
        Err(parse_err) => {
            if let Expectation::Raise(expected) = expectation {
                let output = parse_err.py_repr();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "Parse error".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
                return Ok(());
            } else if let Expectation::Traceback(expected) = expectation {
                let output = parse_err.to_string();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "Traceback".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
                return Ok(());
            }
            return Err(TestFailure {
                test_name,
                kind: "Unexpected parse error".to_string(),
                expected: "success".to_string(),
                actual: parse_err.to_string(),
            });
        }
    };

    // Run execution loop, handling external function calls until complete
    let result = run_iter_loop(exec, config.limits.clone());

    match result {
        Ok(obj) => match expectation {
            Expectation::ReturnStr(expected) => {
                let output = obj.to_string();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "str()".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
            }
            Expectation::Return(expected) => {
                let output = obj.py_repr();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "py_repr()".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
            }
            Expectation::ReturnType(expected) => {
                let output = obj.type_name();
                if output != expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "type_name()".to_string(),
                        expected: expected.clone(),
                        actual: output.to_string(),
                    });
                }
            }
            #[cfg(not(feature = "ref-count-return"))]
            Expectation::RefCounts(_) => {}
            Expectation::NoException => {}
            Expectation::Raise(expected) | Expectation::Traceback(expected) => {
                return Err(TestFailure {
                    test_name,
                    kind: "Exception".to_string(),
                    expected: expected.clone(),
                    actual: "no exception raised".to_string(),
                });
            }
            #[cfg(feature = "ref-count-return")]
            Expectation::RefCounts(_) => unreachable!(),
        },
        Err(e) => {
            if let Expectation::Raise(expected) = expectation {
                let output = e.py_repr();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "Exception".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
            } else if let Expectation::Traceback(expected) = expectation {
                let output = e.to_string();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "Traceback".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
            } else {
                return Err(TestFailure {
                    test_name,
                    kind: "Unexpected error".to_string(),
                    expected: "success".to_string(),
                    actual: e.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Runs a `mount-fs` test: creates a temp directory, mounts it via `MountTable`,
/// and dispatches OS calls through the mount table instead of the virtual filesystem.
fn try_run_mount_fs_test(
    path: &Path,
    code: &str,
    expectation: &Expectation,
    config: &TestConfig,
) -> Result<(), TestFailure> {
    let tmpdir = create_mount_fs_tempdir();
    let mut mount_table = MountTable::new();
    mount_table
        .mount(
            "/mnt",
            tmpdir.path(),
            MountMode::OverlayMemory(OverlayState::new()),
            None,
        )
        .expect("failed to mount temp dir for mount-fs test");
    try_run_mounted_test(path, code, expectation, config, &mut mount_table)
}

/// Runs a fixture with mounts under the sandbox's `/mnt` working directory.
fn try_run_mounted_test(
    path: &Path,
    code: &str,
    expectation: &Expectation,
    config: &TestConfig,
    mount_table: &mut MountTable,
) -> Result<(), TestFailure> {
    let test_name = path
        .strip_prefix(TEST_CASES_RELATIVE_DIR)
        .unwrap_or(path)
        .display()
        .to_string();

    // Like the pool, the working directory defaults to the first mount.
    let exec = match new_monty_run(code, &test_name, config).map(|mut exec| {
        exec.set_cwd("/mnt");
        exec
    }) {
        Ok(e) => e,
        Err(parse_err) => {
            return Err(TestFailure {
                test_name,
                kind: "Unexpected parse error".to_string(),
                expected: "success".to_string(),
                actual: parse_err.to_string(),
            });
        }
    };

    let result = run_mount_fs_iter_loop(exec, mount_table, config);

    match result {
        Ok(_) => match expectation {
            Expectation::NoException => {}
            Expectation::Raise(expected) | Expectation::Traceback(expected) => {
                return Err(TestFailure {
                    test_name,
                    kind: "Exception".to_string(),
                    expected: expected.clone(),
                    actual: "no exception raised".to_string(),
                });
            }
            _ => {}
        },
        Err(e) => {
            if let Expectation::Raise(expected) = expectation {
                let output = e.py_repr();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "Exception".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
            } else if let Expectation::Traceback(expected) = expectation {
                let output = e.to_string();
                if output != *expected {
                    return Err(TestFailure {
                        test_name,
                        kind: "Traceback".to_string(),
                        expected: expected.clone(),
                        actual: output,
                    });
                }
            } else {
                return Err(TestFailure {
                    test_name,
                    kind: "Unexpected error".to_string(),
                    expected: "success".to_string(),
                    actual: e.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Dispatches OS calls through the mounts. Only `mount-fs` fixtures get `root` and the host `tools` module.
fn run_mount_fs_iter_loop(
    exec: MontyRun,
    mount_table: &mut MountTable,
    config: &TestConfig,
) -> Result<MontyObject, MontyException> {
    let mut progress = exec.start(vec![], ResourceTracker::new(config.limits.clone()), PrintWriter::Stdout)?;

    loop {
        // As in `run_iter_loop`: every suspension goes through the dump format,
        // which is what carries live open files through it.
        #[cfg(not(feature = "memory-model-checks"))]
        {
            progress = dump_load_round_trip(&progress);
        }

        match progress {
            RunProgress::Complete(result) => return Ok(result),
            RunProgress::FunctionCall(call) => {
                // No external function calls expected in mount-fs tests.
                panic!("unexpected FunctionCall in mount-fs test: {}", call.function_name);
            }
            RunProgress::ResolveFutures(_) => {
                panic!("unexpected ResolveFutures in mount-fs test");
            }
            RunProgress::NameLookup(lookup) => {
                let result = match lookup.name.as_str() {
                    "root" if config.mount_fs => NameLookupResult::from(MontyObject::path("/mnt".to_owned())),
                    _ => NameLookupResult::Undefined,
                };
                progress = lookup.resume(result, PrintWriter::Stdout)?;
            }
            RunProgress::OsCall(call) => {
                // Dispatch through the mount table first.
                progress = call.resume_with(PrintWriter::Stdout, |fc| match fc {
                    OsFunctionCall::Import(args) if !config.mount_fs || args.module != "tools" => {
                        find_module_file(&args, |path| mount_table.read_module(path))
                            .unwrap_or_else(|| ExtFunctionResult::NotFound(IMPORT_CALL.to_owned()))
                    }
                    fc => match mount_table.handle_os_call(fc) {
                        MountCallOutcome::Handled(Ok(obj)) => ExtFunctionResult::Return(obj),
                        MountCallOutcome::Handled(Err(err)) => ExtFunctionResult::Error(err.into_exception()),
                        // Non-filesystem operation — dispatch to the regular handler.
                        MountCallOutcome::NotHandled(function_call) => dispatch_os_call(&function_call),
                    },
                })?;
            }
        }
    }
}

/// Execute the iter loop, dispatching external function calls until complete.
///
/// When `memory-model-checks` feature is NOT enabled, this function also tests
/// serialization round-trips by dumping and loading the execution state at
/// each external function call boundary.
///
/// Supports both synchronous and asynchronous external functions:
/// - Sync functions: result is passed immediately via `state.run()`
/// - Async functions: `state.run_pending()` creates a future, resolved via `ResolveFutures`
fn run_iter_loop(exec: MontyRun, limits: ResourceLimits) -> Result<MontyObject, MontyException> {
    let mut progress = exec.start(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)?;

    // Host-side instance store: survives the dump/load round-trips below,
    // exactly like a real host's objects survive its worker suspensions.
    let mut registry = FixtureRegistry::new();

    // Track pending async calls: (call_id, pre-built ExtFunctionResult).
    // Successful async calls produce `Return(value)`; `async_fail` produces
    // `Error(exception)`. The pre-built result is handed back verbatim at
    // `ResolveFutures` so the harness exercises both resolution branches.
    let mut pending_results: Vec<(u32, ExtFunctionResult)> = Vec::new();

    loop {
        // Dump and reload the suspended state at each step, so every test case's
        // heap shape goes through the real dump format. (Skipped under
        // memory-model-checks: the discarded `RunProgress` would panic on drop
        // without proper cleanup.)
        #[cfg(not(feature = "memory-model-checks"))]
        {
            progress = dump_load_round_trip(&progress);
        }

        match progress {
            RunProgress::Complete(result) => return Ok(result),
            RunProgress::FunctionCall(call) => {
                // Method calls on host-backed objects are routed by the
                // receiver uuid; unknown methods return AttributeError, and
                // an unregistered id (e.g. a class-uuid receiver — the
                // harness registers no class types) answers the documented
                // store-miss RuntimeError like a real host.
                if let Some(object_id) = call.object_id {
                    let result = dispatch_method_call(&call.function_name, object_id, &call.args, &mut registry);
                    progress = call.resume(result, PrintWriter::Stdout)?;
                    continue;
                }
                let dispatch_result = dispatch_external_call(&call.function_name, &call.args, &mut registry);
                match dispatch_result {
                    DispatchResult::Sync(return_value) => {
                        progress = call.resume(return_value, PrintWriter::Stdout)?;
                    }
                    DispatchResult::Async(result_value) => {
                        // Store the success result for later resolution
                        pending_results.push((call.call_id, ExtFunctionResult::Return(result_value)));
                        // Continue execution with a pending future
                        progress = call.resume_pending(PrintWriter::Stdout)?;
                    }
                    DispatchResult::AsyncFail(exception) => {
                        // Store the error for later resolution
                        pending_results.push((call.call_id, ExtFunctionResult::Error(exception)));
                        progress = call.resume_pending(PrintWriter::Stdout)?;
                    }
                }
            }
            RunProgress::ResolveFutures(state) => {
                // Hand back each pending result verbatim (Return or Error) so
                // `ResolveFutures::resume` sees both success and failure cases.
                let results: Vec<(u32, ExtFunctionResult)> = state
                    .pending_call_ids()
                    .iter()
                    .filter_map(|p| {
                        pending_results
                            .iter()
                            .position(|(id, _)| id == p)
                            .map(|idx| pending_results.remove(idx))
                    })
                    .collect();

                assert!(
                    !results.is_empty(),
                    "ResolveFutures: no results available for pending calls: {:?}",
                    state.pending_call_ids().iter().collect::<Vec<_>>()
                );

                progress = state.resume(results, PrintWriter::Stdout)?;
            }
            RunProgress::NameLookup(lookup) => {
                // Instance-scoped lookups are lazy attribute reads on a host
                // class instance; plain lookups resolve globals as before.
                if let Some(object_id) = lookup.object_id() {
                    let result = dispatch_instance_attr(&lookup.name, object_id, &registry);
                    progress = lookup.resume(result, PrintWriter::Stdout)?;
                    continue;
                }
                let result = match lookup.name.as_str() {
                    // External functions — resolved as callable Function objects
                    "add_ints" | "concat_strings" | "return_value" | "get_list" | "raise_error" | "make_point"
                    | "make_mutable_point" | "make_user" | "make_empty" | "async_call" | "async_fail" => {
                        NameLookupResult::from(MontyObject::function(lookup.name.clone(), None))
                    }
                    // Non-function constants — resolved as plain values
                    "CONST_INT" => NameLookupResult::from(MontyObject::int(42)),
                    "CONST_STR" => NameLookupResult::from(MontyObject::string("hello".to_string())),
                    #[expect(clippy::approx_constant, reason = "3.14 is the intended test value")]
                    "CONST_FLOAT" => NameLookupResult::from(MontyObject::float(3.14)),
                    "CONST_BOOL" => NameLookupResult::from(MontyObject::bool(true)),
                    "CONST_LIST" => NameLookupResult::from(MontyObject::list([
                        MontyObject::int(1),
                        MontyObject::int(2),
                        MontyObject::int(3),
                    ])),
                    "CONST_NONE" => NameLookupResult::from(MontyObject::none()),
                    // Unknown names → NameError
                    _ => NameLookupResult::Undefined,
                };
                progress = lookup.resume(result, PrintWriter::Stdout)?;
            }
            RunProgress::OsCall(call) => {
                let result = dispatch_os_call(&call.function_call);
                progress = call.resume(result, PrintWriter::Stdout)?;
            }
        }
    }
}

/// Dumps a suspended run and reloads it, so every suspending test case exercises
/// the real dump format rather than only the underlying serde impls.
#[cfg(not(feature = "memory-model-checks"))]
fn dump_load_round_trip(progress: &RunProgress) -> RunProgress {
    let bytes = dump("test.py", None, &[], SessionRef::Running(progress)).expect("failed to dump RunProgress");
    match Dump::load(&bytes).expect("failed to load RunProgress").state {
        Session::Running(progress) => *progress,
        _ => panic!("dumped a running session, loaded something else"),
    }
}

/// Runs the fixture in a REPL, then dumps the idle session, loads it and dumps it again.
///
/// Most fixtures never suspend, so this is what puts their heap (every global the
/// case leaves behind) through the dump codec. The two dumps must match byte for
/// byte, which catches asymmetric serde impls and fields lost on load.
#[cfg(not(feature = "memory-model-checks"))]
fn idle_dump_round_trip(path: &Path, code: &str, config: &TestConfig) -> Result<(), TestFailure> {
    let test_name = path
        .strip_prefix(TEST_CASES_RELATIVE_DIR)
        .unwrap_or(path)
        .display()
        .to_string();
    let failure = |actual: String| TestFailure {
        test_name: test_name.clone(),
        kind: "Dump round-trip".to_string(),
        expected: "identical dumps before and after loading".to_string(),
        actual,
    };
    let mut repl = MontyRepl::new(
        &test_name,
        ResourceTracker::new(config.limits.clone()),
        CompileOptions::default(),
    )
    .with_os_policy(config.os_policy.clone());
    // the case's own outcome was checked by the main run; a raising case still leaves its globals
    let _ = repl.feed_run(code, vec![], PrintWriter::Disabled);

    let first = dump(&test_name, None, &[], SessionRef::Idle(&repl)).map_err(|err| failure(format!("dump: {err}")))?;
    let loaded = Dump::load(&first).map_err(|err| failure(format!("load: {err}")))?;
    let Session::Idle(loaded) = loaded.state else {
        return Err(failure("dumped an idle session, loaded something else".to_string()));
    };
    let second =
        dump(&test_name, None, &[], SessionRef::Idle(&loaded)).map_err(|err| failure(format!("re-dump: {err}")))?;
    if first == second {
        Ok(())
    } else {
        let at = first
            .iter()
            .zip(&second)
            .position(|(a, b)| a != b)
            .unwrap_or(first.len().min(second.len()));
        Err(failure(format!(
            "dumps differ at byte {at} ({} vs {} bytes)",
            first.len(),
            second.len()
        )))
    }
}

/// Split Python code into statements and a final expression to evaluate.
///
/// For Return expectations, the last non-empty line is the expression to evaluate.
/// For Raise/NoException, the entire code is statements (returns None for expression).
///
/// Returns (statements_code, optional_final_expression).
fn split_code_for_module(code: &str, need_return_value: bool) -> (String, Option<String>) {
    let lines: Vec<&str> = code.lines().collect();

    // Find the last non-empty line
    let last_idx = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .expect("Empty code");

    if need_return_value {
        let last_line = lines[last_idx].trim();

        // Check if the last line is a statement (can't be evaluated as an expression)
        // Matches both `assert expr` and `assert(expr)` forms
        if last_line.starts_with("assert ") || last_line.starts_with("assert(") {
            // All code is statements, no expression to evaluate
            (lines[..=last_idx].join("\n"), None)
        } else {
            // Everything except last line is statements, last line is the expression
            let statements = lines[..last_idx].join("\n");
            let expr = last_line.to_string();
            (statements, Some(expr))
        }
    } else {
        // All code is statements (for exception tests or NoException)
        (lines[..=last_idx].join("\n"), None)
    }
}

/// Wraps code in an async context for CPython execution.
///
/// Monty supports top-level `await`, but CPython does not. This function transforms code
/// like:
///
/// ```python
/// async def foo():
///     return 1
/// result = await foo()
/// ```
///
/// Into:
///
/// ```python
/// import asyncio
/// async def __test_main():
///     async def foo():
///         return 1
///     result = await foo()
///     return result  # if need_return_value
/// __test_result__ = asyncio.run(__test_main())
/// ```
fn wrap_code_for_async(code: &str, need_return_value: bool) -> (String, Option<String>) {
    let lines: Vec<&str> = code.lines().collect();

    // Find the last non-empty, non-comment line
    let last_idx = lines
        .iter()
        .rposition(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
        .expect("Empty code");

    // Indent all code by 4 spaces for the function body
    let indented: String = lines
        .iter()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("    {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let return_stmt = if need_return_value {
        // The last non-empty, non-comment line is the expression to return
        let last_line = lines[last_idx].trim();
        format!("\n    return {last_line}")
    } else {
        String::new()
    };

    let wrapped = format!(
        "import asyncio\nasync def __test_main():\n{indented}{return_stmt}\n__test_result__ = asyncio.run(__test_main())"
    );

    if need_return_value {
        (wrapped, Some("__test_result__".to_string()))
    } else {
        (wrapped, None)
    }
}

/// Run the traceback script to get CPython's traceback output for a test file.
///
/// This imports scripts/run_traceback.py via pyo3 and calls `run_file_and_get_traceback()`
/// which executes the file via runpy.run_path() to ensure full traceback information
/// (including caret lines) is preserved.
///
/// When `iter_mode` is true, external function implementations are injected into the
/// file's globals before execution.
///
/// When `async_mode` is true, code is wrapped in an async context before execution.
/// A `mount-fs` case gets a fresh temp directory as `root`, as in the non-traceback path.
fn run_traceback_script(path: &Path, test_name: &str, config: &TestConfig) -> Result<String, TestFailure> {
    // Serialize CPython work across the whole process; see [`CPYTHON_TEST_LOCK`].
    let _cpython_guard = CPYTHON_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let _zone_guard = CpythonTimeZone::apply(config.timezone.as_deref());
    let watchdog = CpythonWatchdog::arm(test_name);
    let traceback = Python::attach(|py| {
        let _recursion_guard = RecursionLimitGuard::new(py);
        let run_traceback = import_run_traceback(py);

        // Get absolute path for the test file
        let abs_path = CANONICAL_WS_DIR
            .join(path)
            .canonicalize()
            .expect("Failed to get absolute path");
        let path_str = abs_path.to_str().expect("Invalid UTF-8 in path");
        // A mount-fs case writes its modules under `root`; the directory must outlive the run.
        let mount_tmpdir = config.mount_fs.then(create_mount_fs_tempdir);
        let mount_root = mount_tmpdir
            .as_ref()
            .map(|tmpdir| tmpdir.path().to_string_lossy().into_owned());

        // Call run_file_and_get_traceback with the recursion limit, iter_mode, and async_mode flags.
        // Only `CPythonTestTimeout` escapes the script's own `except BaseException`; its
        // traceback becomes the actual output so the case fails naming the watchdog.
        let traceback = match run_traceback.call_method1(
            "run_file_and_get_traceback",
            (
                path_str,
                TEST_RECURSION_LIMIT,
                config.iter_mode,
                config.async_mode,
                mount_root,
            ),
        ) {
            Err(err) => format_traceback(py, &err),
            // None means no exception was raised
            Ok(result) if result.is_none() => String::new(),
            Ok(result) => result
                .extract()
                .expect("Failed to extract string from return value of run_file_and_get_traceback"),
        };
        if let Some(tmpdir) = &mount_tmpdir {
            forget_mount_imports(py, tmpdir.path());
        }
        traceback
    });
    watchdog.check(test_name).map(|()| traceback)
}

fn format_traceback(py: Python<'_>, exc: &PyErr) -> String {
    let run_traceback = import_run_traceback(py);
    let exc_value = exc.value(py);
    let return_value = run_traceback
        .call_method1("format_full_traceback", (exc_value,))
        .expect("Failed to call format_full_traceback");
    return_value
        .extract()
        .expect("failed to extract string from return value of format_full_traceback")
}

/// Process-wide mutex serializing CPython test execution.
///
/// CPython 3.13+ free-threaded builds (which this harness targets via the
/// `cpython-3.14.X+freethreaded-...` Python install) drop the GIL, so
/// `Python::attach` no longer serializes by itself. That's a problem for any
/// fixture that mutates *process-global* interpreter state — most notably
/// `sys.setrecursionlimit`, used by `recursion__*` and `json__dumps_recursion`
/// to align CPython's recursion budget with Monty's. Without this lock, two
/// fixtures running in parallel can interleave save/set/restore around the
/// shared limit and either clobber each other's restore or leak a low limit
/// into unrelated tests, where the next recursive Python operation (regex
/// parse, traceback formatting, ...) blows up.
///
/// The lock is held for the entire CPython side of each fixture: setup,
/// user code execution, and any post-mortem formatting. Monty's runner is
/// not affected and continues to run concurrently with other Monty cases.
static CPYTHON_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Points CPython's local zone at the header's `timezone` for one fixture and
/// puts `TZ` back after it, so `astimezone()`, `timestamp()` and `%Z` read the
/// same zone Monty's side was configured with. The whole CPython side of a case
/// runs under [`CPYTHON_TEST_LOCK`], so this process-global edit races nothing;
/// `time.tzset` is POSIX-only, which is why Windows skips these cases instead.
struct CpythonTimeZone {
    previous: Option<String>,
}

impl CpythonTimeZone {
    /// Applies `zone`, remembering whatever `TZ` held.
    ///
    /// A case without a `timezone` key gets UTC, the zone Monty defaults
    /// to: leaving CPython on the host's zone would make the two sides disagree
    /// on every unmarked case that reads the local zone, on whichever developer
    /// machine or CI runner is not itself UTC.
    fn apply(zone: Option<&str>) -> Option<Self> {
        // `time.tzset` is POSIX-only. Windows already skips the cases that name
        // a zone, so there is nothing to apply and nothing to restore there.
        if cfg!(windows) {
            return None;
        }
        Python::attach(|py| {
            let previous = Self::set(py, Some(zone.unwrap_or("UTC")));
            Some(Self { previous })
        })
    }

    /// Sets or clears `TZ` and re-reads it, returning the previous value.
    ///
    /// Through `os.putenv`, not `os.environ`: `test_fixtures.py` replaces the
    /// latter with a `VirtualEnviron` overlay, while `tzset` reads the real one.
    fn set(py: Python<'_>, value: Option<&str>) -> Option<String> {
        let previous = env::var("TZ").ok();
        let os = py.import("os").expect("os unavailable");
        match value {
            Some(name) => os.call_method1("putenv", ("TZ", name)),
            None => os.call_method1("unsetenv", ("TZ",)),
        }
        .expect("failed to update TZ");
        py.import("time")
            .and_then(|time| time.call_method0("tzset"))
            .expect("time.tzset failed");
        previous
    }
}

impl Drop for CpythonTimeZone {
    fn drop(&mut self) {
        Python::attach(|py| Self::set(py, self.previous.as_deref()));
    }
}

/// Soft deadline for the CPython side of one fixture; the slowest legitimate
/// case takes well under a second, so reaching this means a hang.
const CPYTHON_SOFT_TIMEOUT: Duration = Duration::from_secs(30);
/// Extra time an interrupted case gets before the whole run is aborted.
const CPYTHON_HARD_GRACE: Duration = Duration::from_secs(30);

/// Where a fixture's CPython run stands, shared by its thread and the watchdog.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchdogState {
    /// The fixture is still running.
    Running,
    /// The watchdog raised `CPythonTestTimeout` in the fixture's thread.
    Interrupted,
    /// The fixture returned; an interrupt must no longer be raised.
    Finished,
}

/// Watchdog for the CPython side of one fixture, armed before `Python::attach`.
///
/// CPython cases hold [`CPYTHON_TEST_LOCK`], so one case that never returns
/// (an unbounded dict-probe restart, say) stalls every worker thread until CI
/// kills the job without naming a test. Past [`CPYTHON_SOFT_TIMEOUT`] the
/// watchdog raises `CPythonTestTimeout` in the test thread (delivered at its
/// next bytecode boundary) and the case fails through [`Self::check`] even if
/// the fixture catches it; a thread stuck in C code never gets there, so after
/// [`CPYTHON_HARD_GRACE`] more the process exits, naming the test.
struct CpythonWatchdog {
    /// Checked and advanced under one lock, so an interrupt is never raised
    /// after the fixture finished and cannot land on this thread's next case.
    state: Arc<Mutex<WatchdogState>>,
    /// `threading.get_ident()` of the fixture's thread, the interrupt's target.
    thread_ident: u64,
    /// Dropping the sender wakes the watchdog thread, which then exits.
    _alive: mpsc::Sender<()>,
}

impl CpythonWatchdog {
    /// Start watching the current thread's run of `test_name`; keep the guard alive until it ends.
    fn arm(test_name: &str) -> Self {
        let thread_ident: u64 = Python::attach(|py| {
            py.import("threading")
                .and_then(|threading| threading.call_method0("get_ident"))
                .and_then(|ident| ident.extract())
        })
        .expect("Failed to read threading.get_ident()");
        let state = Arc::new(Mutex::new(WatchdogState::Running));
        let (alive, rx) = mpsc::channel::<()>();
        let test_name = test_name.to_owned();
        let interrupt_state = Arc::clone(&state);
        thread::spawn(move || {
            if !matches!(rx.recv_timeout(CPYTHON_SOFT_TIMEOUT), Err(RecvTimeoutError::Timeout)) {
                return;
            }
            eprintln!("watchdog: CPython side of {test_name} exceeded {CPYTHON_SOFT_TIMEOUT:?}, interrupting it");
            // Attaching blocks while the test thread holds the GIL inside C code, so
            // interrupt from yet another thread and keep the hard deadline ticking here.
            thread::spawn(move || {
                Python::attach(|py| {
                    let mut state = interrupt_state.lock().unwrap_or_else(PoisonError::into_inner);
                    if *state == WatchdogState::Running {
                        import_script(py, "cpython_watchdog")
                            .call_method1("interrupt_thread", (thread_ident,))
                            .expect("Failed to call cpython_watchdog.interrupt_thread");
                        *state = WatchdogState::Interrupted;
                    }
                });
            });
            if !matches!(rx.recv_timeout(CPYTHON_HARD_GRACE), Err(RecvTimeoutError::Timeout)) {
                return;
            }
            eprintln!(
                "watchdog: CPython side of {test_name} still running {CPYTHON_HARD_GRACE:?} after being interrupted, aborting the test run"
            );
            process::exit(1);
        });
        Self {
            state,
            thread_ident,
            _alive: alive,
        }
    }

    /// Fail the case if the watchdog interrupted the run. Checked once the run
    /// returns, because a fixture's `except BaseException` can swallow the interrupt.
    fn check(&self, test_name: &str) -> Result<(), TestFailure> {
        if *self.state.lock().unwrap_or_else(PoisonError::into_inner) == WatchdogState::Interrupted {
            Err(TestFailure {
                test_name: test_name.to_owned(),
                kind: "CPython watchdog".to_owned(),
                expected: format!("completion within {CPYTHON_SOFT_TIMEOUT:?}"),
                actual: "interrupted by the watchdog".to_owned(),
            })
        } else {
            Ok(())
        }
    }
}

impl Drop for CpythonWatchdog {
    fn drop(&mut self) {
        // Released before attaching: the interrupting thread takes the lock while attached.
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = WatchdogState::Finished;
        // An interrupt raised but not yet delivered would surface in this thread's
        // next case; if it lands inside this very call, the error is that delivery.
        Python::attach(|py| {
            let _ = import_script(py, "cpython_watchdog").call_method1("clear_pending", (self.thread_ident,));
        });
    }
}

/// RAII guard that snapshots `sys.getrecursionlimit()` on construction and
/// restores it on drop.
///
/// Combined with [`CPYTHON_TEST_LOCK`], this gives each CPython fixture a
/// clean recursion limit on entry and ensures whatever it sets is rolled
/// back before any other fixture observes it.
struct RecursionLimitGuard<'py> {
    sys: Bound<'py, PyModule>,
    saved: usize,
}

impl<'py> RecursionLimitGuard<'py> {
    fn new(py: Python<'py>) -> Self {
        let sys = py.import("sys").expect("Failed to import sys");
        let saved = sys
            .call_method0("getrecursionlimit")
            .expect("Failed to call sys.getrecursionlimit")
            .extract()
            .expect("Failed to extract sys.getrecursionlimit");
        Self { sys, saved }
    }
}

impl Drop for RecursionLimitGuard<'_> {
    fn drop(&mut self) {
        // Best-effort restore; if this somehow fails we let the test that
        // mutated the limit stand, since panicking from Drop would obscure
        // the original test outcome.
        let _ = self.sys.call_method1("setrecursionlimit", (self.saved,));
    }
}

/// Import the run_traceback module
fn import_run_traceback(py: Python<'_>) -> Bound<'_, PyModule> {
    import_script(py, "run_traceback")
}

/// Import a helper module from the repo's `scripts/` directory, putting that
/// directory on `sys.path` first so the binary works from any cwd.
fn import_script<'py>(py: Python<'py>, name: &str) -> Bound<'py, PyModule> {
    let sys = py.import("sys").expect("Failed to import sys");
    let sys_path = sys.getattr("path").expect("Failed to get sys.path");
    // First, not merely present: a same-named module earlier on the path must not shadow ours.
    let first: Option<String> = sys_path.get_item(0).ok().and_then(|entry| entry.extract().ok());
    if first.as_deref() != Some(SCRIPTS_DIR) {
        sys_path
            .call_method1("insert", (0, SCRIPTS_DIR))
            .expect("Failed to add scripts to sys.path");
    }
    py.import(name)
        .unwrap_or_else(|err| panic!("Failed to import scripts/{name}.py: {err}"))
}

/// Import `test_fixtures` (lazily, cached by pyo3) and return the module.
///
/// Every CPython test pulls the `exported_globals` dict out of this module
/// to populate its globals. `ensure_python_modules_imported` calls this
/// once to run the module's top-level code (dataclass definitions and the
/// `os.environ` monkey-patch) before any test thread races on it; later
/// calls return the cached `sys.modules` entry.
fn import_shared_test_globals(py: Python<'_>) -> Bound<'_, PyModule> {
    import_script(py, "test_fixtures")
}

/// Result from CPython execution - either a value to compare, or an early return.
enum CpythonResult {
    /// Value to compare against expectation
    Value(String),
    /// No value to compare (NoException test succeeded)
    NoValue,
    /// Test failed with this error
    Failed(TestFailure),
}

/// Try to run a test through CPython, returning Ok(()) on success or Err with failure details.
///
/// This function executes the same Python code via CPython (using pyo3) and
/// compares the result with the expected value. This ensures Monty behaves
/// identically to CPython.
///
/// Code is executed at module level (not wrapped in a function) so that
/// `global` keyword semantics work correctly.
///
/// RefCounts tests are skipped as they're Monty-specific.
/// Traceback tests use scripts/run_traceback.py for reliable caret line support.
fn try_run_cpython_test(
    path: &Path,
    code: &str,
    expectation: &Expectation,
    config: &TestConfig,
) -> Result<(), TestFailure> {
    // Ensure Python modules are imported before parallel tests access them.
    // This prevents race conditions during module initialization.
    ensure_python_modules_imported();

    // Skip RefCounts tests - only relevant for Monty
    if matches!(expectation, Expectation::RefCounts(_)) {
        return Ok(());
    }

    let test_name = path
        .strip_prefix(TEST_CASES_RELATIVE_DIR)
        .unwrap_or(path)
        .display()
        .to_string();

    // Traceback tests use the external script for reliable caret line support
    if let Expectation::Traceback(expected) = expectation {
        let result = run_traceback_script(path, &test_name, config)?;
        if result != *expected {
            return Err(TestFailure {
                test_name,
                kind: "CPython traceback".to_string(),
                expected: expected.clone(),
                actual: result,
            });
        }
        return Ok(());
    }

    // For mount-fs tests, create a fresh temp directory and inject `root` as a real Path.
    // The TempDir must outlive the test execution so the directory isn't cleaned up early.
    let mount_tmpdir = if config.mount_fs {
        Some(create_mount_fs_tempdir())
    } else {
        None
    };
    // `root` also goes first on `sys.path`, as Monty imports from its cwd `/mnt`.
    let mount_root_setup: Option<String> = mount_tmpdir.as_ref().map(|tmpdir| {
        let tmpdir_path = tmpdir.path().to_string_lossy().to_string();
        format!(
            "from pathlib import Path as _Path; import sys as _sys; root = _Path('{}'); _sys.path.insert(0, str(root))",
            tmpdir_path.replace('\\', "\\\\").replace('\'', "\\'")
        )
    });

    let need_return_value = matches!(
        expectation,
        Expectation::Return(_) | Expectation::ReturnStr(_) | Expectation::ReturnType(_)
    );

    // Use async wrapper for tests with top-level await
    let (statements, maybe_expr) = if config.async_mode {
        wrap_code_for_async(code, need_return_value)
    } else {
        split_code_for_module(code, need_return_value)
    };

    // Serialize CPython work across the whole process; see [`CPYTHON_TEST_LOCK`].
    let _cpython_guard = CPYTHON_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let _zone_guard = CpythonTimeZone::apply(config.timezone.as_deref());
    let watchdog = CpythonWatchdog::arm(&test_name);
    let result: CpythonResult = Python::attach(|py| {
        let _recursion_guard = RecursionLimitGuard::new(py);
        // Execute statements at module level
        let globals = PyDict::new(py);

        // Inject the shared CPython-side fixtures (iter-mode external
        // functions) into every test's globals from the
        // single `exported_globals` dict in `test_fixtures.py`. The
        // module is imported once and cached, so this is just an
        // `update()` of a small dict — no re-exec per test.
        let shared = import_shared_test_globals(py);
        let exported = shared
            .getattr("exported_globals")
            .expect("test_fixtures.exported_globals missing");
        globals
            .call_method1("update", (exported,))
            .expect("Failed to merge shared test globals");

        // NOTE: we deliberately do NOT set `__name__ = '__main__'` by default.
        // Doing so makes CPython qualify function names in some error messages
        // (`__main__.f() argument ...`), which Monty does not, breaking
        // exception-message parity for several `function__err_*` cases.
        if config.cpython_main_module {
            globals
                .set_item("__name__", "__main__")
                .expect("Failed to seed __name__ for CPython");
            // A script run has an absolute `__file__`, as Monty's does.
            globals
                .set_item("__file__", CANONICAL_WS_DIR.join(path).to_string_lossy())
                .expect("Failed to seed __file__ for CPython");
        }

        // For mount-fs tests, inject `root` variable pointing to real temp directory.
        if let Some(ref setup_code) = mount_root_setup {
            let setup_cstr = CString::new(setup_code.as_str()).expect("Invalid C string in mount-fs setup");
            py.run(&setup_cstr, Some(&globals), None)
                .expect("Failed to set up mount-fs root for CPython");
        }

        // Run the statements
        let statements_cstr = CString::new(statements.as_str()).expect("Invalid C string in statements");
        let stmt_result = py.run(&statements_cstr, Some(&globals), None);

        // Handle exception during statement execution
        if let Err(e) = stmt_result {
            if matches!(expectation, Expectation::NoException) {
                return CpythonResult::Failed(TestFailure {
                    test_name: test_name.clone(),
                    kind: "CPython unexpected exception".to_string(),
                    expected: "no exception".to_string(),
                    actual: format_traceback(py, &e),
                });
            }
            if matches!(expectation, Expectation::Raise(_)) {
                return CpythonResult::Value(format_cpython_exception(py, &e));
            }
            return CpythonResult::Failed(TestFailure {
                test_name: test_name.clone(),
                kind: "CPython unexpected exception".to_string(),
                expected: "success".to_string(),
                actual: format_traceback(py, &e),
            });
        }

        // If we have an expression to evaluate, evaluate it
        if let Some(expr) = maybe_expr {
            let expr_cstr = CString::new(expr.as_str()).expect("Invalid C string in expr");
            match py.eval(&expr_cstr, Some(&globals), None) {
                Ok(result) => {
                    // Code returned successfully - format based on expectation type
                    match expectation {
                        Expectation::Return(_) => CpythonResult::Value(result.repr().unwrap().to_string()),
                        Expectation::ReturnStr(_) => CpythonResult::Value(result.str().unwrap().to_string()),
                        Expectation::ReturnType(_) => {
                            CpythonResult::Value(result.get_type().name().unwrap().to_string())
                        }
                        Expectation::Raise(expected) => CpythonResult::Failed(TestFailure {
                            test_name: test_name.clone(),
                            kind: "CPython exception".to_string(),
                            expected: expected.clone(),
                            actual: "no exception raised".to_string(),
                        }),
                        // Traceback tests are handled by run_traceback_script above
                        Expectation::Traceback(_) | Expectation::NoException | Expectation::RefCounts(_) => {
                            unreachable!()
                        }
                    }
                }
                Err(e) => {
                    // Expression raised an exception
                    if matches!(expectation, Expectation::NoException) {
                        return CpythonResult::Failed(TestFailure {
                            test_name: test_name.clone(),
                            kind: "CPython unexpected exception".to_string(),
                            expected: "no exception".to_string(),
                            actual: format_traceback(py, &e),
                        });
                    }
                    if matches!(expectation, Expectation::Raise(_)) {
                        return CpythonResult::Value(format_cpython_exception(py, &e));
                    }
                    // Traceback tests are handled by run_traceback_script above
                    CpythonResult::Failed(TestFailure {
                        test_name: test_name.clone(),
                        kind: "CPython unexpected exception".to_string(),
                        expected: "success".to_string(),
                        actual: format_traceback(py, &e),
                    })
                }
            }
        } else {
            // No expression to evaluate
            // Traceback tests are handled by run_traceback_script above
            if let Expectation::Raise(expected) = expectation {
                return CpythonResult::Failed(TestFailure {
                    test_name: test_name.clone(),
                    kind: "CPython exception".to_string(),
                    expected: expected.clone(),
                    actual: "no exception raised".to_string(),
                });
            }
            CpythonResult::NoValue // NoException expectation - success
        }
    });
    if let Some(tmpdir) = &mount_tmpdir {
        Python::attach(|py| forget_mount_imports(py, tmpdir.path()));
    }

    watchdog.check(&test_name)?;
    match result {
        CpythonResult::Value(actual) => {
            let expected = expectation.expected_value();
            if actual != expected {
                return Err(TestFailure {
                    test_name,
                    kind: "CPython result".to_string(),
                    expected: expected.to_string(),
                    actual,
                });
            }
            Ok(())
        }
        CpythonResult::NoValue => Ok(()),
        CpythonResult::Failed(failure) => Err(failure),
    }
}

/// Undoes a `mount-fs` case's imports in the shared interpreter: takes `root`
/// off `sys.path` and evicts the finders and modules under it, so the next case
/// (with its own `root`) imports its own files.
fn forget_mount_imports(py: Python<'_>, root: &Path) {
    let code = c"
import os, sys
root = str(root)
def under_root(path):
    return isinstance(path, str) and (path == root or path.startswith(root + os.sep))
if root in sys.path:
    sys.path.remove(root)
for path in [path for path in sys.path_importer_cache if under_root(path)]:
    del sys.path_importer_cache[path]
for name, module in list(sys.modules.items()):
    if under_root(getattr(module, '__file__', None)):
        del sys.modules[name]
";
    let globals = PyDict::new(py);
    globals.set_item("root", root).expect("Failed to pass the mount root");
    py.run(code, Some(&globals), None)
        .expect("Failed to forget the mount-fs imports");
}

/// Format a CPython exception into the expected format.
fn format_cpython_exception(py: Python<'_>, e: &PyErr) -> String {
    let exc_type = e.get_type(py).name().unwrap();
    let exc_message: String = e
        .value(py)
        .getattr("args")
        .and_then(|args| args.get_item(0))
        .and_then(|item| item.extract())
        .unwrap_or_default();

    if exc_message.is_empty() {
        format!("{exc_type}()")
    } else if exc_message.contains('\'') {
        // Use double quotes when message contains single quotes (like Python's repr)
        format!("{exc_type}(\"{exc_message}\")")
    } else {
        // Use single quotes (default Python repr format)
        format!("{exc_type}('{exc_message}')")
    }
}

/// Timeout duration for Monty tests.
///
/// Tests that exceed this duration are considered to be hanging (infinite loop)
/// and will fail with a timeout error. Generous, because the cases run in
/// parallel in a debug build on small CI runners: `recursion__deep_hash.py`
/// takes about a second alone and has exceeded 4s there. Disabled under miri
/// since the interpreter overhead makes normal tests exceed the limit.
const TEST_TIMEOUT: Duration = if cfg!(miri) {
    Duration::from_mins(10)
} else {
    Duration::from_secs(15)
};

/// Result from running a test with a timeout.
enum TimeoutResult<T> {
    /// The closure completed successfully.
    Ok(T),
    /// The closure panicked with the given message.
    Panicked(String),
    /// The timeout was exceeded.
    TimedOut,
}

/// Runs a closure with a timeout, returning an error if it exceeds the duration or panics.
///
/// Spawns the closure in a separate thread and waits for the result with a timeout.
/// Distinguishes between three cases:
/// - Success: the closure returned normally
/// - Panic: the closure panicked (detected via channel disconnect + catch_unwind)
/// - Timeout: the timeout was exceeded (possible infinite loop)
///
/// Note that if a timeout occurs, the spawned thread will continue running in the
/// background (Rust doesn't support killing threads), but the test will fail immediately.
fn run_with_timeout<F, T>(timeout: Duration, f: F) -> TimeoutResult<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        // Catch panics so we can report them properly instead of as timeouts
        let result = panic::catch_unwind(AssertUnwindSafe(f));
        match result {
            Ok(value) => {
                let _ = tx.send(Ok(value));
            }
            Err(panic_payload) => {
                // Extract panic message from the payload
                let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                let _ = tx.send(Err(msg));
            }
        }
    });

    match rx.recv_timeout(timeout) {
        Ok(Ok(value)) => TimeoutResult::Ok(value),
        Ok(Err(panic_msg)) => TimeoutResult::Panicked(panic_msg),
        Err(RecvTimeoutError::Timeout) => TimeoutResult::TimedOut,
        // Disconnected without sending means something went very wrong
        Err(RecvTimeoutError::Disconnected) => {
            TimeoutResult::Panicked("thread terminated without sending result".to_string())
        }
    }
}

/// Test function that runs each fixture through Monty.
///
/// Handles xfail with strict semantics: if a test's header sets `xfail = ['monty']`, it must fail.
/// If an xfail test passes unexpectedly, that's an error.
fn run_test_cases_monty(path: &Path) -> Result<(), Box<dyn Error>> {
    // Joined onto the workspace rather than read relative to the process cwd:
    // the harness never changes directory, so a CPython fixture that calls
    // `os.chdir` cannot race another thread's fixture read.
    let path = CANONICAL_WS_DIR.join(path).canonicalize()?;
    let (code, expectation, config) = parse_fixture(&fs::read_to_string(&path)?);
    run_monty_case(&path, config.xfail_monty, move |path| {
        if config.mount_fs {
            try_run_mount_fs_test(path, &code, &expectation, &config)
        } else if config.iter_mode {
            try_run_iter_test(path, &code, &expectation, &config)
        } else {
            try_run_test(path, &code, &expectation, &config)?;
            // Suspending cases already round-trip at every host call; this covers the rest.
            // Not for xfail cases, whose expected failure must come from the run itself.
            #[cfg(not(feature = "memory-model-checks"))]
            if !config.xfail_monty {
                idle_dump_round_trip(path, &code, &config)?;
            }
            Ok(())
        }
    })
}

/// Runs a Monty case with the harness timeout and failure reporting.
fn run_monty_case(
    path: &Path,
    xfail_monty: bool,
    run: impl FnOnce(&Path) -> Result<(), TestFailure> + Send + 'static,
) -> Result<(), Box<dyn Error>> {
    let path = path.strip_prefix(CANONICAL_WS_DIR.as_path())?;
    let test_name = path
        .strip_prefix(TEST_CASES_RELATIVE_DIR)
        .unwrap_or(path)
        .display()
        .to_string();
    let path = path.to_owned();
    let result = run_with_timeout(TEST_TIMEOUT, move || run(&path));

    // Handle timeout/panic errors from the test thread
    let result = match result {
        TimeoutResult::Ok(inner_result) => inner_result,
        TimeoutResult::Panicked(panic_msg) => Err(TestFailure {
            test_name: test_name.clone(),
            kind: "Panic".to_string(),
            expected: "no panic".to_string(),
            actual: format!("test panicked: {panic_msg}"),
        }),
        TimeoutResult::TimedOut => Err(TestFailure {
            test_name: test_name.clone(),
            kind: "Timeout".to_string(),
            expected: format!("completion within {TEST_TIMEOUT:?}"),
            actual: format!("test timed out after {TEST_TIMEOUT:?} (possible infinite loop)"),
        }),
    };

    if xfail_monty {
        // Strict xfail: test must fail; if it passed, xfail should be removed
        assert!(
            result.is_err(),
            "[{test_name}] Test marked xfail monty passed unexpectedly. Remove xfail if the test is now fixed."
        );
    } else if let Err(failure) = result {
        panic!("{failure}");
    }
    Ok(())
}

/// Test function that runs each fixture through CPython.
///
/// Handles xfail with strict semantics: if a test's header sets `xfail = ['cpython']`, it must fail.
/// If an xfail test passes unexpectedly, that's an error.
fn run_test_cases_cpython(path: &Path) -> Result<(), Box<dyn Error>> {
    // A fixture's expected failure must not hide an incompatible test interpreter.
    if let Err(message) = &*CPYTHON_VERSION_CHECK {
        return Err(message.clone().into());
    }

    // Joined onto the workspace rather than read relative to the process cwd:
    // the harness never changes directory, so a CPython fixture that calls
    // `os.chdir` cannot race another thread's fixture read.
    let path = CANONICAL_WS_DIR.join(path).canonicalize()?;
    let path = path.strip_prefix(CANONICAL_WS_DIR.as_path())?;

    let content = fs::read_to_string(CANONICAL_WS_DIR.join(path))?;
    let (code, expectation, config) = parse_fixture(&content);
    let test_name = path
        .strip_prefix(TEST_CASES_RELATIVE_DIR)
        .unwrap_or(path)
        .display()
        .to_string();

    // Skip CPython tests that rely on POSIX path semantics when running on Windows,
    // and `timezone` cases, which need the POSIX-only `time.tzset`.
    if cfg!(windows) && (config.skip_cpython_windows || config.timezone.is_some()) {
        return Ok(());
    }

    if config.cpython_requires_decimal {
        let has_accelerator = Python::attach(|py| match py.import("_decimal") {
            Ok(_) => Ok(true),
            Err(err) if err.is_instance_of::<PyImportError>(py) => Ok(false),
            Err(err) => Err(err),
        })?;
        if !has_accelerator {
            eprintln!("[{test_name}] skipping CPython case: _decimal unavailable");
            return Ok(());
        }
    }

    let result = try_run_cpython_test(path, &code, &expectation, &config);

    if config.xfail_cpython {
        // Strict xfail: test must fail; if it passed, xfail should be removed
        assert!(
            result.is_err(),
            "[{test_name}] Test marked xfail cpython passed unexpectedly. Remove xfail if the test is now fixed."
        );
    } else if let Err(failure) = result {
        panic!("{failure}");
    }
    Ok(())
}

#[cfg(not(feature = "cpython-tests"))]
datatest_stable::harness! {
    { test = run_test_cases_monty, root = TEST_CASES_DIR, pattern = r"^.*\.py$" },
    { test = run_test_cases_cpython, root = TEST_CASES_DIR, pattern = r"^.*\.py$" },
}

#[cfg(feature = "cpython-tests")]
datatest_stable::harness! {
    { test = run_test_cases_monty, root = TEST_CASES_DIR, pattern = r"^.*\.py$" },
    { test = run_test_cases_cpython, root = TEST_CASES_DIR, pattern = r"^.*\.py$" },
    { test = run_test_cases_monty_stdlib, root = STDLIB_TESTS_DIR, pattern = suite_pattern() },
    { test = run_test_cases_cpython_stdlib, root = STDLIB_TESTS_DIR, pattern = suite_pattern() },
    { test = run_type_check_stdlib, root = STDLIB_TESTS_DIR, pattern = suite_pattern() },
}

#[cfg(test)]
#[path = "../tests/units/create_exclusive.rs"]
mod create_exclusive_tests;
