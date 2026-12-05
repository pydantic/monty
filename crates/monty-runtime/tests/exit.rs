#![cfg(feature = "standalone")]

use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
};

#[test]
fn uncaught_system_exit_sets_the_process_status() {
    for (code, status, stderr) in [
        ("import sys; sys.exit()", 0, ""),
        ("import sys; sys.exit(None)", 0, ""),
        ("import sys; sys.exit(False)", 0, ""),
        ("raise SystemExit(None)", 0, ""),
        ("raise SystemExit(256)", if cfg!(windows) { 256 } else { 0 }, ""),
        (
            "class BadStatus:\n    def __str__(self):\n        raise ValueError('bad status')\nraise SystemExit(BadStatus())",
            1,
            "\n",
        ),
        ("import sys; sys.exit(7)", 7, ""),
        ("raise SystemExit(9)", 9, ""),
        ("import sys; sys.exit((7,))", 7, ""),
        ("import sys; sys.exit(SystemExit(7))", 7, ""),
        ("exc = SystemExit(7); exc.code = 3; raise exc", 3, ""),
        ("import sys; sys.exit('bad input')", 1, "bad input\n"),
        ("import sys; sys.exit(['bad input'])", 1, "['bad input']\n"),
        (
            "import sys\nclass Status:\n    def __str__(self):\n        return 'custom'\nsys.exit(Status())",
            1,
            "custom\n",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_monty"))
            .args(["-c", code])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status), "{code}: {output:?}");
        assert_eq!(output.stderr, stderr.as_bytes(), "{code}");
        assert_eq!(output.stdout, b"", "{code}");
    }
}

#[test]
fn system_exit_after_a_mount_call_runs_finally() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("status.txt"), "6").unwrap();
    let script_path = dir.path().join("script.py");
    fs::write(
        &script_path,
        "import sys\ntry:\n    sys.exit(int(open('/mnt/status.txt').read()))\nfinally:\n    print('cleanup')\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_monty"))
        .args(["-m", &format!("{}::/mnt", dir.path().display())])
        .arg(&script_path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    assert_eq!(output.stdout, b"cleanup\n");
    assert_eq!(output.stderr, b"");
}

#[test]
fn system_exit_during_interactive_startup_allows_inspection() {
    let output = Command::new(env!("CARGO_BIN_EXE_monty"))
        .args(["-i", "-c", "import sys; sys.exit(5)"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("SystemExit: 5"));
}

fn run_prompt(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_monty"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn system_exit_at_the_prompt_sets_the_process_status() {
    let output = run_prompt(&[], b"import sys\nsys.exit(5)\n");
    assert_eq!(output.status.code(), Some(5), "{output:?}");
}

#[test]
fn mounted_prompt_recovers_from_a_name_error_and_exits_from_a_block() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("status.txt"), "6").unwrap();
    let mount = format!("{}::/mnt", dir.path().display());
    let output = run_prompt(
        &["-m", &mount],
        b"\nraise ValueError('first command')\nmissing_name\nif True:\n    path = '/mnt/status.txt'\n\nif True:\n    raise SystemExit(int(open(path).read()))\n\n",
    );
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ValueError: first command"), "{stderr}");
    assert!(stderr.contains("NameError"), "{stderr}");
}

#[test]
fn suspension_error_at_the_prompt_allows_another_command() {
    let output = run_prompt(
        &["--max-total-sleep", "0", "--max-suspensions", "0"],
        b"missing_name\nexit\n",
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("suspension limit 0 exceeded"));
}

#[test]
fn external_call_result_can_set_the_exit_status() {
    let output = Command::new(env!("CARGO_BIN_EXE_monty"))
        .args(["--max-total-sleep", "0", "-c", "raise SystemExit(add_ints(2, 4))"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(6), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn cli_reports_startup_and_execution_errors_with_status_one() {
    for (args, message) in [
        (vec!["--max-sleep=NaN", "-c", "pass"], "invalid --max-sleep"),
        (vec!["--max-total-sleep=NaN", "-c", "pass"], "invalid --max-total-sleep"),
        (
            vec!["--cwd", "relative", "-c", "pass"],
            "--cwd must be an absolute POSIX path",
        ),
        (vec!["-c", "pass", "script.py"], "cannot specify both -c and a file"),
        (vec!["."], "is not a file"),
        (vec!["-c", "if"], "SyntaxError"),
        (vec!["--max-total-sleep", "0", "-c", "missing_name"], "NameError"),
        (
            vec![
                "--max-total-sleep",
                "0",
                "--max-suspensions",
                "0",
                "-c",
                "add_ints(1, 2)",
            ],
            "suspension limit 0 exceeded",
        ),
        (
            vec!["--max-total-sleep", "0", "-c", "add_ints(1)"],
            "add_ints requires exactly 2 arguments",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_monty")).args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{args:?}: {output:?}"
        );
    }
}
