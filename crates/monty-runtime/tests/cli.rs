#![cfg(feature = "standalone")]

use std::{
    env,
    io::Write,
    process::{Command, Output, Stdio},
};

use insta::assert_snapshot;

fn run_monty_with_stdin(args: &[&str], stdin: &[u8]) -> Output {
    run_with_stdin(Command::new(env!("CARGO_BIN_EXE_monty")).args(args), stdin)
}

fn run_with_stdin(command: &mut Command, stdin: &[u8]) -> Output {
    let mut child = command
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("interpreter should run");
    child
        .stdin
        .take()
        .expect("stdin should be piped")
        .write_all(stdin)
        .expect("stdin should be written");
    child.wait_with_output().expect("interpreter should finish")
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

/// Setting MONTY_TEST_CPYTHON to a Python 3.14 executable checks the same transcripts
/// against the reference interpreter. Fixed expectations also run on Rust-only builders.
fn assert_interactive_session(source: &[u8], stdout: &str, errors: &[&str], status: i32) {
    let check = |output: Output| {
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(status), "{stderr}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), stdout, "{stderr}");
        // CPython writes prompts to stderr when -i reads a pipe. Compare the
        // exception classes without tying the cases to a prompt or traceback style.
        let classes: Vec<_> = stderr
            .lines()
            .filter_map(|line| {
                let line = line.trim_start_matches(">>> ").trim_start_matches("... ");
                let line = line.strip_prefix("error: ").unwrap_or(line);
                let name = line.split(':').next()?;
                name.ends_with("Error").then_some(name)
            })
            .collect();
        assert_eq!(classes, errors, "{stderr}");
    };
    if let Some(python) = env::var_os("MONTY_TEST_CPYTHON") {
        check(run_with_stdin(Command::new(python).args(["-q", "-i", "-"]), source));
    }
    check(run_monty_with_stdin(&["-i", "-"], source));
}

#[test]
fn interactive_dash_recovers_after_a_continued_string() {
    for prefix in ["", "r", "f"] {
        let source = format!("s = {prefix}'abc\\\n\nprint(7)\nprint(8)\n");
        assert_interactive_session(source.as_bytes(), "7\n8\n", &["SyntaxError"], 0);
    }
}

#[test]
fn interactive_dash_distinguishes_unfinished_arguments_from_invalid_expressions() {
    assert_interactive_session(
        b"d = dict(a=1, b # default follows\n=2)\nprint(d['b'])\n",
        "2\n",
        &[],
        0,
    );
    assert_interactive_session(
        b"def f(a=1, b: int\n=2):\n    return a+b\n\nprint(f())\n",
        "3\n",
        &[],
        0,
    );
    assert_interactive_session(b"x = (1 + *\nprint(7)\n", "7\n", &["SyntaxError"], 0);
    assert_interactive_session(b"x = (*[1]\n,)\nprint(x)\n", "(1,)\n", &[], 0);
    assert_interactive_session(b"x = (*([1]+\n[2]),)\nprint(x)\n", "(1, 2)\n", &[], 0);
    assert_interactive_session(b"x = (*\n(1,),)\nprint(x)\n", "(1,)\n", &[], 0);
    assert_interactive_session(b"x = dict(a=1, b,\nprint(8)\n", "8\n", &["SyntaxError"], 0);
}

#[test]
fn interactive_dash_recovers_after_invalid_utf8() {
    assert_interactive_session(
        b"print(1)\nif True:\n    print(0)\n    #\xff\nprint(2)\n",
        "1\n2\n",
        &["SyntaxError"],
        0,
    );
}

#[test]
fn interactive_dash_accepts_one_logical_line_of_simple_statements() {
    assert_interactive_session(b"s = \"\"\"a\rb\"\"\"\nprint(repr(s))\n", "'a\\nb'\n", &[], 0);
    assert_interactive_session(
        b"print(0)\rprint(1)\nprint(2); print(3)\n",
        "2\n3\n",
        &["SyntaxError"],
        0,
    );
}

#[test]
fn interactive_dash_uses_python_whitespace_at_the_prompt() {
    assert_interactive_session(b"if True:\n    print(1)\n \x0c\nprint(2)\n", "1\n2\n", &[], 0);
    assert_interactive_session(b"if True:\n\x0c\nprint(1)\n", "1\n", &["IndentationError"], 0);
    assert_interactive_session("\u{a0}\nprint(1)\n".as_bytes(), "1\n", &["SyntaxError"], 0);
}

#[test]
fn interactive_dash_rejects_a_bom_at_the_primary_prompt() {
    assert_interactive_session(
        "print(1)\n\u{feff}print(0)\nprint(2)\n".as_bytes(),
        "1\n2\n",
        &["SyntaxError"],
        0,
    );
    assert_interactive_session(
        "s = \"\"\"a\n\u{feff}b\"\"\"\nprint(s)\n".as_bytes(),
        "a\n\u{feff}b\n",
        &[],
        0,
    );
}

#[test]
fn interactive_dash_reports_indentation_and_tab_errors() {
    assert_interactive_session(b"if True:\n\tprint((1 +\n  2))\n\tprint(4)\n\n", "3\n4\n", &[], 0);
    assert_interactive_session(b"    pass\nprint(1)\n", "1\n", &["IndentationError"], 0);
    assert_interactive_session(
        b"if True:\n    pass\n  pass\nprint(2)\n",
        "2\n",
        &["IndentationError"],
        0,
    );
    assert_interactive_session(b"if True:\n    pass\n\tpass\nprint(3)\n", "3\n", &["TabError"], 0);
    assert_interactive_session(b"if True:\n\tpass\n        pass\nprint(4)\n", "4\n", &["TabError"], 0);
}

#[test]
fn interactive_dash_dedents_using_the_column_after_the_last_form_feed() {
    assert_interactive_session(b"if True:\n\tif True:\n\t\tpass\n\t\x0c\tprint(1)\n\n", "1\n", &[], 0);
    assert_interactive_session(b"if True:\n\tpass\n  pass\nprint(2)\n", "2\n", &["IndentationError"], 0);
}

#[test]
fn interactive_dash_exits_on_an_uncaught_system_exit() {
    assert_interactive_session(b"raise SystemExit\nprint(0)\n", "", &[], 0);
    assert_interactive_session(b"raise SystemExit('bye')\nprint(0)\n", "", &[], 1);
    assert_interactive_session(
        b"try:\n    raise SystemExit('caught')\nexcept SystemExit:\n    print(1)\n\nprint(2)\n",
        "1\n2\n",
        &[],
        0,
    );
    // With -i an exception from the startup program is printed before the prompt opens.
    let startup = run_monty_with_stdin(&["-i", "-c", "raise SystemExit('startup')"], b"print(7)\n");
    assert!(startup.status.success());
    assert_eq!(startup.stdout, b"7\n");

    // A total sleep budget makes sleep(0) suspend to the host. SystemExit then
    // comes from resuming the feed, after the initial call to feed_start succeeded.
    for args in [&["-i", "-"][..], &["--max-total-sleep", "0", "-i", "-"]] {
        let output = run_monty_with_stdin(args, b"import time\ntime.sleep(0); raise SystemExit('bye')\nprint(0)\n");
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stdout, b"");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.split_once('\n').unwrap().1, "bye\n");
    }
}

