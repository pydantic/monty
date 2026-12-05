#![cfg(feature = "standalone")]

use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn uncaught_system_exit_sets_the_process_status() {
    for (code, status, stderr) in [
        ("import sys; sys.exit()", 0, ""),
        ("import sys; sys.exit(None)", 0, ""),
        ("import sys; sys.exit(False)", 0, ""),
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

#[test]
fn system_exit_at_the_prompt_sets_the_process_status() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_monty"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"import sys\nsys.exit(5)\n").unwrap();
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(5));
}
