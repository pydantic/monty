//! Tests for OS function calls.
//!
//! Verifies that Path filesystem methods and os module functions yield
//! `RunProgress::OsCall` with the correct `OsFunction` variant and arguments,
//! and that return values are correctly used by Python code.

use monty::{Dump, MontyRepl, MontyRun, ReplProgress, RunProgress, Session, SessionRef, dump};
use monty_types::{
    CallArgs, CompileOptions, DateTimeSource, ExcType, ExtFunctionResult, FileMode, MontyDate, MontyDateTime,
    MontyException, MontyFileHandle, MontyObject, OsFunctionCall, OsPolicy, PrintWriter, ResourceLimits,
    ResourceTracker, ScanArgs, SleepMode, dir_stat, file_stat,
    scan::{EntryInfo, ScanEntry, ScanReply, scan_reply},
};

/// Expose clock and sleep calls to the mock host.
fn host_runner(code: &str) -> MontyRun {
    let os_policy = OsPolicy {
        datetime: DateTimeSource::CallHost,
        sleep: SleepMode::CallHost,
        ..OsPolicy::default()
    };
    MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default())
        .unwrap()
        .with_os_policy(os_policy)
}

/// Helper to run code and extract the OsCall progress.
///
/// Runs the provided Python code and asserts that it yields an `OsCall`.
/// Returns the OS function name (stable `OsFunctionCall::name` string) and
/// positional args projected via `to_args`. State is resumed with a mock
/// result to properly clean up ref counts.
fn run_to_oscall(code: &str) -> (&'static str, Vec<MontyObject>) {
    let runner = host_runner(code);
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    match progress {
        RunProgress::OsCall(call) => {
            let mock_result = mock_oscall_result(&call.function_call);
            let function = call.function_call.name();
            let args = positional(&call.function_call.clone().to_args());
            let _ = call.resume(mock_result, PrintWriter::Stdout);
            (function, args)
        }
        _ => panic!("expected OsCall, got {progress:?}"),
    }
}

/// Returns a `MontyObject` shaped like a plausible host response for `call`.
fn mock_oscall_result(call: &OsFunctionCall) -> MontyObject {
    match call {
        OsFunctionCall::Exists(_)
        | OsFunctionCall::IsFile(_)
        | OsFunctionCall::IsDir(_)
        | OsFunctionCall::IsSymlink(_) => MontyObject::bool(true),
        OsFunctionCall::ReadText(_) | OsFunctionCall::Resolve(_) | OsFunctionCall::Absolute(_) => {
            MontyObject::string("mock".to_owned())
        }
        OsFunctionCall::ReadBytes(_) => MontyObject::bytes(vec![]),
        OsFunctionCall::WriteBytesAt(args) => MontyObject::int(i64::try_from(args.data.len()).unwrap()),
        OsFunctionCall::Stat(_) => MontyObject::none(),
        OsFunctionCall::Iterdir(_) => MontyObject::list([]),
        OsFunctionCall::Scan(_) => scan_reply([]),
        OsFunctionCall::WriteText(_)
        | OsFunctionCall::WriteBytes(_)
        | OsFunctionCall::AppendText(_)
        | OsFunctionCall::AppendBytes(_)
        | OsFunctionCall::Mkdir(_)
        | OsFunctionCall::Unlink(_)
        | OsFunctionCall::Rmdir(_)
        | OsFunctionCall::Rename(_) => MontyObject::none(),
        OsFunctionCall::Open(_) => MontyObject::file_handle(MontyFileHandle {
            path: "mock".to_owned(),
            mode: "r".parse::<FileMode>().unwrap(),
            position: 0,
        }),
        OsFunctionCall::CreateExclusive(args) => MontyObject::file_handle(MontyFileHandle {
            path: args.path.as_str().to_owned(),
            mode: args.mode,
            position: 0,
        }),
        OsFunctionCall::Getenv(_) => MontyObject::string("mock_env_value".to_owned()),
        OsFunctionCall::GetEnviron => MontyObject::dict([]),
        OsFunctionCall::DateToday => MontyObject::date(MontyDate {
            year: 2023,
            month: 11,
            day: 14,
        }),
        OsFunctionCall::Time(_) => MontyObject::float(1_700_000_000.0),
        OsFunctionCall::Sleep(_)
        | OsFunctionCall::SystemSleep(_)
        | OsFunctionCall::AsyncSleep(_)
        | OsFunctionCall::AsyncSystemSleep(_) => MontyObject::none(),
        // never mocked: these tests import nothing the sandbox lacks and ask no host for hints
        OsFunctionCall::Import(_)
        | OsFunctionCall::ImportStubs(_)
        | OsFunctionCall::ImportTypeFile(_)
        | OsFunctionCall::GetTypeHints(_) => MontyObject::dict([]),
        OsFunctionCall::DateTimeNow(_) => MontyObject::datetime(MontyDateTime {
            year: 2023,
            month: 11,
            day: 14,
            hour: 22,
            minute: 13,
            second: 20,
            microsecond: 0,
            offset_seconds: None,
            timezone_name: None,
        }),
        OsFunctionCall::Urandom(args) => MontyObject::bytes(vec![0; usize::try_from(args.size).unwrap()]),
    }
}

/// Helper to run code, provide an OS call result, and get the final value.
fn run_oscall_with_result(code: &str, mock_result: MontyObject) -> (&'static str, Vec<MontyObject>, MontyObject) {
    let runner = host_runner(code);
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    match progress {
        RunProgress::OsCall(call) => {
            let function = call.function_call.name();
            let args = positional(&call.function_call.clone().to_args());
            let resumed = call.resume(mock_result, PrintWriter::Stdout).unwrap();
            let final_result = resumed.into_complete().expect("expected Complete after resume");
            (function, args, final_result)
        }
        _ => panic!("expected OsCall, got {progress:?}"),
    }
}

// =============================================================================
// Verify each OsFunction variant yields correctly
// =============================================================================

#[test]
fn path_exists() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/tmp/test.txt').exists()");
    assert_eq!(func, "Path.exists");
    assert_eq!(args, vec![MontyObject::path("/tmp/test.txt".to_owned())]);
}

#[test]
fn path_is_file() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/tmp/test.txt').is_file()");
    assert_eq!(func, "Path.is_file");
    assert_eq!(args, vec![MontyObject::path("/tmp/test.txt".to_owned())]);
}

#[test]
fn path_is_dir() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/tmp').is_dir()");
    assert_eq!(func, "Path.is_dir");
    assert_eq!(args, vec![MontyObject::path("/tmp".to_owned())]);
}

#[test]
fn path_is_symlink() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/tmp/link').is_symlink()");
    assert_eq!(func, "Path.is_symlink");
    assert_eq!(args, vec![MontyObject::path("/tmp/link".to_owned())]);
}

#[test]
fn path_read_text() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/tmp/file.txt').read_text()");
    assert_eq!(func, "Path.read_text");
    assert_eq!(args, vec![MontyObject::path("/tmp/file.txt".to_owned())]);
}

#[test]
fn path_read_bytes() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/tmp/file.bin').read_bytes()");
    assert_eq!(func, "Path.read_bytes");
    assert_eq!(args, vec![MontyObject::path("/tmp/file.bin".to_owned())]);
}

#[test]
fn path_append_methods_forward_the_path_and_data() {
    let path = MontyObject::path("/log".to_owned());
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/log').append_text('more')");
    assert_eq!(func, "Path.append_text");
    assert_eq!(args, vec![path.clone(), MontyObject::string("more".to_owned())]);

    let (func, args) = run_to_oscall("from pathlib import Path; Path.append_bytes(Path('/log'), b'more')");
    assert_eq!(func, "Path.append_bytes");
    assert_eq!(args, vec![path.clone(), MontyObject::bytes(b"more".to_vec())]);

    let (func, args) = run_to_oscall(r"from pathlib import Path; Path('/log').append_bytes(bytearray(b'\x00\xff'))");
    assert_eq!(func, "Path.append_bytes");
    assert_eq!(args, vec![path, MontyObject::bytes(vec![0, 255])]);
}

#[test]
fn path_stat() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/tmp/file.txt').stat()");
    assert_eq!(func, "Path.stat");
    assert_eq!(args, vec![MontyObject::path("/tmp/file.txt".to_owned())]);
}

#[test]
fn path_iterdir() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/tmp').iterdir()");
    assert_eq!(func, "Path.iterdir");
    assert_eq!(args, vec![MontyObject::path("/tmp".to_owned())]);
}

#[test]
fn path_resolve() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('./relative').resolve()");
    assert_eq!(func, "Path.resolve");
    assert_eq!(args, vec![MontyObject::path("/relative".to_owned())]);
}

#[test]
fn path_absolute() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('./relative').absolute()");
    assert_eq!(func, "Path.absolute");
    assert_eq!(args, vec![MontyObject::path("/relative".to_owned())]);
}

// =============================================================================
// Working directory: relative paths resolve against it before reaching the host
// =============================================================================

/// Starts `code` with the working directory set to `cwd` and returns the first
/// typed OS call. The call is answered with a mock result so
/// the run winds down cleanly instead of dropping live stack values.
fn run_to_oscall_in(code: &str, cwd: &str) -> OsFunctionCall {
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    runner.set_cwd(cwd);
    match runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap()
    {
        RunProgress::OsCall(call) => {
            let mock_result = mock_oscall_result(&call.function_call);
            let function_call = call.function_call.clone();
            let _ = call.resume(mock_result, PrintWriter::Stdout);
            function_call
        }
        progress => panic!("expected OsCall, got {progress:?}"),
    }
}

#[test]
fn relative_paths_resolve_against_cwd() {
    for (code, expected) in [
        ("open('notes.txt')", "/data/notes.txt"),
        (
            "from pathlib import Path; Path('a/./b.txt').read_text()",
            "/data/a/b.txt",
        ),
        ("from pathlib import Path; Path('..').resolve()", "/data/.."),
        ("from pathlib import Path; Path('../../x').resolve()", "/data/../../x"),
        // Absolute paths pass through as written; the host normalizes them.
        ("from pathlib import Path; Path('/a/../b/c').exists()", "/a/../b/c"),
        ("import os; os.mkdir('/data/../x')", "/data/../x"),
        ("import os; os.listdir()", "/data/."),
        ("import os; os.mkdir('sub/')", "/data/sub/"),
        ("import os; os.stat('a//./b/../c/')", "/data/a//./b/../c/"),
        ("from pathlib import Path; Path('/abs.txt').exists()", "/abs.txt"),
    ] {
        let call = run_to_oscall_in(code, "/data");
        assert_eq!(call.fs_primary_path(), Some(expected), "{code}");
    }
}