/// POSIX wait status exposes the low byte. Windows preserves the signed 32-bit code.
#[test]
fn scripts_use_cpython_system_exit_status_and_stderr() {
    for (argument, status, message) in [
        ("", 0, ""),
        ("None", 0, ""),
        ("False", 0, ""),
        ("True", 1, ""),
        ("7", 7, ""),
        ("-2", -2, ""),
        ("260", 260, ""),
        ("2**63", -1, ""),
        ("10**5000", -1, ""),
        ("'7'", 1, "7\n"),
        ("''", 1, "\n"),
        ("1, 'two'", 1, "(1, 'two')\n"),
    ] {
        let source = format!("raise SystemExit({argument})\n");
        let status = if cfg!(windows) { status } else { status & 255 };
        let check = |out: Output| {
            assert_eq!(out.status.code(), Some(status), "{source}: {:?}", out.stderr);
            assert!(out.stdout.is_empty(), "{source}");
            assert_eq!(
                String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n"),
                message,
                "{source}"
            );
        };
        if let Some(python) = env::var_os("MONTY_TEST_CPYTHON") {
            check(run_with_stdin(Command::new(python).arg("-"), source.as_bytes()));
        }
        check(run_monty_with_stdin(&["-"], source.as_bytes()));
    }
}

#[test]
fn system_exit_after_host_call_and_during_interactive_input() {
    let source = "import time; time.sleep(0); raise SystemExit(13)";
    for args in [&["-c", source][..], &["--max-total-sleep", "0", "-c", source]] {
        let out = run_monty_with_stdin(args, b"");
        assert_eq!(out.status.code(), Some(13));
        assert_eq!(out.stderr, b"");
    }
    assert_interactive_session(b"raise SystemExit(13)\nprint(0)\n", "", &[], 13);
}

