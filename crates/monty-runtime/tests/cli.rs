#![cfg(feature = "standalone")]

use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

use insta::assert_snapshot;

fn run_monty_with_stdin(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_monty"))
        .args(args)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("monty CLI should run");
    child
        .stdin
        .take()
        .expect("stdin should be piped")
        .write_all(stdin)
        .expect("stdin should be written");
    child.wait_with_output().expect("monty CLI should finish")
}

fn script_stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(|line| match line.split_once(" ❯ ") {
            Some((elapsed, message)) if elapsed.starts_with(|c: char| c.is_ascii_digit()) => {
                format!("<elapsed> ❯ {message}")
            }
            _ => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn dash_runs_the_program_from_stdin() {
    let output = run_monty_with_stdin(&["-"], b"x = 'hello'\nprint(x, 'world')");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "CLI should succeed, stderr: {stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello world\n");
}

#[test]
fn dash_runs_empty_stdin() {
    let output = run_monty_with_stdin(&["-"], b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "CLI should succeed, stderr: {stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
}

#[test]
fn dash_rejects_non_utf8_stdin() {
    let output = run_monty_with_stdin(&["-"], b"\xff");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_snapshot!(script_stderr(&output));
}

#[test]
fn dash_conflicts_with_command() {
    let output = run_monty_with_stdin(&["-c", "print('unexpected')", "-"], b"");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_snapshot!(script_stderr(&output));
}

#[test]
fn dash_sets_script_metadata() {
    let output = run_monty_with_stdin(&["-"], b"import sys\nprint(sys.argv, __file__)\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "CLI should succeed, stderr: {stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "['<stdin>'] /<stdin>\n");
}

#[test]
fn interactive_dash_runs_each_snippet_in_the_same_repl() {
    let output = run_monty_with_stdin(&["-i", "-"], b"x = 40\nx + 1\nx + 2\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "CLI should succeed, stderr: {stderr}");
    assert_snapshot!(String::from_utf8_lossy(&output.stdout));
}

#[test]
fn interactive_dash_preserves_whitespace_inside_strings() {
    let output = run_monty_with_stdin(&["-i", "-"], b"s = '''a  \n   \nb'''\nprint(repr(s))\n");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "'a  \\n   \\nb'\n");
}

#[test]
fn interactive_dash_waits_for_open_constructs_inside_a_block() {
    let source = b"if True:\n    s = '''a\n\nb'''\n    pair = (1,\n\n2)\n   \n    print(repr(s), pair)\n\n";
    let output = run_monty_with_stdin(&["-i", "-"], source);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "'a\\n\\nb' (1, 2)\n");
}

#[test]
fn interactive_dash_rejects_a_second_statement_before_the_blank_line() {
    let source = b"if True:\n    print('first')\nprint('second')\nprint('after')\n";
    let output = run_monty_with_stdin(&["-i", "-"], source);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "after\n");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let (_, diagnostic) = stderr.split_once('\n').unwrap();
    assert_snapshot!(diagnostic);
}

#[test]
fn interactive_dash_continues_quoted_and_formatted_strings() {
    let source = b"s = 'abc\\\ndef'\nf = f'{(\n3\n)}'\nprint(s, f)\n";
    let output = run_monty_with_stdin(&["-i", "-"], source);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "abcdef 3\n");
}

#[test]
fn interactive_dash_rejects_a_decorator_at_a_blank_line() {
    let source = b"def tag(f):\n    print('decorated')\n    return f\n\n@tag\n\ndef f():\n    print('ran')\n\nf()\n";
    let output = run_monty_with_stdin(&["-i", "-"], source);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ran\n");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let (_, diagnostic) = stderr.split_once('\n').unwrap();
    assert_snapshot!(diagnostic);
}

#[test]
fn interactive_dash_allows_whitespace_between_a_decorator_and_definition() {
    let source = b"def tag(f):\n    print('decorated')\n    return f\n\n@tag\n  \ndef f():\n    pass\n\n";
    let output = run_monty_with_stdin(&["-i", "-"], source);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "decorated\n");
}

#[test]
fn interactive_dash_reports_missing_suites_and_clauses() {
    let source = b"if True:\nprint(7)\ntry:\n    print('body')\nprint(8)\nif True:\n    @staticmethod\n\nprint('after')\nif True:\n";
    let output = run_monty_with_stdin(&["-i", "-"], source);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "after\n");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let (_, diagnostic) = stderr.split_once('\n').unwrap();
    assert_snapshot!(diagnostic);
}

#[test]
fn interactive_dash_keeps_control_characters_in_piped_source() {
    let source = b"print(repr('a\x08b'), repr('c\x7fd'))\r\nprint('done')";
    let output = run_monty_with_stdin(&["-i", "-"], source);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "'a\\x08b' 'c\\x7fd'\ndone\n");
}

#[test]
fn interactive_dash_executes_final_block_at_eof() {
    let output = run_monty_with_stdin(&["-i", "-"], b"if True:\n    print(7)\n");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "7\n");
}

#[test]
fn interactive_dash_reports_incomplete_expression_at_eof() {
    let output = run_monty_with_stdin(&["-i", "-"], b"x = '''abc\n");
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr should be UTF-8");
    let (_, diagnostic) = stderr.split_once('\n').expect("REPL banner should end in a newline");
    assert_snapshot!(diagnostic);
}

#[test]
fn dash_reports_errors_against_stdin() {
    let output = run_monty_with_stdin(&["-"], b"1 / 0\n");
    assert_eq!(output.status.code(), Some(1));
    assert_snapshot!(script_stderr(&output));
}

#[test]
fn dash_keeps_cli_options() {
    let code = b"def f(n):\n    if n:\n        f(n - 1)\nf(20)\n";
    let default = run_monty_with_stdin(&["-"], code);
    let stderr = String::from_utf8_lossy(&default.stderr);
    assert!(default.status.success(), "CLI should succeed, stderr: {stderr}");

    let limited = run_monty_with_stdin(&["--max-recursion-depth", "10", "-"], code);
    assert_eq!(limited.status.code(), Some(1));
    assert_snapshot!(script_stderr(&limited));
}

#[test]
fn dash_type_checks_against_stdin() {
    let output = run_monty_with_stdin(&["-t", "-"], b"x: int = 'a'\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "CLI should succeed, stderr: {stderr}");
    assert_snapshot!(script_stderr(&output));
}