/// `''` is answered inside the sandbox as CPython would, never resolved to the cwd and yielded.
#[test]
fn empty_paths_never_reach_the_host() {
    let mut runner = MontyRun::new(
        "import os
def err(f):
    try:
        f()
    except FileNotFoundError as e:
        return str(e)
(os.path.exists(''), err(lambda: open('')), err(lambda: os.stat('')), err(lambda: os.rename('a', '')))"
            .to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    runner.set_cwd("/data");
    assert_eq!(
        runner.run_no_limits(vec![]).unwrap(),
        MontyObject::tuple([
            MontyObject::bool(false),
            MontyObject::string("[Errno 2] No such file or directory: ''".to_owned()),
            MontyObject::string("[Errno 2] No such file or directory: ''".to_owned()),
            MontyObject::string("[Errno 2] No such file or directory: 'a' -> ''".to_owned()),
        ])
    );
}

#[test]
fn rename_resolves_both_endpoints() {
    let call = run_to_oscall_in("import os; os.rename('a/../a.txt', 'b/../b.txt')", "/data");
    assert_eq!(call.name(), "Path.rename");
    assert_eq!(call.fs_primary_path(), Some("/data/a/../a.txt"));
    assert_eq!(call.rename_destination(), Some("/data/b/../b.txt"));
}

#[test]
fn getcwd_and_path_cwd_need_no_host() {
    let mut runner = MontyRun::new(
        "import os
from pathlib import Path
(os.getcwd(), Path.cwd(), Path('/unrelated').cwd())"
            .to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    assert_eq!(
        runner.run_no_limits(vec![]).unwrap(),
        MontyObject::tuple([
            MontyObject::string("/".to_owned()),
            MontyObject::path("/".to_owned()),
            MontyObject::path("/".to_owned())
        ])
    );
    runner.set_cwd("/mnt/data");
    assert_eq!(
        runner.run_no_limits(vec![]).unwrap(),
        MontyObject::tuple([
            MontyObject::string("/mnt/data".to_owned()),
            MontyObject::path("/mnt/data".to_owned()),
            MontyObject::path("/mnt/data".to_owned())
        ])
    );
}

/// Runs an `os.chdir` snippet, answering its `Path.stat` call with `reply`.
fn run_chdir(code: &str, reply: impl Into<ExtFunctionResult>) -> Result<MontyObject, MontyException> {
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    runner.set_cwd("/data");
    match runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap()
    {
        RunProgress::OsCall(call) => {
            assert_eq!(call.function_call.name(), "Path.stat");
            let args = positional(&call.function_call.clone().to_args());
            assert_eq!(args, vec![MontyObject::path("/data/sub".to_owned())]);
            Ok(call
                .resume(reply, PrintWriter::Stdout)?
                .into_complete()
                .expect("expected Complete after resume"))
        }
        progress => panic!("expected OsCall, got {progress:?}"),
    }
}

#[test]
fn os_chdir_adopts_a_directory() {
    let code = "import os\nfrom pathlib import Path\nos.chdir('sub')\n(os.getcwd(), str(Path('x').absolute()))";
    // `absolute()` is a second OS call, answered below.
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    runner.set_cwd("/data");
    let RunProgress::OsCall(call) = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap()
    else {
        panic!("expected OsCall");
    };
    let RunProgress::OsCall(absolute) = call.resume(dir_stat(0o755, 0.0), PrintWriter::Stdout).unwrap() else {
        panic!("expected a second OsCall");
    };
    let args = positional(&absolute.function_call.clone().to_args());
    assert_eq!(args, vec![MontyObject::path("/data/sub/x".to_owned())]);
    let result = absolute
        .resume(MontyObject::path("/data/sub/x".to_owned()), PrintWriter::Stdout)
        .unwrap()
        .into_complete()
        .unwrap();
    assert_eq!(
        result,
        MontyObject::tuple([
            MontyObject::string("/data/sub".to_owned()),
            MontyObject::string("/data/sub/x".to_owned())
        ])
    );
}

#[test]
fn os_chdir_normalizes_cwd_after_host_acceptance() {
    let mut runner = MontyRun::new(
        "import os\nos.chdir('/data/sub/../sub/')\nos.getcwd()".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    runner.set_cwd("/data");
    let RunProgress::OsCall(call) = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap()
    else {
        panic!("expected OsCall");
    };
    assert_eq!(call.function_call.fs_primary_path(), Some("/data/sub/../sub/"));
    let result = call
        .resume(dir_stat(0o755, 0.0), PrintWriter::Stdout)
        .unwrap()
        .into_complete()
        .unwrap();
    assert_eq!(result, MontyObject::string("/data/sub".to_owned()));
}

#[test]
fn host_file_handle_exposes_path_and_encoding() {
    let path = "/data/host-file.txt";
    let mut runner = MontyRun::new(
        "(file.name, getattr(file, 'encoding', None))".to_owned(),
        "test.py",
        vec!["file".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();

    for (mode, encoding) in [
        ("r", MontyObject::string("utf-8".to_owned())),
        ("rb", MontyObject::none()),
    ] {
        let file = MontyObject::file_handle(MontyFileHandle {
            path: path.to_owned(),
            mode: mode.parse().unwrap(),
            position: 0,
        });
        assert_eq!(
            runner.run_no_limits(vec![file]).unwrap(),
            MontyObject::tuple([MontyObject::string(path.to_owned()), encoding])
        );
    }
}

/// Rejected file operations must release their effect's heap reference before raising.
#[test]
fn nul_file_paths_release_pending_effects() {
    for (mode, operation) in [("r", "f.read()"), ("w", "f.write('data')")] {
        let runner = MontyRun::new(
            format!("try:\n    {operation}\nexcept ValueError as e:\n    message = str(e)\nmessage"),
            "test.py",
            vec!["f".to_owned()],
            CompileOptions::default(),
        )
        .unwrap();
        let file = MontyObject::file_handle(MontyFileHandle {
            path: "/bad\0/../x".to_owned(),
            mode: mode.parse().unwrap(),
            position: 0,
        });
        let result = runner
            .start(vec![file], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap()
            .into_complete()
            .unwrap();
        assert_eq!(result, MontyObject::string("embedded null byte".to_owned()));
    }
}

#[test]
fn os_chdir_empty_path_raises_without_the_host() {
    let err = MontyRun::new(
        "import os\nos.chdir('')".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap()
    .run_no_limits(vec![])
    .unwrap_err();
    assert_eq!(err.exc_type(), ExcType::FileNotFoundError);
    assert_eq!(err.message().unwrap(), "[Errno 2] No such file or directory: ''");
}

#[test]
fn os_chdir_rejects_a_malformed_stat_reply() {
    // Directory bits in the first slot are not enough: `st_mode` is found by name.
    let bogus = MontyObject::named_tuple(
        "other".to_owned(),
        vec!["nope".to_owned()],
        vec![MontyObject::int(0o040_755)],
    );
    let err = run_chdir("import os\nos.chdir('sub')", bogus).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::RuntimeError);
    assert_eq!(
        err.message().unwrap(),
        "invalid return type: os.chdir requires the host to return a stat result, got namedtuple"
    );
}

#[test]
fn os_chdir_answered_with_a_future_is_refused() {
    let err = run_chdir("import os\nos.chdir('sub')", ExtFunctionResult::Future(7)).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::RuntimeError);
    assert_eq!(err.message().unwrap(), "os.chdir cannot be answered with a future");
}

#[test]
fn set_cwd_normalizes() {
    let mut runner = MontyRun::new(
        "import os\nos.getcwd()".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    runner.set_cwd("/data/sub/../x//");
    assert_eq!(
        runner.run_no_limits(vec![]).unwrap(),
        MontyObject::string("/data/x".to_owned())
    );
}

#[test]
fn os_chdir_returns_none() {
    assert_eq!(
        run_chdir("import os\nos.chdir('sub')", dir_stat(0o755, 0.0)).unwrap(),
        MontyObject::none()
    );
}

#[test]
fn os_chdir_to_a_file_raises_not_a_directory() {
    let err = run_chdir("import os\nos.chdir('sub')", file_stat(0o644, 3, 0.0)).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::NotADirectoryError);
    // CPython names the argument as spelled, not the resolved path.
    assert_eq!(err.message().unwrap(), "[Errno 20] Not a directory: 'sub'");
}

#[test]
fn os_chdir_host_error_propagates_and_keeps_cwd() {
    let code = "import os\ntry:\n    os.chdir('sub')\nexcept FileNotFoundError as e:\n    result = (str(e), os.getcwd())\nresult";
    let missing = MontyException::new(
        ExcType::FileNotFoundError,
        Some("[Errno 2] No such file or directory: '/data/sub'".to_owned()),
    );
    assert_eq!(
        run_chdir(code, missing).unwrap(),
        MontyObject::tuple([
            MontyObject::string("[Errno 2] No such file or directory: '/data/sub'".to_owned()),
            MontyObject::string("/data".to_owned())
        ])
    );
}

/// The REPL refuses a future answering `os.chdir`'s stat like a one-shot run
/// does, instead of leaving the directory silently unchanged.
#[test]
fn repl_os_chdir_answered_with_a_future_is_refused() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    repl.set_cwd("/data");
    let ReplProgress::OsCall(call) = repl
        .feed_start("import os\nos.chdir('sub')", vec![], PrintWriter::Stdout)
        .unwrap()
    else {
        panic!("expected OsCall");
    };
    let err = call
        .resume(ExtFunctionResult::Future(7), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(err.error.exc_type(), ExcType::RuntimeError);
    assert_eq!(
        err.error.message().unwrap(),
        "os.chdir cannot be answered with a future"
    );
    let mut repl = err.repl;
    assert_eq!(
        repl.feed_run("os.getcwd()", vec![], PrintWriter::Stdout).unwrap(),
        MontyObject::string("/data".to_owned())
    );
}

/// The REPL keeps the directory `os.chdir` left the last snippet in, until
/// the host switches it with `set_cwd`.
#[test]
fn repl_keeps_the_directory_across_snippets() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    repl.set_cwd("/data");
    let ReplProgress::OsCall(call) = repl
        .feed_start("import os\nos.chdir('sub')\nhost_call()", vec![], PrintWriter::Stdout)
        .unwrap()
    else {
        panic!("expected chdir");
    };
    let suspended = call.resume(dir_stat(0o755, 0.0), PrintWriter::Stdout).unwrap();
    let bytes = dump("repl.py", None, &[], SessionRef::Suspended(&suspended)).unwrap();
    let Session::Suspended(loaded) = Dump::load(&bytes).unwrap().state else {
        panic!("expected suspended session");
    };
    let mut repl = loaded.into_repl();
    assert_eq!(
        repl.feed_run("os.getcwd()", vec![], PrintWriter::Stdout).unwrap(),
        MontyObject::string("/data/sub".to_owned())
    );
    repl.set_cwd("/other");
    assert_eq!(
        repl.feed_run("os.getcwd()", vec![], PrintWriter::Stdout).unwrap(),
        MontyObject::string("/other".to_owned())
    );
}

/// CPython would `fchdir` an int; the sandbox has no open fds, so it fails
/// as a closed one without reaching the host.
#[test]
fn os_chdir_rejects_fd() {
    let err = MontyRun::new(
        "import os\nos.chdir(1)".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap()
    .run_no_limits(vec![])
    .unwrap_err();
    assert_eq!(err.exc_type(), ExcType::OSError);
    assert_eq!(err.message().unwrap(), "[Errno 9] Bad file descriptor: 1");
}

// =============================================================================
// Path argument handling (spaces, unicode, concatenation)
// =============================================================================

#[test]
fn path_with_spaces() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/path/with spaces/file.txt').exists()");
    assert_eq!(func, "Path.exists");
    assert_eq!(args[0], MontyObject::path("/path/with spaces/file.txt".to_owned()));
}

#[test]
fn path_with_unicode() {
    let (func, args) = run_to_oscall("from pathlib import Path; Path('/путь/文件.txt').exists()");
    assert_eq!(func, "Path.exists");
    assert_eq!(args[0], MontyObject::path("/путь/文件.txt".to_owned()));
}

#[test]
fn path_concatenation_yields_correct_path() {
    let (func, args) = run_to_oscall(
        r"
from pathlib import Path
base = Path('/home')
full = base / 'user' / 'file.txt'
full.exists()
",
    );
    assert_eq!(func, "Path.exists");
    assert_eq!(args[0], MontyObject::path("/home/user/file.txt".to_owned()));
}

// =============================================================================
// Round-trip tests: OS call result used by Python code
// =============================================================================

#[test]
fn exists_result_used_in_conditional() {
    let code = r"
from pathlib import Path
'found' if Path('/tmp/test.txt').exists() else 'missing'
";
    let (func, _, result) = run_oscall_with_result(code, MontyObject::bool(true));
    assert_eq!(func, "Path.exists");
    assert_eq!(result, MontyObject::string("found".to_owned()));

    // Also test false case
    let (_, _, result) = run_oscall_with_result(code, MontyObject::bool(false));
    assert_eq!(result, MontyObject::string("missing".to_owned()));
}

#[test]
fn read_text_result_concatenated() {
    let code = r"
from pathlib import Path
'Content: ' + Path('/tmp/hello.txt').read_text()
";
    let (func, _, result) = run_oscall_with_result(code, MontyObject::string("Hello!".to_owned()));
    assert_eq!(func, "Path.read_text");
    assert_eq!(result, MontyObject::string("Content: Hello!".to_owned()));
}

#[test]
fn read_bytes_result_used() {
    let code = r"
from pathlib import Path
data = Path('/tmp/file.bin').read_bytes()
data[0]
";
    let (func, _, result) = run_oscall_with_result(code, MontyObject::bytes(vec![0x42, 0x43, 0x44]));
    assert_eq!(func, "Path.read_bytes");
    assert_eq!(result, MontyObject::int(0x42));
}

#[test]
fn iterdir_result_iterated() {
    let code = r"
from pathlib import Path
entries = Path('/tmp').iterdir()
len(entries)
";
    // Return a list of path strings (simulating directory entries)
    let mock_entries = MontyObject::list([
        MontyObject::string("/tmp/file1.txt".to_owned()),
        MontyObject::string("/tmp/file2.txt".to_owned()),
        MontyObject::string("/tmp/subdir".to_owned()),
    ]);
    let (func, args, result) = run_oscall_with_result(code, mock_entries);

    assert_eq!(func, "Path.iterdir");
    assert_eq!(args[0], MontyObject::path("/tmp".to_owned()));
    assert_eq!(result, MontyObject::int(3));
}

#[test]
fn iterdir_result_indexed() {
    let code = r"
from pathlib import Path
entries = Path('/home/user').iterdir()
entries[0]
";
    let mock_entries = MontyObject::list([
        MontyObject::string("/home/user/documents".to_owned()),
        MontyObject::string("/home/user/downloads".to_owned()),
    ]);
    let (func, args, result) = run_oscall_with_result(code, mock_entries);

    assert_eq!(func, "Path.iterdir");
    assert_eq!(args[0], MontyObject::path("/home/user".to_owned()));
    assert_eq!(result, MontyObject::path("/home/user/documents".to_owned()));
}

/// Display names retain the input spelling while a relative host handle is anchored at open time.
#[test]
fn open_name_and_target_survive_chdir() {
    let mut runner = MontyRun::new(
        "import os\nf = open('./name.txt')\nos.chdir('/other')\n(f.name, f.read())".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    runner.set_cwd("/data");
    let call = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap()
        .into_os_call()
        .unwrap();
    let call = call
        .resume(mock_file_handle("target.txt"), PrintWriter::Stdout)
        .unwrap()
        .into_os_call()
        .unwrap();
    assert_eq!(call.function_call.fs_primary_path(), Some("/other"));
    let call = call
        .resume(dir_stat(0o755, 0.0), PrintWriter::Stdout)
        .unwrap()
        .into_os_call()
        .unwrap();
    assert_eq!(call.function_call.fs_primary_path(), Some("/data/target.txt"));
    let result = call
        .resume(MontyObject::string("content".to_owned()), PrintWriter::Stdout)
        .unwrap()
        .into_complete()
        .unwrap();
    assert_eq!(
        result,
        MontyObject::tuple([
            MontyObject::string("./name.txt".to_owned()),
            MontyObject::string("content".to_owned())
        ])
    );
}

/// Malformed host replies must not leak values or bypass result postprocessing.
#[test]
fn filesystem_result_effects_reject_invalid_replies() {
    for (code, operation) in [
        ("open('./file.txt')", "open"),
        ("import os\nos.listdir('.')", "os.listdir"),
        ("from pathlib import Path\nPath('.').iterdir()", "Path.iterdir"),
        ("import os\nos.scandir('.')", "os.scandir"),
        ("import os\nos.walk('.')", "os.walk"),
        ("from pathlib import Path\nPath('.').walk()", "Path.walk"),
        ("from pathlib import Path\nPath('.').glob('*')", "Path.glob"),
    ] {
        let call = run_to_oscall_start(code);
        let err = call
            .resume(MontyObject::list([MontyObject::int(1)]), PrintWriter::Stdout)
            .unwrap_err();
        assert_eq!(err.exc_type(), ExcType::RuntimeError);
        assert!(err.message().unwrap().contains(operation));
        let call = run_to_oscall_start(code);
        let err = call
            .resume(ExtFunctionResult::Future(1), PrintWriter::Stdout)
            .unwrap_err();
        assert_eq!(
            err.message().unwrap(),
            format!("{operation} cannot be answered with a future")
        );
    }
}

#[test]
fn stat_result_st_size() {
    let code = r"
from pathlib import Path
info = Path('/tmp/file.txt').stat()
info.st_size
";
    let (func, args, result) = run_oscall_with_result(code, file_stat(0o644, 1024, 0.0));

    assert_eq!(func, "Path.stat");
    assert_eq!(args[0], MontyObject::path("/tmp/file.txt".to_owned()));
    assert_eq!(result, MontyObject::int(1024));
}

#[test]
fn stat_result_st_mode() {
    let code = r"
from pathlib import Path
info = Path('/tmp/file.txt').stat()
info.st_mode
";
    // 0o755 = rwxr-xr-x (file_stat adds 0o100_000 for regular file type)
    let (func, args, result) = run_oscall_with_result(code, file_stat(0o755, 0, 0.0));

    assert_eq!(func, "Path.stat");
    assert_eq!(args[0], MontyObject::path("/tmp/file.txt".to_owned()));
    assert_eq!(result, MontyObject::int(0o100_755));
}

#[test]
fn stat_result_multiple_fields() {
    let code = r"
from pathlib import Path
info = Path('/var/log/syslog').stat()
(info.st_size, info.st_mode)
";
    // 0o644 = rw-r--r-- (file_stat adds 0o100_000 for regular file type)
    let (func, args, result) = run_oscall_with_result(code, file_stat(0o644, 4096, 0.0));

    assert_eq!(func, "Path.stat");
    assert_eq!(args[0], MontyObject::path("/var/log/syslog".to_owned()));
    assert_eq!(
        result,
        MontyObject::tuple([MontyObject::int(4096), MontyObject::int(0o100_644)])
    );
}

#[test]
fn stat_result_index_access() {
    // stat_result also supports index access like a tuple
    let code = r"
from pathlib import Path
info = Path('/tmp/file.txt').stat()
info[6]  # st_size is at index 6
";
    let (func, args, result) = run_oscall_with_result(code, file_stat(0o644, 2048, 0.0));

    assert_eq!(func, "Path.stat");
    assert_eq!(args[0], MontyObject::path("/tmp/file.txt".to_owned()));
    assert_eq!(result, MontyObject::int(2048));
}

// =============================================================================
// os.getenv tests
// =============================================================================

#[test]
fn os_getenv_yields_oscall() {
    let code = r"
import os
os.getenv('PATH')
";
    let (func, args) = run_to_oscall(code);
    assert_eq!(func, "os.getenv");
    // First arg is key, second is default (None if not provided)
    assert_eq!(args[0], MontyObject::string("PATH".to_owned()));
    assert_eq!(args[1], MontyObject::none());
}

#[test]
fn os_getenv_with_default() {
    let code = r"
import os
os.getenv('MISSING', 'fallback')
";
    let (func, args) = run_to_oscall(code);
    assert_eq!(func, "os.getenv");
    assert_eq!(args[0], MontyObject::string("MISSING".to_owned()));
    assert_eq!(args[1], MontyObject::string("fallback".to_owned()));
}

#[test]
fn os_getenv_result_used() {
    let code = r"
import os
'HOME=' + os.getenv('HOME')
";
    let (func, _, result) = run_oscall_with_result(code, MontyObject::string("/home/user".to_owned()));
    assert_eq!(func, "os.getenv");
    assert_eq!(result, MontyObject::string("HOME=/home/user".to_owned()));
}

// =============================================================================
// os.environ tests
// =============================================================================

#[test]
fn os_environ_yields_oscall() {
    let code = r"
import os
os.environ
";
    let (func, args) = run_to_oscall(code);
    assert_eq!(func, "os.environ");
    // GetEnviron takes no arguments
    assert!(args.is_empty(), "expected empty args, got {args:?}");
}

#[test]
fn module_property_lookup_suspends_before_call_arguments() {
    let call = run_to_oscall_start("import os\nos.environ(os.getenv('HOME'))");
    assert_eq!(call.function_call.name(), "os.environ");
    // Answering with a non-callable ends the run at the call, after the argument's own OS call.
    let RunProgress::OsCall(call) = call.resume(MontyObject::dict(vec![]), PrintWriter::Stdout).unwrap() else {
        panic!("expected the argument's os.getenv call");
    };
    assert_eq!(call.function_call.name(), "os.getenv");
    let err = call.resume(MontyObject::none(), PrintWriter::Stdout).unwrap_err();
    assert_eq!(
        err.to_string().lines().last().unwrap_or_default(),
        "TypeError: 'dict' object is not callable"
    );
}

#[test]
fn os_environ_result_is_dict() {
    let code = r"
import os
type(os.environ).__name__
";
    let mock_env = MontyObject::dict(vec![
        (
            MontyObject::string("HOME".to_owned()),
            MontyObject::string("/home/user".to_owned()),
        ),
        (
            MontyObject::string("PATH".to_owned()),
            MontyObject::string("/usr/bin".to_owned()),
        ),
    ]);
    let (func, _, result) = run_oscall_with_result(code, mock_env);
    assert_eq!(func, "os.environ");
    assert_eq!(result, MontyObject::string("dict".to_owned()));
}

#[test]
fn os_environ_key_access() {
    let code = r"
import os
os.environ['HOME']
";
    let mock_env = MontyObject::dict(vec![(
        MontyObject::string("HOME".to_owned()),
        MontyObject::string("/home/user".to_owned()),
    )]);
    let (func, _, result) = run_oscall_with_result(code, mock_env);
    assert_eq!(func, "os.environ");
    assert_eq!(result, MontyObject::string("/home/user".to_owned()));
}

#[test]
fn os_environ_get_method() {
    let code = r"
import os
os.environ.get('MISSING', 'default')
";
    let mock_env = MontyObject::dict([]);
    let (func, _, result) = run_oscall_with_result(code, mock_env);
    assert_eq!(func, "os.environ");
    assert_eq!(result, MontyObject::string("default".to_owned()));
}

#[test]
fn os_environ_len() {
    let code = r"
import os
len(os.environ)
";
    let mock_env = MontyObject::dict(vec![
        (MontyObject::string("A".to_owned()), MontyObject::string("1".to_owned())),
        (MontyObject::string("B".to_owned()), MontyObject::string("2".to_owned())),
        (MontyObject::string("C".to_owned()), MontyObject::string("3".to_owned())),
    ]);
    let (func, _, result) = run_oscall_with_result(code, mock_env);
    assert_eq!(func, "os.environ");
    assert_eq!(result, MontyObject::int(3));
}

#[test]
fn os_environ_in_check() {
    let code = r"
import os
'HOME' in os.environ
";
    let mock_env = MontyObject::dict(vec![(
        MontyObject::string("HOME".to_owned()),
        MontyObject::string("/home/user".to_owned()),
    )]);
    let (func, _, result) = run_oscall_with_result(code, mock_env);
    assert_eq!(func, "os.environ");
    assert_eq!(result, MontyObject::bool(true));
}

// =============================================================================
// os module filesystem wrappers
// =============================================================================

/// Runs code expected to raise before any OS call and returns the final
/// `"ExcType: message"` line of the resulting exception (dropping the traceback).
fn run_to_error(code: &str) -> String {
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    match runner.start(vec![], ResourceTracker::default(), PrintWriter::Stdout) {
        Err(exc) => exc.to_string().lines().last().unwrap_or_default().to_owned(),
        Ok(progress) => panic!("expected error, got {progress:?}"),
    }
}

#[test]
fn os_listdir_yields_iterdir_and_strips_names() {
    let (func, args, result) = run_oscall_with_result(
        "import os\nos.listdir('/mnt/data')",
        MontyObject::list([
            MontyObject::path("/mnt/data/b.txt".to_owned()),
            MontyObject::path("/mnt/data/a.txt".to_owned()),
            MontyObject::path("/mnt/data/sub".to_owned()),
        ]),
    );
    // os.listdir reuses the Path.iterdir OS call — hosts see that name.
    assert_eq!(func, "Path.iterdir");
    assert_eq!(args, vec![MontyObject::path("/mnt/data".to_owned())]);
    assert_eq!(
        result,
        MontyObject::list([
            MontyObject::string("b.txt".to_owned()),
            MontyObject::string("a.txt".to_owned()),
            MontyObject::string("sub".to_owned()),
        ])
    );
}

#[test]
fn os_listdir_default_path_is_cwd() {
    let (func, args, result) = run_oscall_with_result("import os\nos.listdir()", MontyObject::list([]));
    assert_eq!(func, "Path.iterdir");
    assert_eq!(args, vec![MontyObject::path("/".to_owned())]);
    assert_eq!(result, MontyObject::list([]));
}

#[test]
fn os_listdir_accepts_host_strings() {
    // Hosts serving the `Path.iterdir` callback directly may return plain
    // strings instead of paths — names are stripped the same way.
    let (_, _, result) = run_oscall_with_result(
        "import os\nos.listdir('/mnt')",
        MontyObject::list([
            MontyObject::string("/mnt/x.txt".to_owned()),
            MontyObject::string("plain".to_owned()),
        ]),
    );
    assert_eq!(
        result,
        MontyObject::list([
            MontyObject::string("x.txt".to_owned()),
            MontyObject::string("plain".to_owned()),
        ])
    );
}

/// Runs code up to its first suspension and returns the raw `OsCall` progress,
/// for tests that inspect the typed `function_call` or resume by hand.
fn run_to_oscall_start(code: &str) -> monty::OsCall {
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    match progress {
        RunProgress::OsCall(call) => call,
        _ => panic!("expected OsCall, got {progress:?}"),
    }
}

#[test]
fn os_listdir_rejects_bad_host_result() {
    let call = run_to_oscall_start("import os\nos.listdir('/mnt')");
    let err = call
        .resume(MontyObject::list([MontyObject::int(3)]), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(
        err.to_string().lines().last().unwrap_or_default(),
        "RuntimeError: invalid return type: os.listdir requires the host to return a list of paths, got int"
    );
}

#[test]
fn os_stat_yields_stat_call() {
    let (func, args) = run_to_oscall("import os\nos.stat('/tmp/file.txt')");
    assert_eq!(func, "Path.stat");
    assert_eq!(args, vec![MontyObject::path("/tmp/file.txt".to_owned())]);
}

#[test]
fn os_mkdir_and_makedirs_yield_mkdir_calls() {
    // (code, path, parents, exist_ok)
    let cases = [
        ("import os\nos.mkdir('/mnt/d', 0o700)", "/mnt/d", false, false),
        (
            "import os\nos.makedirs('/mnt/a/b', exist_ok=True)",
            "/mnt/a/b",
            true,
            true,
        ),
    ];
    for (code, path, parents, exist_ok) in cases {
        let call = run_to_oscall_start(code);
        let OsFunctionCall::Mkdir(mkdir) = &call.function_call else {
            panic!("expected Mkdir, got {:?}", call.function_call);
        };
        assert_eq!(mkdir.path.as_str(), path);
        assert_eq!(mkdir.parents, parents);
        assert_eq!(mkdir.exist_ok, exist_ok);
        let _ = call.resume(MontyObject::none(), PrintWriter::Stdout);
    }
}

#[test]
fn os_remove_and_unlink_yield_unlink_call() {
    let (func, args) = run_to_oscall("import os\nos.remove('/mnt/f.txt')");
    assert_eq!(func, "Path.unlink");
    assert_eq!(args, vec![MontyObject::path("/mnt/f.txt".to_owned())]);

    let (func, args) = run_to_oscall("import os\nos.unlink('/mnt/g.txt')");
    assert_eq!(func, "Path.unlink");
    assert_eq!(args, vec![MontyObject::path("/mnt/g.txt".to_owned())]);
}

#[test]
fn os_rmdir_yields_rmdir_call() {
    let (func, args) = run_to_oscall("import os\nos.rmdir('/mnt/d')");
    assert_eq!(func, "Path.rmdir");
    assert_eq!(args, vec![MontyObject::path("/mnt/d".to_owned())]);
}

#[test]
fn os_rename_and_replace_yield_rename_call() {
    let (func, args) = run_to_oscall("import os\nos.rename('/mnt/a', '/mnt/b')");
    assert_eq!(func, "Path.rename");
    assert_eq!(
        args,
        vec![
            MontyObject::path("/mnt/a".to_owned()),
            MontyObject::path("/mnt/b".to_owned())
        ]
    );

    let (func, args) = run_to_oscall("import os\nos.replace('/mnt/a', '/mnt/b')");
    assert_eq!(func, "Path.rename");
    assert_eq!(
        args,
        vec![
            MontyObject::path("/mnt/a".to_owned()),
            MontyObject::path("/mnt/b".to_owned())
        ]
    );
}

/// dir_fd / follow_symlinks are parsed for signature parity but never
/// supported — Linux CPython accepts them, so these stay out of the dual-run
/// test_cases and are pinned here instead (see limitations/os.md).
#[test]
fn os_unsupported_kwargs() {
    let cases = [
        (
            "import os\nos.stat('/x', dir_fd=3)",
            "NotImplementedError: dir_fd unavailable on this platform",
        ),
        (
            "import os\nos.stat('/x', dir_fd='s')",
            "TypeError: argument should be integer or None, not str",
        ),
        (
            "import os\nos.stat('/x', follow_symlinks=False)",
            "NotImplementedError: stat: follow_symlinks unavailable on this platform",
        ),
        (
            "import os\nos.rename('/a', '/b', src_dir_fd=1)",
            "NotImplementedError: rename: src_dir_fd and dst_dir_fd unavailable on this platform",
        ),
        (
            "import os\nos.replace('/a', '/b', dst_dir_fd=1)",
            "NotImplementedError: replace: src_dir_fd and dst_dir_fd unavailable on this platform",
        ),
        (
            "import os\nos.mkdir('/d', 0o777, dir_fd=7)",
            "NotImplementedError: dir_fd unavailable on this platform",
        ),
    ];
    for (code, expected) in cases {
        assert_eq!(run_to_error(code), expected, "code: {code}");
    }
}

/// `bytes` paths are the kind CPython accepts and Monty never will, so the
/// converter drops them from its accepted-types phrase rather than listing
/// the type it just rejected. CPython accepts these calls, so they cannot
/// dual-run in test_cases (see limitations/os.md).
#[test]
fn os_unsupported_path_kinds() {
    let cases = [
        (
            "import os\nos.listdir(b'/x')",
            "TypeError: listdir: path should be string, os.PathLike, integer or None, not bytes",
        ),
        (
            "import os\nos.stat(b'/x')",
            "TypeError: stat: path should be string, os.PathLike or integer, not bytes",
        ),
        (
            "import os\nos.mkdir(b'/x')",
            "TypeError: mkdir: path should be string or os.PathLike, not bytes",
        ),
        // `os.walk` converts with `fspath`, whose phrase narrows the same way.
        (
            "import os\nos.walk(b'/x')",
            "TypeError: expected str or os.PathLike object, not bytes",
        ),
        (
            "import os\nos.rename('/a', b'/b')",
            "TypeError: rename: dst should be string or os.PathLike, not bytes",
        ),
        // `os.remove` has no fd support in CPython either, so an int keeps the
        // verbatim converter wording — it never listed `integer` to begin with.
        (
            "import os\nos.remove(1)",
            "TypeError: remove: path should be string, bytes or os.PathLike, not int",
        ),
    ];
    for (code, expected) in cases {
        assert_eq!(run_to_error(code), expected, "code: {code}");
    }
}

/// Where CPython's converter takes an fd, the sandbox has none open, so the
/// stdio fds CPython would stat fail here like any other. Fds no process has
/// open dual-run in test_cases; these are the ones CPython would accept.
#[test]
fn os_open_fds_are_closed_in_the_sandbox() {
    let cases = [
        ("import os\nos.stat(0)", "OSError: [Errno 9] Bad file descriptor: 0"),
        // bools fd-convert in CPython too, with only a RuntimeWarning
        (
            "import os\nos.stat(True)",
            "OSError: [Errno 9] Bad file descriptor: True",
        ),
        // `listdir` goes through `fdopendir`, whose error names no file
        ("import os\nos.listdir(0)", "OSError: [Errno 9] Bad file descriptor"),
        ("import os\nos.listdir(True)", "OSError: [Errno 9] Bad file descriptor"),
        (
            "import os\nos.path.getsize(1)",
            "OSError: [Errno 9] Bad file descriptor: 1",
        ),
        (
            "import os\nos.path.samefile(1, '/')",
            "OSError: [Errno 9] Bad file descriptor: 1",
        ),
        // the predicates answer the closed fd `False`, as CPython's `os.stat` failure makes them
        (
            "import os\nraise ValueError(repr(os.path.exists(1)))",
            "ValueError: False",
        ),
        (
            "import os\nraise ValueError(repr(os.path.isdir(True)))",
            "ValueError: False",
        ),
    ];
    for (code, expected) in cases {
        assert_eq!(run_to_error(code), expected, "code: {code}");
    }
}

#[cfg(feature = "test-hooks")]
#[test]
fn os_listdir_rejected_in_sync_context_leaves_no_stale_effect() {
    // `list._sync()` rejects the map's listdir call. Its `ListdirNames` effect
    // must be discarded with the call so it does not reshape the getenv result.
    let code = r"
import os
try:
    list._sync(map(os.listdir, ['/mnt']))
except NotImplementedError:
    pass
os.getenv('PROBE')
";
    let (func, _, result) = run_oscall_with_result(code, MontyObject::string("value".to_owned()));
    assert_eq!(func, "os.getenv");
    assert_eq!(result, MontyObject::string("value".to_owned()));
}

/// Drives `code` through a scripted sequence of OS calls, checking each call's
/// stable name and answering it with the paired mock result. Returns the final
/// completed value.
fn run_oscall_sequence(code: &str, steps: Vec<(&str, MontyObject)>) -> MontyObject {
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let mut progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    for (expected, result) in steps {
        let RunProgress::OsCall(call) = progress else {
            panic!("expected OsCall {expected}, got {progress:?}");
        };
        assert_eq!(call.function_call.name(), expected);
        progress = call.resume(result, PrintWriter::Stdout).unwrap();
    }
    progress.into_complete().expect("expected Complete")
}

/// A read-mode handle for `path`, the host's answer to an `open` OS call.
fn mock_file_handle(path: &str) -> MontyObject {
    MontyObject::file_handle(MontyFileHandle {
        path: path.to_owned(),
        mode: "r".parse::<FileMode>().unwrap(),
        position: 0,
    })
}

#[test]
fn buffered_read_rejected_in_sync_context_leaves_no_stale_effect() {
    // Regression: a `sorted()` key runs in a synchronous context, so the
    // buffered read's OsCall is rejected after the nested `run()` already
    // returned `FrameExit::OsCall`. A `BufferStore` outliving that rejection
    // diverts the *next* OS result into the abandoned file's buffer.
    let code = r"
from pathlib import Path

f = open('/data/sample.txt')
try:
    sorted([1], key=lambda x: f.read(5))
except NotImplementedError:
    pass
Path('/data/config.json').read_text()
";
    let result = run_oscall_sequence(
        code,
        vec![
            ("open", mock_file_handle("/data/sample.txt")),
            ("Path.read_text", MontyObject::string("victim contents".to_owned())),
        ],
    );
    assert_eq!(result, MontyObject::string("victim contents".to_owned()));
}

#[test]
fn buffered_read_in_sync_context_reports_the_rejected_os_function() {
    // The rejection users actually see (see `limitations/open.md`): the read
    // never reaches the host, so it names the OS call it would have made.
    let code = r"
f = open('/data/sample.txt')
try:
    sorted([1], key=lambda x: f.read(5))
except NotImplementedError as exc:
    msg = str(exc)
msg
";
    let result = run_oscall_sequence(code, vec![("open", mock_file_handle("/data/sample.txt"))]);
    assert_eq!(
        result,
        MontyObject::string("OS function 'Path.read_text' cannot suspend in this synchronous context".to_owned())
    );
}

#[test]
fn buffered_readlines_rejected_in_sync_context_does_not_retype_next_result() {
    // The same stale `BufferStore` armed by `readlines()` reshapes the next
    // result, handing Python a `list` where `read_text()` promises a `str`.
    let code = r"
from pathlib import Path

f = open('/data/sample.txt')
try:
    sorted([1], key=lambda x: f.readlines())
except NotImplementedError:
    pass
type(Path('/data/config.json').read_text()).__name__
";
    let result = run_oscall_sequence(
        code,
        vec![
            ("open", mock_file_handle("/data/sample.txt")),
            ("Path.read_text", MontyObject::string("a\nb\n".to_owned())),
        ],
    );
    assert_eq!(result, MontyObject::string("str".to_owned()));
}

#[test]
fn os_call_answered_with_a_future_does_not_strand_its_effect() {
    // A host may answer an OS call with `Future` instead of a value, and that
    // resume never consumes the armed effect. The next OS call must release
    // the stale one rather than overwrite it (leaking the file's pin) — and
    // must not let it reshape its own result, as it did before #711.
    let code = r"
import os
f = open('/data/sample.txt')
f.read(5)
os.getenv('PROBE')
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let mut progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();

    let RunProgress::OsCall(call) = progress else {
        panic!("expected open, got {progress:?}")
    };
    progress = call
        .resume(mock_file_handle("/data/sample.txt"), PrintWriter::Stdout)
        .unwrap();

    let RunProgress::OsCall(call) = progress else {
        panic!("expected the buffered read, got {progress:?}")
    };
    assert_eq!(call.function_call.name(), "Path.read_text");
    progress = call.resume(ExtFunctionResult::Future(7), PrintWriter::Stdout).unwrap();

    let RunProgress::OsCall(call) = progress else {
        panic!("expected getenv, got {progress:?}")
    };
    assert_eq!(call.function_call.name(), "os.getenv");
    let progress = call
        .resume(MontyObject::string("env-value".to_owned()), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(
        progress.into_complete().expect("expected Complete"),
        MontyObject::string("env-value".to_owned())
    );
}

#[test]
fn future_answered_os_call_does_not_reshape_a_later_external_result() {
    // The same stranded effect, reached through a *non-OS* suspension: the
    // external call's return value must come back whole, not sliced by the
    // abandoned file's `BufferStore`.
    let code = r"
f = open('/data/sample.txt')
f.read(5)
some_external('x')
";
    let runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let mut progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let RunProgress::OsCall(call) = progress else {
        panic!("expected open, got {progress:?}")
    };
    progress = call
        .resume(mock_file_handle("/data/sample.txt"), PrintWriter::Stdout)
        .unwrap();
    let RunProgress::OsCall(call) = progress else {
        panic!("expected the buffered read, got {progress:?}")
    };
    assert_eq!(call.function_call.name(), "Path.read_text");
    progress = call.resume(ExtFunctionResult::Future(7), PrintWriter::Stdout).unwrap();

    let RunProgress::FunctionCall(call) = progress else {
        panic!("expected the external call, got {progress:?}")
    };
    assert_eq!(call.function_name, "some_external");
    let progress = call
        .resume(MontyObject::string("external-result".to_owned()), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(
        progress.into_complete().expect("expected Complete"),
        MontyObject::string("external-result".to_owned())
    );
}

// =============================================================================
// time.time() / time.sleep() / asyncio.sleep() when they reach the host
// =============================================================================

/// Every clock reader shares the `time.time` call, naming itself as the caller
/// so a host can answer them differently.
#[test]
fn time_clocks_yield_one_oscall_naming_the_caller() {
    for caller in [
        "time.time",
        "time.time_ns",
        "time.monotonic",
        "time.monotonic_ns",
        "time.perf_counter",
        "time.perf_counter_ns",
        "time.gmtime",
        "time.localtime",
        "time.asctime",
        "time.ctime",
    ] {
        let (func, args) = run_to_oscall(&format!("import time\n{caller}()"));
        assert_eq!(func, "time.time", "{caller}");
        assert_eq!(args, vec![MontyObject::string(caller)], "{caller}");
    }
    // strftime reaches it only when it was given no time of its own
    let (func, args) = run_to_oscall("import time\ntime.strftime('%Y')");
    assert_eq!(func, "time.time");
    assert_eq!(args, vec![MontyObject::string("time.strftime")]);
}

/// The host answers epoch seconds; the conversion still happens in the sandbox.
#[test]
fn time_conversions_reshape_the_hosts_answer() {
    let epoch = MontyObject::float(1_700_000_000.5);
    for (code, expected) in [
        ("time.gmtime().tm_year", MontyObject::int(2023)),
        // the fraction survives the reshape; the broken-down fields floor it
        ("time.time_ns()", MontyObject::int(1_700_000_000_500_000_000)),
        ("time.gmtime().tm_sec", MontyObject::int(20)),
        ("time.ctime()", MontyObject::string("Tue Nov 14 22:13:20 2023")),
        ("time.strftime(\'%Y-%m-%d\')", MontyObject::string("2023-11-14")),
    ] {
        let (_, _, result) = run_oscall_with_result(&format!("import time\n{code}"), epoch.clone());
        assert_eq!(result, expected, "{code}");
    }
}

#[test]
fn utcnow_converts_the_host_clock_to_a_naive_utc_datetime() {
    let (func, args, result) = run_oscall_with_result(
        "from datetime import datetime\ndatetime.utcnow() == datetime(1970, 1, 1, microsecond=123456)",
        MontyObject::float(0.123_456_789),
    );
    assert_eq!(func, "time.time");
    assert_eq!(args, vec![MontyObject::string("time.time")]);
    assert_eq!(result, MontyObject::bool(true));
}

/// The process clocks follow their own policy, so they never reach the host.
#[test]
fn process_time_does_not_reach_the_host() {
    let runner = host_runner("import time\ntime.process_time()");
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(
        progress.into_complete().expect("answered in the sandbox"),
        MontyObject::float(0.0)
    );
}

#[test]
fn time_time_result_used() {
    let code = "import time\ntime.time() + 1";
    let (func, _, result) = run_oscall_with_result(code, MontyObject::float(1_700_000_000.5));
    assert_eq!(func, "time.time");
    assert_eq!(result, MontyObject::float(1_700_000_001.5));
}

#[test]
fn time_sleep_yields_the_delay_as_float_seconds() {
    let (func, args) = run_to_oscall("import time\ntime.sleep(1.5)");
    assert_eq!(func, "time.sleep");
    assert_eq!(args, vec![MontyObject::float(1.5)]);
    // an int length reaches the host as seconds too
    let (_, args) = run_to_oscall("import time\ntime.sleep(2)");
    assert_eq!(args, vec![MontyObject::float(2.0)]);
}

/// Whatever the host answers with, `time.sleep()` evaluates to `None` — the
/// `DiscardResult` effect, which also keeps a careless host from handing
/// sandboxed code a value CPython never produces.
#[test]
fn time_sleep_discards_the_host_answer() {
    let code = "import time\nrepr(time.sleep(0))";
    let (_, _, result) = run_oscall_with_result(code, MontyObject::string("surprise".to_owned()));
    assert_eq!(result, MontyObject::string("None".to_owned()));
}

/// A future would let execution continue before the wait it asked for ended,
/// so the sandbox refuses one rather than carrying on.
#[test]
fn time_sleep_refuses_a_future_answer() {
    let runner = host_runner("import time\ntime.sleep(0)");
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let RunProgress::OsCall(call) = progress else {
        panic!("expected the sleep, got {progress:?}")
    };
    let err = call
        .resume(ExtFunctionResult::Future(1), PrintWriter::Stdout)
        .expect_err("a future is not an answer to a blocking wait");
    assert!(
        err.to_string()
            .ends_with("RuntimeError: time.sleep cannot be answered with a future"),
        "unexpected error: {err}"
    );
}

/// Only the delay reaches the host: `result` stays in the sandbox.
#[test]
fn asyncio_sleep_yields_only_the_delay() {
    let (func, args) = run_to_oscall("import asyncio\nasyncio.sleep(0.25, 'value')");
    assert_eq!(func, "asyncio.sleep");
    assert_eq!(args, vec![MontyObject::float(0.25)]);
}

/// The host answered immediately, so the `await` finds a settled awaitable
/// holding `result` rather than the host's answer.
#[test]
fn asyncio_sleep_answered_by_value_is_awaitable() {
    let code = "import asyncio\nasyncio.run(asyncio.sleep(0, 'woken'))";
    let (func, _, result) = run_oscall_with_result(code, MontyObject::none());
    assert_eq!(func, "asyncio.sleep");
    assert_eq!(result, MontyObject::string("woken".to_owned()));
}

/// Both sleeps ignore the host's answer, so one with no sandbox form (a
/// host object's repr) completes them rather than failing conversion.
#[test]
fn sleeps_ignore_an_unconvertible_answer() {
    let repr = || MontyObject::repr("<host object>".to_owned());
    let (_, _, result) = run_oscall_with_result("import time\ntime.sleep(0)", repr());
    assert_eq!(result, MontyObject::none());
    let (_, _, result) = run_oscall_with_result("import asyncio\nasyncio.run(asyncio.sleep(0, 'woken'))", repr());
    assert_eq!(result, MontyObject::string("woken".to_owned()));
}

/// `result` never crosses the host boundary, so a value that has no wire
/// form — a function — survives, as in CPython.
#[test]
fn asyncio_sleep_result_need_not_be_convertible() {
    let code = "import asyncio\ndef f():\n    return 42\nasyncio.run(asyncio.sleep(0, f))()";
    let (func, _, result) = run_oscall_with_result(code, MontyObject::none());
    assert_eq!(func, "asyncio.sleep");
    assert_eq!(result, MontyObject::int(42));
}

/// A host that runs an event loop answers with a future instead and resolves
/// it when the delay elapses; the awaiting task blocks until it does, then
/// produces `result` whatever the host resolved with.
#[test]
fn asyncio_sleep_answered_with_a_future_blocks_until_resolved() {
    let runner = host_runner("import asyncio\nasyncio.run(asyncio.sleep(5, 'late'))");
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let RunProgress::OsCall(call) = progress else {
        panic!("expected the sleep, got {progress:?}")
    };
    assert_eq!(call.function_call.name(), "asyncio.sleep");
    let call_id = call.call_id;
    let progress = call
        .resume(ExtFunctionResult::Future(call_id), PrintWriter::Stdout)
        .unwrap();

    let RunProgress::ResolveFutures(state) = progress else {
        panic!("expected the await to block, got {progress:?}")
    };
    assert_eq!(state.pending_call_ids(), vec![call_id]);
    let progress = state
        .resume(vec![(call_id, MontyObject::none().into())], PrintWriter::Stdout)
        .unwrap();
    assert_eq!(
        progress.into_complete().expect("expected Complete"),
        MontyObject::string("late".to_owned())
    );
}

/// An `asyncio.sleep` awaited at once, with nothing else to run, may be
/// answered eagerly: the wait is done, so the `await` finds the sleep
/// settled and no `ResolveFutures` round trip follows.
#[test]
fn asyncio_sleep_awaited_at_once_allows_an_eager_answer() {
    let code = "import asyncio\nasync def main():\n    return await asyncio.sleep(5, 'late')\nasyncio.run(main())";
    let runner = host_runner(code);
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let RunProgress::OsCall(call) = progress else {
        panic!("expected the sleep, got {progress:?}")
    };
    assert!(call.allow_eager_await);
    let progress = call.resume_eager(Ok(MontyObject::none()), PrintWriter::Stdout).unwrap();
    assert_eq!(
        progress.into_complete().expect("expected Complete"),
        MontyObject::string("late".to_owned())
    );
}

/// The eager hint needs an immediate `await`: a sleep passed to `asyncio.run`
/// is not awaited by the calling frame, and `time.sleep` never is. Each call
/// is answered rather than dropped, so the run releases what it holds.
#[test]
fn only_an_immediately_awaited_asyncio_sleep_allows_an_eager_answer() {
    for (code, expected) in [
        (
            "import asyncio\nasyncio.run(asyncio.sleep(0, 'x'))",
            MontyObject::string("x"),
        ),
        ("import time\ntime.sleep(0)", MontyObject::none()),
    ] {
        let runner = host_runner(code);
        let progress = runner
            .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap();
        let RunProgress::OsCall(call) = progress else {
            panic!("expected the sleep, got {progress:?}")
        };
        assert!(!call.allow_eager_await, "{code}");
        let progress = call.resume(MontyObject::none(), PrintWriter::Stdout).unwrap();
        assert_eq!(progress.into_complete().expect("expected Complete"), expected, "{code}");
    }
}

/// A sleep answered with a future but never awaited is freed with its
/// pending future once the run completes; the heap's own walkers must
/// release the `result` it still holds (`memory-model-checks` verifies).
#[test]
fn unawaited_sleep_future_releases_its_result() {
    let code = "import asyncio\nx = asyncio.sleep(5, [1, 2])\n'done'";
    let runner = host_runner(code);
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let RunProgress::OsCall(call) = progress else {
        panic!("expected the sleep, got {progress:?}")
    };
    let call_id = call.call_id;
    let progress = call
        .resume(ExtFunctionResult::Future(call_id), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(
        progress.into_complete().expect("expected Complete"),
        MontyObject::string("done")
    );
}

/// A future the host rejects raises at the `await`; `result` is dropped
/// with it rather than leaking.
#[test]
fn asyncio_sleep_answered_with_a_failed_future_raises() {
    let code = "import asyncio\nasync def main():\n    try:\n        await asyncio.sleep(5, [1, 2])\n    except OSError as e:\n        return str(e)\nasyncio.run(main())";
    let runner = host_runner(code);
    let progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let RunProgress::OsCall(call) = progress else {
        panic!("expected the sleep, got {progress:?}")
    };
    let call_id = call.call_id;
    let progress = call
        .resume(ExtFunctionResult::Future(call_id), PrintWriter::Stdout)
        .unwrap();
    let RunProgress::ResolveFutures(state) = progress else {
        panic!("expected the await to block, got {progress:?}")
    };
    let interrupted = MontyException::new(ExcType::OSError, Some("wait interrupted".to_owned()));
    let progress = state
        .resume(
            vec![(call_id, ExtFunctionResult::Error(interrupted))],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(
        progress.into_complete().expect("expected Complete"),
        MontyObject::string("wait interrupted".to_owned())
    );
}

/// The positional arguments of a call as owned values.
fn positional(call: &CallArgs) -> Vec<MontyObject> {
    call.args().map(|arg| arg.to_owned()).collect()
}

/// A `StatResult` whose identity fields are set, for `os.path.samefile`.
fn stat_with_identity(ino: i64, dev: i64) -> MontyObject {
    MontyObject::named_tuple(
        "StatResult".to_owned(),
        vec!["st_mode".to_owned(), "st_ino".to_owned(), "st_dev".to_owned()],
        vec![
            MontyObject::int(0o100_644),
            MontyObject::int(ino),
            MontyObject::int(dev),
        ],
    )
}

/// Drives `os.path.samefile(f1, f2)` through its two `Path.stat` calls.
fn run_samefile(first: MontyObject, second: MontyObject) -> MontyObject {
    let call = run_to_oscall_start("import os\nos.path.samefile('a', 'sub/../a')");
    assert_eq!(call.function_call.name(), "Path.stat");
    let RunProgress::OsCall(call) = call.resume(first, PrintWriter::Stdout).unwrap() else {
        panic!("expected the second Path.stat");
    };
    assert_eq!(call.function_call.name(), "Path.stat");
    call.resume(second, PrintWriter::Stdout)
        .unwrap()
        .into_complete()
        .expect("expected Complete after the second stat")
}

#[test]
fn os_path_samefile_compares_identities_when_the_host_reports_them() {
    assert_eq!(
        run_samefile(stat_with_identity(5, 1), stat_with_identity(5, 1)),
        MontyObject::bool(true)
    );
    // Same normalized path, different inode: the host's identity wins.
    assert_eq!(
        run_samefile(stat_with_identity(5, 1), stat_with_identity(6, 1)),
        MontyObject::bool(false)
    );
}

#[test]
fn os_path_samefile_falls_back_to_paths_without_identities() {
    // Mounts report `st_ino` and `st_dev` as 0, so 'a' and 'sub/../a' compare by normalized path.
    assert_eq!(
        run_samefile(file_stat(0o644, 1, 0.0), file_stat(0o644, 2, 0.0)),
        MontyObject::bool(true)
    );
}

// =============================================================================
// Path.scan: os.scandir, os.walk, Path.walk, Path.glob
// =============================================================================

/// The `ScanArgs` the first OS call of `code` carries, run in `/data`.
fn scan_args(code: &str) -> ScanArgs {
    match run_to_oscall_in(code, "/data") {
        OsFunctionCall::Scan(args) => args,
        call => panic!("expected Path.scan, got {}", call.name()),
    }
}

/// Parts of a glob pattern as `ScanArgs::pattern` carries them.
fn parts(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

#[test]
fn scandir_and_walk_scan_args() {
    let args = scan_args("import os; os.scandir()");
    assert_eq!(args, ScanArgs::listing("/data/.".into(), Some(1), false));
    let args = scan_args("import os; os.walk('sub', followlinks=True)");
    assert_eq!(args, ScanArgs::listing("/data/sub".into(), None, true));
    let args = scan_args("from pathlib import Path; Path('/abs').walk()");
    assert_eq!(args, ScanArgs::listing("/abs".into(), None, false));
}

#[test]
fn glob_hoists_its_literal_prefix_into_the_scan_root() {
    let args = scan_args("from pathlib import Path; Path('.').glob('src/pkg/*.py')");
    assert_eq!(args.path.as_str(), "/data/src/pkg");
    assert_eq!(args.pattern, Some(parts(&["*.py"])));
    assert_eq!(args.max_depth, Some(1));
    assert!(!args.follow_symlinks);

    let args = scan_args("from pathlib import Path; Path('.').glob('*/x/**/*.py')");
    assert_eq!(args.path.as_str(), "/data/.");
    assert_eq!(args.pattern, Some(parts(&["*", "x", "**", "*.py"])));
    assert_eq!(args.max_depth, None);
    // a pattern-ignoring host must descend symlinks that `*` can match
    assert!(args.follow_symlinks);

    // a fully literal pattern is an existence check of the root
    let args = scan_args("from pathlib import Path; Path('a').glob('b/c.txt')");
    assert_eq!(args, ScanArgs::listing("/data/a/b/c.txt".into(), Some(0), false));

    // an explicit `case_sensitive` lists literal parts too, as CPython does
    let args = scan_args("from pathlib import Path; Path('.').glob('src/*.PY', case_sensitive=False)");
    assert_eq!(args.path.as_str(), "/data/.");
    assert_eq!(args.pattern, Some(parts(&["src", "*.PY"])));
    assert_eq!(args.case_sensitive, Some(false));

    let args = scan_args("from pathlib import Path; Path('.').rglob('*.py', recurse_symlinks=True)");
    assert_eq!(args.pattern, Some(parts(&["**", "*.py"])));
    assert!(args.recurse_symlinks);
    assert!(args.follow_symlinks);
}

/// A reply entry; `kind` is `d`(ir), `f`(ile) or `l`(ink to a directory).
fn entry(path: &str, kind: char) -> ScanEntry {
    ScanEntry {
        path: path.to_owned(),
        info: EntryInfo {
            is_dir: kind != 'f',
            is_file: kind == 'f',
            is_symlink: kind == 'l',
        },
    }
}

/// Runs `code` against a host that ignores the pattern and answers with
/// `entries`, returning the program's result.
fn run_with_scan_reply(code: &str, entries: Vec<ScanEntry>) -> MontyObject {
    run_oscall_with_result(code, scan_reply(entries)).2
}

#[test]
fn glob_filters_a_reply_that_ignores_the_pattern() {
    let tree = || {
        vec![
            entry("", 'd'),
            entry("a.py", 'f'),
            entry("b.txt", 'f'),
            entry("pkg", 'd'),
            entry("pkg/c.py", 'f'),
            entry("pkg/sub", 'd'),
            entry("pkg/sub/d.py", 'f'),
            entry("link", 'l'),
            entry("link/c.py", 'f'),
        ]
    };
    let code = "from pathlib import Path\nsorted(str(p) for p in Path('r').glob('**/*.py'))";
    let expected = ["r/a.py", "r/pkg/c.py", "r/pkg/sub/d.py"].map(|p| MontyObject::string(p.to_owned()));
    assert_eq!(run_with_scan_reply(code, tree()), MontyObject::list(expected));
    // `*` descends a symlinked directory where `**` does not
    let code = "from pathlib import Path\nsorted(str(p) for p in Path('r').glob('*/c.py'))";
    let expected = ["r/link/c.py", "r/pkg/c.py"].map(|p| MontyObject::string(p.to_owned()));
    assert_eq!(run_with_scan_reply(code, tree()), MontyObject::list(expected));
    let code = "from pathlib import Path\nsorted(str(p) for p in Path('r').glob('**/', recurse_symlinks=True))";
    let expected = ["r", "r/link", "r/pkg", "r/pkg/sub"].map(|p| MontyObject::string(p.to_owned()));
    assert_eq!(run_with_scan_reply(code, tree()), MontyObject::list(expected));
}

#[test]
fn walk_lists_symlinked_directories_as_os_walk_does() {
    let tree = || vec![entry("", 'd'), entry("real", 'd'), entry("link", 'l'), entry("f", 'f')];
    let code = "import os\n[(d, n, f) for d, n, f in os.walk('r')]";
    let walked = run_with_scan_reply(code, tree());
    let tuple = |dir: &str, dirs: &[&str], files: &[&str]| {
        let strings = |items: &[&str]| MontyObject::list(items.iter().map(|i| MontyObject::string((*i).to_owned())));
        MontyObject::tuple([MontyObject::string(dir.to_owned()), strings(dirs), strings(files)])
    };
    // `os.walk` lists the link among the directories but does not descend it
    assert_eq!(
        walked,
        MontyObject::list([tuple("r", &["link", "real"], &["f"]), tuple("r/real", &[], &[])])
    );
    // `Path.walk` lists it among the files
    let code = "from pathlib import Path\n[(str(d), n, f) for d, n, f in Path('r').walk()]";
    assert_eq!(
        run_with_scan_reply(code, tree()),
        MontyObject::list([tuple("r", &["real"], &["f", "link"]), tuple("r/real", &[], &[])])
    );
}

#[test]
fn os_path_realpath_strict_rejects_a_nul_in_the_resolved_path() {
    // Without this the chained `Path.exists` would answer `False` locally and
    // strict `realpath` would return a bool.
    let call = run_to_oscall_start("import os\nos.path.realpath('a', strict=True)");
    assert_eq!(call.function_call.name(), "Path.resolve");
    let err = call
        .resume(MontyObject::path("/mnt/a\0b".to_owned()), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(
        err.to_string().lines().last().unwrap_or_default(),
        "ValueError: lstat: embedded null character in path"
    );
}

#[test]
fn os_path_expandvars_charges_its_amplified_result() {
    // 20k two-byte references to a 1000-byte value amplify the input 500x; the
    // expansion must stop at the memory limit rather than build the 20 MB result.
    let runner = MontyRun::new(
        "import os\nos.path.expandvars('$V' * 20_000)".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(1 << 20));
    let RunProgress::OsCall(call) = runner.start(vec![], tracker, PrintWriter::Stdout).unwrap() else {
        panic!("expected the os.environ call");
    };
    assert_eq!(call.function_call.name(), "os.environ");
    let environ = MontyObject::dict([(MontyObject::string("V"), MontyObject::string("x".repeat(1000)))]);
    let err = call.resume(environ, PrintWriter::Stdout).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::MemoryError);
}

#[test]
fn empty_walk_reports_enoent_on_iteration_without_a_host_call() {
    let code = r#"
import os
assert list(os.walk('')) == []
errors = []
walk = os.walk('', onerror=lambda e: errors.append((type(e).__name__, str(e))))
assert errors == []
assert list(walk) == []
assert errors == [('FileNotFoundError', "[Errno 2] No such file or directory: ''")]
assert list(walk) == []
assert len(errors) == 1

def fail(error):
    raise error

walk = os.walk('', onerror=fail)
try:
    next(walk)
    assert False
except FileNotFoundError:
    pass
assert list(walk) == []
"#;
    host_runner(code)
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap()
        .into_complete()
        .expect("an empty walk must not call the host");
}

#[test]
fn scan_rejects_malformed_replies() {
    let call = run_to_oscall_start("import os\nos.scandir('/mnt')");
    let err = call
        .resume(MontyObject::list([MontyObject::int(3)]), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(
        err.to_string().lines().last().unwrap_or_default(),
        "RuntimeError: invalid return type: os.scandir: expected (path, is_dir, is_file, is_symlink) tuples, got int"
    );
    let call = run_to_oscall_start("import os\nos.scandir('/mnt')");
    let reply = scan_reply([entry("../escape", 'f')]);
    let err = call.resume(reply, PrintWriter::Stdout).unwrap_err();
    assert_eq!(
        err.to_string().lines().last().unwrap_or_default(),
        "RuntimeError: invalid return type: os.scandir: scan entry path \"../escape\" is not relative to the scan root"
    );
}

/// Bottom-up walks queue their steps on the heap, so tree depth costs no Rust stack.
#[test]
fn deep_bottom_up_walk_does_not_recurse() {
    let mut tree = vec![entry("", 'd')];
    let mut path = String::new();
    for _ in 0..8_000 {
        path = if path.is_empty() {
            "d".to_owned()
        } else {
            format!("{path}/d")
        };
        tree.push(entry(&path, 'd'));
    }
    let code = "import os\nlen(list(os.walk('r', topdown=False)))";
    assert_eq!(run_with_scan_reply(code, tree), MontyObject::int(8_001));
}

/// `..` after a wildcard is collapsed in the result and its target matched once,
/// where CPython spells out `sub/deep/../c.txt`.
#[test]
fn glob_collapses_dot_dot_after_a_wildcard() {
    let tree = vec![
        entry("", 'd'),
        entry("a", 'd'),
        entry("b", 'd'),
        entry("c.txt", 'f'),
        entry("a/x", 'd'),
        entry("a/y", 'd'),
        entry("a/c.txt", 'f'),
    ];
    let code = "from pathlib import Path\nsorted(str(p) for p in Path('r').glob('*/../c.txt'))";
    let expected = [MontyObject::string("r/c.txt".to_owned())];
    assert_eq!(run_with_scan_reply(code, tree.clone()), MontyObject::list(expected));
    let code = "from pathlib import Path\nsorted(str(p) for p in Path('r').glob('*/*/../c.txt'))";
    let expected = [MontyObject::string("r/a/c.txt".to_owned())];
    assert_eq!(run_with_scan_reply(code, tree), MontyObject::list(expected));
    // the receiver's own `..` keeps its spelling: it is hoisted into the scan root
    let code = "from pathlib import Path\nsorted(str(p) for p in Path('r/a/..').glob('c.txt'))";
    let expected = [MontyObject::string("r/a/../c.txt".to_owned())];
    assert_eq!(
        run_with_scan_reply(code, vec![entry("", 'd')]),
        MontyObject::list(expected)
    );
}

/// A literal glob only matches when the reply actually described the root.
#[test]
fn literal_glob_needs_a_described_root() {
    let code = "from pathlib import Path\nlist(Path('r').glob('a.txt'))";
    assert_eq!(run_with_scan_reply(code, vec![]), MontyObject::list([]));
    let code = "from pathlib import Path\n[str(p) for p in Path('r').glob('a.txt')]";
    assert_eq!(
        run_with_scan_reply(code, vec![entry("", 'f')]),
        MontyObject::list([MontyObject::string("r/a.txt".to_owned())])
    );
}

/// A host that selected a glob's matches has them used as they are, spelled
/// as `pathlib` does; only a glob with a pattern part accepts them.
#[test]
fn glob_uses_matches_the_host_selected() {
    let matches =
        |paths: &[&str]| ScanReply::Matches(paths.iter().map(|path| (*path).to_owned()).collect()).into_object();
    // not re-filtered: `b.txt` would fail the pattern
    let code = "from pathlib import Path\n[str(p) for p in Path('r').glob('**/*.py')]";
    let (.., result) = run_oscall_with_result(code, matches(&["a.py", "pkg/c.py", "b.txt"]));
    let expected = ["r/a.py", "r/pkg/c.py", "r/b.txt"].map(|p| MontyObject::string(p.to_owned()));
    assert_eq!(result, MontyObject::list(expected));
    // a trailing `/` from a directory match is stripped where `pathlib` strips it
    let code = "from pathlib import Path\n[str(p) for p in Path('r').glob('**/')]";
    let (.., result) = run_oscall_with_result(code, matches(&["", "pkg/"]));
    let expected = ["r", "r/pkg"].map(|p| MontyObject::string(p.to_owned()));
    assert_eq!(result, MontyObject::list(expected));

    let call = run_to_oscall_start("import os\nos.scandir('/mnt')");
    let err = call.resume(matches(&["a.py"]), PrintWriter::Stdout).unwrap_err();
    assert_eq!(
        err.to_string().lines().last().unwrap_or_default(),
        "RuntimeError: invalid return type: os.scandir: glob matches answer only a glob scan"
    );
    // an all-literal glob is sent as a listing, so `require_dir` still applies
    let call = run_to_oscall_start("from pathlib import Path\nlist(Path('r').glob('a/'))");
    let err = call.resume(matches(&[""]), PrintWriter::Stdout).unwrap_err();
    assert_eq!(
        err.to_string().lines().last().unwrap_or_default(),
        "RuntimeError: invalid return type: Path.glob: glob matches answer only a glob scan"
    );
    let call = run_to_oscall_start("from pathlib import Path\nlist(Path('r').glob('*'))");
    let err = call.resume(matches(&["../x"]), PrintWriter::Stdout).unwrap_err();
    assert_eq!(
        err.to_string().lines().last().unwrap_or_default(),
        "RuntimeError: invalid return type: Path.glob: glob match \"../x\" is not relative to the scan root"
    );
}

#[test]
fn path_rename_and_replace_return_the_spelled_target() {
    for method in ["rename", "replace"] {
        for target in ["'sub/../after.txt'", "Path('sub/../after.txt')"] {
            let code = format!("from pathlib import Path\nPath('before.txt').{method}(target={target})");
            let (name, args, result) = run_oscall_with_result(&code, MontyObject::none());
            assert_eq!(name, "Path.rename");
            assert_eq!(args.len(), 2);
            assert_eq!(result, MontyObject::path("sub/../after.txt".to_owned()));
        }
        let code = format!("from pathlib import Path\nPath('/before').{method}('/after')");
        let (_, _, result) = run_oscall_with_result(&code, MontyObject::string("ignored".to_owned()));
        assert_eq!(result, MontyObject::path("/after".to_owned()));

        let code = format!("import os\nos.{method}('/before', '/after')");
        let (_, _, result) = run_oscall_with_result(&code, MontyObject::none());
        assert_eq!(result, MontyObject::none());
    }
}

fn run_with_os_reply(code: &str, reply: impl Into<ExtFunctionResult>) -> Result<MontyObject, MontyException> {
    let progress = host_runner(code).start(vec![], ResourceTracker::default(), PrintWriter::Stdout)?;
    let RunProgress::OsCall(call) = progress else {
        panic!("expected OS call")
    };
    call.resume(reply, PrintWriter::Stdout)?
        .into_complete()
        .ok_or_else(|| MontyException::new(ExcType::RuntimeError, Some("expected completion".to_owned())))
}

#[test]
fn path_unlink_suppresses_only_missing_files_when_requested() {
    for option in ["True", "1", "'yes'", "[1]"] {
        let code = format!("from pathlib import Path\nPath('/missing').unlink(missing_ok={option})");
        let error = MontyException::new(ExcType::FileNotFoundError, Some("missing".to_owned()));
        assert_eq!(run_with_os_reply(&code, error).unwrap(), MontyObject::none());
    }
    for args in ["", "False", "missing_ok=False", "missing_ok=[]"] {
        let code = format!("from pathlib import Path\nPath('/missing').unlink({args})");
        let error = MontyException::new(ExcType::FileNotFoundError, Some("missing".to_owned()));
        assert_eq!(
            run_with_os_reply(&code, error).unwrap_err().exc_type(),
            ExcType::FileNotFoundError
        );
    }
    for exc in [ExcType::PermissionError, ExcType::IsADirectoryError, ExcType::OSError] {
        let error = MontyException::new(exc, Some("denied".to_owned()));
        assert_eq!(
            run_with_os_reply("from pathlib import Path\nPath('/bad').unlink(True)", error)
                .unwrap_err()
                .exc_type(),
            exc
        );
    }
    assert_eq!(
        run_with_os_reply(
            "from pathlib import Path\nPath('/file').unlink(True)",
            MontyObject::int(7)
        )
        .unwrap(),
        MontyObject::none()
    );
}

#[test]
fn path_rename_and_replace_reject_invalid_targets() {
    for method in ["rename", "replace"] {
        for (target, accepted, type_name) in [
            ("None", "string, bytes or os.PathLike", "NoneType"),
            ("42", "string, bytes or os.PathLike", "int"),
            ("[]", "string, bytes or os.PathLike", "list"),
            ("b'after'", "string or os.PathLike", "bytes"),
        ] {
            let code = format!("from pathlib import Path\nPath('/before').{method}(target={target})");
            let error = host_runner(&code)
                .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
                .unwrap_err();
            assert_eq!(error.exc_type(), ExcType::TypeError);
            assert_eq!(
                error.message(),
                Some(format!("{method}: dst should be {accepted}, not {type_name}").as_str())
            );
        }
    }
}

#[test]
fn path_and_os_mkdir_validate_mode_types() {
    for expression in ["Path('/dir').mkdir", "os.mkdir"] {
        let prefix = "from pathlib import Path\nimport os\n";
        let path_arg = if expression == "os.mkdir" { "'/dir', " } else { "" };
        for mode in ["True", "False"] {
            let code = format!("{prefix}{expression}({path_arg}mode={mode})");
            assert_eq!(run_to_oscall(&code).0, "Path.mkdir");
        }
        for mode in ["None", "'700'", "1.5", "[]"] {
            let code = format!("{prefix}{expression}({path_arg}mode={mode})");
            let error = host_runner(&code)
                .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
                .unwrap_err();
            assert_eq!(error.exc_type(), ExcType::TypeError);
            assert!(error.message().unwrap().contains("cannot be interpreted as an integer"));
        }
        for (body, expected) in [
            ("return 2**40", ExcType::OverflowError),
            ("return '700'", ExcType::TypeError),
            ("raise ValueError('invalid mode')", ExcType::ValueError),
        ] {
            let code = format!(
                "{prefix}class Mode:\n    def __index__(self):\n        {body}\n{expression}({path_arg}mode=Mode())"
            );
            let error = host_runner(&code)
                .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
                .unwrap_err();
            assert_eq!(error.exc_type(), expected);
        }
    }
}

#[test]
fn path_rename_host_errors_propagate() {
    for method in ["rename", "replace"] {
        let code = format!("from pathlib import Path\nPath('/before').{method}('/after')");
        let error = MontyException::new(ExcType::PermissionError, Some("denied".to_owned()));
        assert_eq!(
            run_with_os_reply(&code, error).unwrap_err().exc_type(),
            ExcType::PermissionError
        );
    }
}

#[test]
fn path_stat_accepts_explicit_follow_symlinks() {
    let (name, _, result) = run_oscall_with_result(
        "from pathlib import Path\nPath('/file').stat(follow_symlinks=True).st_size",
        file_stat(0o644, 12, 0.0),
    );
    assert_eq!(name, "Path.stat");
    assert_eq!(result, MontyObject::int(12));
    let error = host_runner("from pathlib import Path\nPath('/file').stat(follow_symlinks=False)")
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::NotImplementedError);
}

#[test]
fn path_mutation_and_stat_arity_errors_count_self() {
    for (call, message) in [
        ("stat(True)", "Path.stat() takes 1 positional argument but 2 were given"),
        (
            "rename('target', 'extra')",
            "Path.rename() takes 2 positional arguments but 3 were given",
        ),
        (
            "replace('target', 'extra')",
            "Path.replace() takes 2 positional arguments but 3 were given",
        ),
        (
            "unlink(True, False)",
            "Path.unlink() takes from 1 to 2 positional arguments but 3 were given",
        ),
    ] {
        let error = host_runner(&format!("from pathlib import Path\nPath('/file').{call}"))
            .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap_err();
        assert_eq!(error.exc_type(), ExcType::TypeError);
        assert_eq!(error.message(), Some(message));
    }
}

#[test]
fn path_mkdir_validates_c_int_modes_and_counts_self() {
    for mode in ["2**40", "-(2**40)", "2**100"] {
        for code in [
            format!("from pathlib import Path\nPath('/dir').mkdir(mode={mode})"),
            format!("import os\nos.mkdir('/dir', mode={mode})"),
        ] {
            let error = host_runner(&code)
                .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
                .unwrap_err();
            assert_eq!(error.exc_type(), ExcType::OverflowError);
        }
    }
    let error = host_runner("from pathlib import Path\nPath('/dir').mkdir(0o777, False, False, 'extra')")
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(
        error.message(),
        Some("Path.mkdir() takes from 1 to 4 positional arguments but 5 were given")
    );
}

#[test]
fn path_result_effects_survive_a_dump() {
    for (code, reply, expected) in [
        (
            "from pathlib import Path\nPath('before').rename(target='after')",
            ExtFunctionResult::Return(MontyObject::none()),
            MontyObject::path("after".to_owned()),
        ),
        (
            "from pathlib import Path\nPath('before').replace(target='after')",
            ExtFunctionResult::Return(MontyObject::none()),
            MontyObject::path("after".to_owned()),
        ),
        (
            "from pathlib import Path\nPath('missing').unlink(missing_ok=True)",
            ExtFunctionResult::Error(MontyException::new(ExcType::FileNotFoundError, None)),
            MontyObject::none(),
        ),
    ] {
        let progress = host_runner(code)
            .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap();
        let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
        let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
            panic!("expected running session")
        };
        let call = restored.into_os_call().unwrap();
        progress
            .into_os_call()
            .unwrap()
            .resume(
                match &reply {
                    ExtFunctionResult::Return(value) => ExtFunctionResult::Return(value.clone()),
                    ExtFunctionResult::Error(error) => ExtFunctionResult::Error(error.clone()),
                    _ => unreachable!(),
                },
                PrintWriter::Stdout,
            )
            .unwrap();
        assert_eq!(
            call.resume(reply, PrintWriter::Stdout)
                .unwrap()
                .into_complete()
                .unwrap(),
            expected
        );
    }
}

#[test]
fn path_samefile_effects_survive_a_dump() {
    let progress = host_runner("from pathlib import Path\nPath('a').samefile('b')")
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected running session")
    };
    let call = restored.into_os_call().unwrap();
    let RunProgress::OsCall(call) = call.resume(stat_with_identity(5, 1), PrintWriter::Stdout).unwrap() else {
        panic!("expected the second Path.stat")
    };
    let bytes = dump("test.py", None, &[], SessionRef::Running(&RunProgress::OsCall(call))).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected running session")
    };
    let call = restored.into_os_call().unwrap();
    assert_eq!(
        call.resume(stat_with_identity(5, 1), PrintWriter::Stdout)
            .unwrap()
            .into_complete()
            .unwrap(),
        MontyObject::bool(true)
    );
}

#[test]
fn path_and_os_mkdir_accept_index_modes() {
    for expression in ["Path('/dir').mkdir(mode=Mode())", "os.mkdir('/dir', mode=Mode())"] {
        let code = format!(
            "from pathlib import Path\nimport os\nclass Mode:\n    def __index__(self):\n        return 0o700\n{expression}"
        );
        assert_eq!(run_to_oscall(&code).0, "Path.mkdir");
    }
}

#[test]
fn mutation_effects_name_the_python_operation() {
    for (code, operation) in [
        (
            "from pathlib import Path\nPath('/file').unlink(missing_ok=True)",
            "Path.unlink",
        ),
        (
            "from pathlib import Path\nPath('/before').rename('/after')",
            "Path.rename",
        ),
        (
            "from pathlib import Path\nPath('/before').replace('/after')",
            "Path.replace",
        ),
    ] {
        let error = run_with_os_reply(code, ExtFunctionResult::Future(1)).unwrap_err();
        assert_eq!(error.exc_type(), ExcType::RuntimeError);
        assert_eq!(
            error.message().unwrap(),
            format!("{operation} cannot be answered with a future")
        );
    }
}

// =============================================================================
// Path.samefile: compare the host's stat identities of two paths
// =============================================================================

/// Drives `first.samefile(second)` through its two `Path.stat` calls.
fn run_path_samefile(code: &str, first: MontyObject, second: MontyObject) -> (MontyObject, MontyObject) {
    let call = run_to_oscall_start(code);
    assert_eq!(call.function_call.name(), "Path.stat");
    let first_args = positional(&call.function_call.clone().to_args());
    let RunProgress::OsCall(call) = call.resume(first, PrintWriter::Stdout).unwrap() else {
        panic!("expected the second Path.stat");
    };
    assert_eq!(call.function_call.name(), "Path.stat");
    let second_args = positional(&call.function_call.clone().to_args());
    let result = call
        .resume(second, PrintWriter::Stdout)
        .unwrap()
        .into_complete()
        .expect("expected Complete after the second stat");
    (
        MontyObject::tuple([first_args[0].clone(), second_args[0].clone()]),
        result,
    )
}

#[test]
fn path_samefile_compares_identities_and_falls_back_to_paths() {
    let code = "from pathlib import Path\nPath('a').samefile('sub/../a')";
    let (args, result) = run_path_samefile(code, stat_with_identity(5, 1), stat_with_identity(5, 1));
    assert_eq!(
        args,
        MontyObject::tuple([MontyObject::path("/a".to_owned()), MontyObject::path("/a".to_owned())])
    );
    assert_eq!(result, MontyObject::bool(true));
    let (_, result) = run_path_samefile(code, stat_with_identity(5, 1), stat_with_identity(6, 1));
    assert_eq!(result, MontyObject::bool(false));
    // Mounts report st_ino and st_dev as 0, so 'a' and 'sub/../a' compare by normalized path.
    let (_, result) = run_path_samefile(code, file_stat(0o644, 1, 0.0), file_stat(0o644, 2, 0.0));
    assert_eq!(result, MontyObject::bool(true));
    let code = "from pathlib import Path\nPath('').samefile('')";
    let (args, result) = run_path_samefile(code, file_stat(0o644, 1, 0.0), file_stat(0o644, 2, 0.0));
    assert_eq!(
        args,
        MontyObject::tuple([MontyObject::path("/".to_owned()), MontyObject::path("/".to_owned())])
    );
    assert_eq!(result, MontyObject::bool(true));
    // A `Path` argument is converted through `value_as_path_str`, and the second
    // `Path.stat` receives its normalized path, not the receiver's.
    let code = "from pathlib import Path\nPath('/file').samefile(Path('/nested/../other'))";
    let (args, result) = run_path_samefile(code, stat_with_identity(5, 1), stat_with_identity(6, 1));
    assert_eq!(
        args,
        MontyObject::tuple([
            MontyObject::path("/file".to_owned()),
            MontyObject::path("/other".to_owned())
        ])
    );
    assert_eq!(result, MontyObject::bool(false));
}

#[test]
fn path_samefile_accepts_str_path_and_direntry_arguments_only() {
    let dir_code = "import os\nfrom pathlib import Path\nPath('/dir').samefile(next(os.scandir('/')))";
    let call = run_to_oscall_start(dir_code);
    assert_eq!(call.function_call.name(), "Path.scan");
    let RunProgress::OsCall(call) = call
        .resume(scan_reply([entry("a.txt", 'f')]), PrintWriter::Stdout)
        .unwrap()
    else {
        panic!("expected the first Path.stat");
    };
    assert_eq!(call.function_call.name(), "Path.stat");
    let RunProgress::OsCall(call) = call.resume(stat_with_identity(5, 1), PrintWriter::Stdout).unwrap() else {
        panic!("expected the second Path.stat");
    };
    assert_eq!(call.function_call.name(), "Path.stat");
    assert_eq!(
        positional(&call.function_call.clone().to_args())[0],
        MontyObject::path("/a.txt".to_owned())
    );
    let result = call
        .resume(stat_with_identity(5, 1), PrintWriter::Stdout)
        .unwrap()
        .into_complete()
        .expect("expected Complete");
    assert_eq!(result, MontyObject::bool(true));

    for (other, type_name) in [
        ("1", "int"),
        ("b'/file'", "bytes"),
        ("None", "NoneType"),
        ("object()", "object"),
    ] {
        let code = format!("from pathlib import Path\nPath('/file').samefile({other})");
        let call = run_to_oscall_start(&code);
        assert_eq!(call.function_call.name(), "Path.stat");
        let error = call.resume(stat_with_identity(5, 1), PrintWriter::Stdout).unwrap_err();
        assert_eq!(error.exc_type(), ExcType::TypeError, "{other}");
        assert_eq!(
            error.message(),
            Some(format!("argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{type_name}'").as_str()),
            "{other}"
        );
    }
    // The first stat fails before the second argument is checked, as in CPython.
    for other in ["1", "'\\0'"] {
        let code = format!("from pathlib import Path\nPath('/missing').samefile({other})");
        let error = run_with_os_reply(
            &code,
            ExtFunctionResult::Error(MontyException::new(
                ExcType::FileNotFoundError,
                Some("[Errno 2] No such file or directory: '/missing'".to_owned()),
            )),
        )
        .unwrap_err();
        assert_eq!(error.exc_type(), ExcType::FileNotFoundError, "{other}");
    }
    // A NUL byte in the second path is rejected after the first stat succeeds.
    let call = run_to_oscall_start("from pathlib import Path\nPath('/file').samefile('/f\\0ile')");
    let error = call.resume(stat_with_identity(5, 1), PrintWriter::Stdout).unwrap_err();
    assert_eq!(error.exc_type(), ExcType::ValueError);
    assert_eq!(error.message(), Some("stat: embedded null character in path"));
}

#[test]
fn path_samefile_arity_and_keyword_errors_count_self_and_other_path() {
    for (call, message) in [
        (
            "Path('/file').samefile()",
            "Path.samefile() missing 1 required positional argument: 'other_path'",
        ),
        (
            "Path('/file').samefile('/a', '/b')",
            "Path.samefile() takes 2 positional arguments but 3 were given",
        ),
        (
            "Path('/file').samefile(x=1)",
            "Path.samefile() got an unexpected keyword argument 'x'",
        ),
        (
            "Path('/file').samefile('/a', other_path='/b')",
            "Path.samefile() got multiple values for argument 'other_path'",
        ),
        (
            "Path('/file').samefile(self=1)",
            "Path.samefile() got multiple values for argument 'self'",
        ),
    ] {
        let error = host_runner(&format!("from pathlib import Path\n{call}"))
            .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap_err();
        assert_eq!(error.exc_type(), ExcType::TypeError, "{call}");
        assert_eq!(error.message(), Some(message), "{call}");
    }
    let (_, result) = run_path_samefile(
        "from pathlib import Path\nPath('/file').samefile(other_path='/a')",
        stat_with_identity(5, 1),
        stat_with_identity(5, 1),
    );
    assert_eq!(result, MontyObject::bool(true));
}

#[test]
fn path_samefile_checks_host_replies_and_names_the_operation() {
    for code in [
        "from pathlib import Path\nPath('/file').samefile('/a')",
        "from pathlib import Path\nPath('/a').samefile('/b')",
    ] {
        let call = run_to_oscall_start(code);
        let error = call.resume(MontyObject::int(1), PrintWriter::Stdout).unwrap_err();
        assert_eq!(
            error.message(),
            Some("invalid return type: Path.samefile requires the host to return a stat result, got int")
        );
    }
    let call = run_to_oscall_start("from pathlib import Path\nPath('/a').samefile('/b')");
    let RunProgress::OsCall(call) = call.resume(stat_with_identity(5, 1), PrintWriter::Stdout).unwrap() else {
        panic!("expected the second Path.stat");
    };
    let error = call.resume(MontyObject::int(1), PrintWriter::Stdout).unwrap_err();
    assert_eq!(
        error.message(),
        Some("invalid return type: Path.samefile requires the host to return a stat result, got int")
    );
    let error = run_with_os_reply(
        "from pathlib import Path\nPath('/a').samefile('/b')",
        ExtFunctionResult::Future(1),
    )
    .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::RuntimeError);
    assert_eq!(error.message(), Some("Path.samefile cannot be answered with a future"));
}