#[test]
fn a_host_callback_can_supply_the_exit_code() {
    let source = "raise SystemExit(add_ints(2, 5))";
    let result = run_monty_with_stdin(&["--max-total-sleep", "0", "-c", source], b"");
    assert_eq!(result.status.code(), Some(7));
    assert_eq!(result.stderr, b"");

    // If the host aborts before the argument returns, the CLI reports the
    // suspension failure. The SystemExit constructor has not run yet.
    let result = run_monty_with_stdin(&["--max-suspensions", "0", "--max-total-sleep", "0", "-c", source], b"");
    assert_eq!(result.status.code(), Some(1));
    assert!(script_stderr(&result).contains("suspension limit 0 exceeded"));
}

#[test]
fn system_exit_with_failing_str_still_ends_the_process() {
    let check = |out: Output| {
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n"), "\n");
    };
    for raised in ["ValueError('bad')", "SystemExit(3)"] {
        let source =
            format!("class Message:\n    def __str__(self):\n        raise {raised}\nraise SystemExit(Message())\n");
        if let Some(python) = env::var_os("MONTY_TEST_CPYTHON") {
            check(run_with_stdin(Command::new(python).arg("-"), source.as_bytes()));
        }
        check(run_monty_with_stdin(&["-"], source.as_bytes()));
    }
}

#[test]
fn exit_message_formatting_respects_the_memory_limit() {
    let source = b"class Message:\n    def __str__(self):\n        return 'x' * (4 * 1024 * 1024)\nraise SystemExit(Message())\n";
    let out = run_monty_with_stdin(&["--max-memory", "1048576", "-"], source);
    let diagnostic = script_stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{diagnostic}");
    assert!(diagnostic.contains("in __str__"), "{diagnostic}");
    assert!(
        diagnostic.contains("MemoryError: memory limit exceeded"),
        "{diagnostic}"
    );
}

#[test]
fn repl_preserves_bindings_when_an_exit_argument_fails() {
    for (argument, extra, error) in [
        ("missing", &[][..], "NameError"),
        (
            "time.sleep(0)",
            &["--max-suspensions", "0"][..],
            "suspension limit 0 exceeded",
        ),
    ] {
        let mut args = vec!["--max-total-sleep", "0", "-i", "-"];
        args.extend_from_slice(extra);
        let source = format!("import time\ncode = 17\nraise SystemExit({argument})\nraise SystemExit(code)\n");
        let out = run_monty_with_stdin(&args, source.as_bytes());
        let diagnostic = script_stderr(&out);
        assert_eq!(out.status.code(), Some(17), "{diagnostic}");
        assert!(diagnostic.contains(error), "{diagnostic}");
    }
}

#[test]
fn interactive_startup_bindings_survive_blank_lines_until_exit() {
    let out = run_monty_with_stdin(&["-i", "-c", "value = 42"], b" \t\nprint(value)\nexit \t\nprint(0)\n");
    assert!(out.status.success(), "{}", script_stderr(&out));
    assert_eq!(out.stdout, b"42\n");
}

#[test]
fn stdin_nesting_error_stops_scripts_and_leaves_the_repl_usable() {
    let source = format!("x = 1{}\nprint(7)\n", " + 1".repeat(1500));
    for args in [&["-"][..], &["--type-check", "-"], &["-i", "-"]] {
        let out = run_monty_with_stdin(args, source.as_bytes());
        let diagnostic = script_stderr(&out);
        assert!(
            diagnostic.contains("SyntaxError: Source is too deeply nested"),
            "{diagnostic}"
        );
        if args.contains(&"-i") {
            assert!(out.status.success(), "{diagnostic}");
            assert_eq!(out.stdout, b"7\n");
        } else {
            assert_eq!(out.status.code(), Some(1), "{diagnostic}");
            assert_eq!(out.stdout, b"");
        }
    }
}

#[test]
fn invalid_options_report_an_error_before_running_stdin() {
    for (flag, value) in [
        ("--max-total-sleep", "NaN"),
        ("--max-sleep", "NaN"),
        ("--cwd", "relative"),
    ] {
        let out = run_monty_with_stdin(&[flag, value, "-"], b"raise SystemExit(17)\n");
        let diagnostic = script_stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{diagnostic}");
        assert!(diagnostic.contains(flag), "{diagnostic}");
    }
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
