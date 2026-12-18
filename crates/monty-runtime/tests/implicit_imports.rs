// every test here drives the standalone CLI, which a worker-only build refuses
#![cfg(feature = "standalone")]

use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
};

use tempfile::TempDir;

fn monty(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_monty"))
        .args(args)
        .output()
        .expect("monty CLI should run")
}

fn first_stdout_line(output: &Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn explicit_imports_are_required_by_default() {
    let output = monty(&["-c", "print(json.loads('42'))"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.lines().last(),
        Some("NameError: name 'json' is not defined. Did you forget to import 'json'?")
    );
}

#[test]
fn commands_files_and_the_type_checker_share_implicit_imports() {
    let code = "print(math.sqrt(json.loads('81')))";
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("implicit.py");
    fs::write(&path, code).unwrap();
    let path = path.to_str().unwrap();
    for args in [
        ["--implicit-imports", "-c", code].as_slice(),
        &["--implicit-imports", "--type-check", "-c", code],
        &["--implicit-imports", "-i", "-c", code],
        &["--implicit-imports", "--type-check", path],
        &["--implicit-imports", "-i", path],
    ] {
        assert_eq!(first_stdout_line(&monty(args)), "9.0", "{args:?}");
    }
}

#[test]
fn repl_without_a_script_uses_implicit_imports() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_monty"))
        // `--cwd` keeps an allocation alive: with no retained argument the CLI's allocator
        // check fails at startup on Windows, where nothing else is allocated by then.
        .args(["--implicit-imports", "--cwd", "/work"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"print(json.loads('40') + 2)\nexit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    // The banner carries the version, so only the printed result is compared.
    assert_eq!(String::from_utf8_lossy(&output.stdout).lines().last(), Some("42"));
}

#[test]
fn subprocess_takes_implicit_imports_from_the_client() {
    let output = monty(&["--implicit-imports", "subprocess"]);
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "error: `subprocess` cannot be combined with --implicit-imports"
    );
}
