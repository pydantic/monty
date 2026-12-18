use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    process::{Command, ExitCode},
    slice,
};

use monty_refcount_lint::{Finding, Mir, ScanMode, report_findings, scan, scan_checked};
use tempfile::tempdir;

const OWNER: &str = "fn owner(_1: Value) -> () {
    bb0: {
        drop(_1) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}
";

fn finding(operation: &str) -> Finding {
    Finding {
        line: 3,
        function: "owner".to_owned(),
        block: "bb0".to_owned(),
        operation: operation.to_owned(),
        place: "_1".to_owned(),
        ty: "Value".to_owned(),
        unknown_type: None,
        snapshot: false,
        detached: false,
    }
}

fn annotated(path: &Path, line: usize) -> String {
    OWNER.replace(
        "unwind continue];",
        &format!("unwind continue]; // scope 0 at {}:{line}:5: {line}:16", path.display()),
    )
}

fn report(text: &str, findings: &[Finding], root: &Path) -> (String, ExitCode) {
    let mir = Mir::parse(text).unwrap();
    let mut out = Vec::new();
    let result = report_findings(&mir, findings, &[], Path::new("input.mir"), root, &mut out, false);
    (String::from_utf8(out).unwrap(), result.unwrap())
}

#[test]
fn macro_spanned_closure_parameter_drop_uses_the_parameter_span() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    let closure = "    let _ = |_: Value| format!(\"{name}\");\n";
    fs::write(&source, format!("\n{closure}")).unwrap();
    let text = format!(
        "fn owner::{{closure#0}}(_1: {{closure@{0}:2:13: 2:23}}, _2: Value) -> String {{
    bb0: {{
        drop(_2) -> [return: bb1, unwind continue]; // scope 0 at /rustc/hash/library/alloc/src/macros.rs:117:10: 117:11
    }}
    bb1: {{
        return;
    }}
}}",
        source.display()
    );
    let drop_parameter = Finding {
        place: "_2".into(),
        ..finding("drop")
    };
    let (output, status) = report(&text, slice::from_ref(&drop_parameter), root.path());
    assert_eq!(status, ExitCode::FAILURE);
    assert_eq!(
        output.lines().nth(1).unwrap(),
        format!("  --> {}:2:13", source.display())
    );
    assert_eq!(output.lines().last(), Some("1 error; 0 ignored; 0 allowed"));

    fs::write(
        &source,
        format!("    // drop-lint: ignore drop Value -- audited\n{closure}"),
    )
    .unwrap();
    assert_eq!(report(&text, &[drop_parameter], root.path()).1, ExitCode::SUCCESS);

    let text = text
        .replace("    bb0:", "    let _3: Value;\n    bb0:")
        .replace("drop(_2)", "drop(_3)");
    let drop_temporary = Finding {
        line: 4,
        place: "_3".into(),
        ..finding("drop")
    };
    let (output, status) = report(&text, &[drop_temporary], root.path());
    assert_eq!(status, ExitCode::from(2));
    assert_eq!(
        output.lines().nth(1),
        Some("  --> /rustc/hash/library/alloc/src/macros.rs:117:10")
    );
    assert_eq!(output.lines().last(), Some("2 errors; 0 ignored; 0 allowed"));
}

#[test]
fn plain_audits_require_an_exact_unknown_type_and_a_reason() {
    let text = OWNER.replace("Value", "pkg::Value")
        + "fn pkg::Value::drop_with(_1: pkg::Value) -> () {\n    bb0: {\n        return;\n    }\n}\n";
    let mir = Mir::parse(&text).unwrap();
    let policy = "[plain]\n'Value' = 'short'\n'pkg::Value' = 'conflict'\n'pkg::*' = 'wildcard'\n'pkg::E<T>' = 'generic'\n'pkg::Unused' = 'not present'\n'pkg::Blank' = ' '\n";
    let (found, errors) = scan_checked(&mir, policy, ScanMode::WholeCrate, false).unwrap();
    assert!(found.iter().any(|f| f.function == "owner" && f.operation == "drop"));
    assert_eq!(
        errors,
        [
            "plain: `Value` must be an exact qualified, non-generic type path",
            "plain: `pkg::*` must be an exact qualified, non-generic type path",
            "plain: `pkg::Blank` requires an audit reason",
            "plain: `pkg::E<T>` must be an exact qualified, non-generic type path",
            "plain: `pkg::Value` conflicts with a known owner or guard",
            "unmatched refcount policy entry: plain: pkg::Unused",
        ]
    );
    let mut out = Vec::new();
    let dir = tempdir().unwrap();
    assert_eq!(
        report_findings(
            &mir,
            &found,
            &errors,
            Path::new("input.mir"),
            dir.path(),
            &mut out,
            false
        )
        .unwrap(),
        ExitCode::from(2)
    );
}

#[test]
fn cli_always_applies_annotations_and_reports_its_verdict_on_stdout() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("crates/monty/src");
    fs::create_dir_all(&root).unwrap();
    let source = root.join("example.rs");
    let text = annotated(Path::new("crates/monty/src/example.rs"), 2)
        + "fn Value::drop_with(_1: Value) -> () {\n    bb0: {\n        return;\n    }\n}\n";
    fs::write(dir.path().join("input.mir"), text).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_monty-refcount-lint"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };

    fs::write(&source, "fn owner(value: Value) {\n    drop(value);\n}\n").unwrap();
    let output = run(&["input.mir"]);
    // This fixture contains no uses of the embedded production contracts.
    assert_eq!(output.status.code(), Some(2));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("error[refcount]: `_1` (`Value`) may be dropped without `drop_with`\n  --> crates/monty/src/example.rs:2:5\n  |\n2 |     drop(value);\n  |     ^^^^^^^^^^^\nif audited, add above the source line and supply a reason:\n// drop-lint: ignore drop Value --\n\n"));
    assert!(stdout.contains("unmatched refcount policy entry: calls:"));

    fs::write(
        &source,
        "// drop-lint: ignore drop Value -- audited\n    drop(value);\n",
    )
    .unwrap();
    let output = run(&["input.mir"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .ends_with("; 1 ignored; 0 allowed\n")
    );
    let annotation = "// drop-lint: ignore drop Other -- audited";
    fs::write(&source, format!("    {annotation}\n    drop(value);\n")).unwrap();
    let output = run(&["input.mir"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stderr, b"");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("error[refcount]: stale ignore: no finding matched (drop Other)"));
    let underline = "^".repeat(annotation.len());
    assert!(
        stdout.contains(&format!(":1:5\n  |\n1 |     {annotation}\n  |     {underline}\n")),
        "{stdout}"
    );
    assert_eq!(run(&["input.mir", "--include-unwind"]).status.code(), Some(2));
    assert!(run(&["--help"]).status.success());
}

#[test]
fn color_highlights_only_the_success_line() {
    let root = tempdir().unwrap();
    let mir = Mir::parse(OWNER).unwrap();
    let mut out = Vec::new();
    assert_eq!(
        report_findings(&mir, &[], &[], Path::new("input.mir"), root.path(), &mut out, true).unwrap(),
        ExitCode::SUCCESS
    );
    assert_eq!(out, b"\x1b[1;32mLint OK\x1b[0m\n0 errors; 0 ignored; 0 allowed\n");
}

#[test]
fn allowances_and_ignores_match_only_their_operation_line_and_type() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(&source, "// drop-lint: allow Option::filter Value -- audited\n// drop-lint: ignore drop Value   — audited\n    discard(value);\n").unwrap();
    let text = annotated(&source, 3);
    let findings = [
        finding("Option::filter"),
        Finding {
            function: "renamed".into(),
            block: "bb3".into(),
            place: "_7".into(),
            ..finding("drop")
        },
    ];
    assert_eq!(
        report(&text, &findings, root.path()),
        ("Lint OK\n0 errors; 1 ignored; 1 allowed\n".into(), ExitCode::SUCCESS)
    );
    for (text, wrong) in [
        (annotated(&source, 4), finding("drop")),
        (OWNER.into(), finding("drop")),
        (text.clone(), finding("std::mem::drop")),
        (
            text,
            Finding {
                ty: "Other".into(),
                ..finding("Option::filter")
            },
        ),
    ] {
        let (output, result) = report(&text, &[wrong], root.path());
        assert!(output.ends_with("3 errors; 0 ignored; 0 allowed\n"));
        assert_eq!(result, ExitCode::from(2));
        assert!(output.contains("stale ignore: no finding matched"));
    }
}

#[test]
fn drop_diagnostics_use_only_unambiguous_debug_names_in_the_same_body() {
    let root = tempdir().unwrap();
    let make = |debug: &str, name: &str| {
        OWNER
            .replace("fn owner", &format!("fn {name}"))
            .replace("    bb0:", &format!("{debug}\n    bb0:"))
    };
    let named = make("    debug owner => _1;", "first");
    let ambiguous = make("    debug left => _1;\n    debug right => _1;", "second");
    let mut second = finding("drop");
    second.line = named.lines().count() + 5;
    let first = Finding {
        line: 4,
        ..finding("drop")
    };
    let (out, _) = report(&(named + &ambiguous), &[first, second], root.path());
    assert!(out.contains("`owner` (`Value`) may be dropped"));
    assert!(out.contains("`_1` (`Value`) may be dropped"));
}

#[test]
fn multiline_reasons_must_be_nonempty_and_adjacent_to_the_site() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    for reason in [" audited here\n// and here", "\n// audited here\n// and here"] {
        fs::write(
            &source,
            format!("// drop-lint: ignore drop Value --{reason}\ndrop(value);\n"),
        )
        .unwrap();
        let text = annotated(&source, reason.lines().count() + 1);
        assert_eq!(report(&text, &[finding("drop")], root.path()).1, ExitCode::SUCCESS);
    }
    fs::write(
        &source,
        "// drop-lint: ignore drop Value -- audited\n// continuation\n\ndrop(value);\n",
    )
    .unwrap();
    assert_eq!(
        report(&annotated(&source, 4), &[finding("drop")], root.path()).1,
        ExitCode::from(2)
    );
    fs::write(&source, "// drop-lint: ignore drop Value --\ndrop(value);\n").unwrap();
    let (output, result) = report(OWNER, &[], root.path());
    assert_eq!(result, ExitCode::from(2));
    assert!(output.contains("error[refcount]: missing drop-lint ignore reason"));
    assert!(output.ends_with("1 error; 0 ignored; 0 allowed\n"));
}

#[test]
fn count_mismatches_suppress_nothing() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    let text = annotated(&source, 2);
    for (selector, op, expected) in [
        ("ignore drop", "drop", 1),
        ("ignore 2 drop", "drop", 2),
        ("allow Option::filter", "Option::filter", 1),
    ] {
        fs::write(
            &source,
            format!("// drop-lint: {selector} Value -- audited\n    discard(value);\n"),
        )
        .unwrap();
        for count in 0..=3 {
            let findings: Vec<_> = (0..count).map(|_| finding(op)).collect();
            let (output, result) = report(&text, &findings, root.path());
            if count == expected {
                assert_eq!(result, ExitCode::SUCCESS);
            } else {
                assert!(!output.contains("Lint OK"));
                let errors = count + 1;
                assert_eq!(output.matches("error[refcount]").count(), errors);
                let noun = if errors == 1 { "error" } else { "errors" };
                assert!(output.ends_with(&format!("{errors} {noun}; 0 ignored; 0 allowed\n")));
                assert_eq!(result, ExitCode::from(2));
            }
        }
    }
}

#[test]
fn malformed_annotations_do_not_hide_findings_and_hints_round_trip() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(
        root.path().join("another.rs"),
        "// drop-lint: ignore transfer -- missing type\nother();\n",
    )
    .unwrap();
    fs::write(&source, "// drop-lint: ignore drop Value -- audited\n// drop-lint: ignore call -- missing type\n// drop-lint: allow Option::map_or Value --\n    discard(value);\n").unwrap();
    let ty = "std::vec::Vec<value::Value>";
    let call = || Finding {
        ty: ty.into(),
        ..finding("unmodeled call append")
    };
    let findings = [call(), call(), finding("drop"), finding("Option::map_or")];
    let (output, result) = report(&annotated(&source, 4), &findings, root.path());
    assert_eq!(result, ExitCode::from(2));
    for location in ["another.rs:1:", "owner.rs:2:", "owner.rs:3:"] {
        assert!(output.contains(location), "{output}");
    }
    assert!(output.ends_with("6 errors; 1 ignored; 0 allowed\n"));
    let hints: BTreeSet<_> = output
        .lines()
        .filter(|line| line.starts_with("// drop-lint:"))
        .collect();
    assert_eq!(
        hints,
        [
            "// drop-lint: ignore 2 call std::vec::Vec<value::Value> --",
            "// drop-lint: allow Option::map_or Value --"
        ]
        .into()
    );
    fs::remove_file(root.path().join("another.rs")).unwrap();
    let mut fixed = String::from("// drop-lint: ignore drop Value -- audited\n");
    for hint in hints {
        fixed.push_str(hint);
        fixed.push_str(" audited\n");
    }
    fixed.push_str("    discard(value);\n");
    fs::write(&source, fixed).unwrap();
    assert_eq!(
        report(&annotated(&source, 4), &findings, root.path()),
        ("Lint OK\n0 errors; 3 ignored; 1 allowed\n".into(), ExitCode::SUCCESS)
    );
}

#[test]
fn rejects_invalid_selectors_duplicates_and_legacy_policy_keys() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    for selector in [
        "allow drop",
        "allow 2 Option::filter",
        "ignore Option::filter",
        "ignore 0 drop",
    ] {
        fs::write(
            &source,
            format!("// drop-lint: {selector} Value -- audited\ndiscard(value);\n"),
        )
        .unwrap();
        assert_eq!(report(OWNER, &[], root.path()).1, ExitCode::from(2));
    }
    let annotation = "// drop-lint: ignore drop Value -- audited\n";
    fs::write(&source, format!("{annotation}{annotation}drop(value);\n")).unwrap();
    let (output, status) = report(OWNER, &[], root.path());
    assert_eq!(status, ExitCode::from(2));
    assert!(output.contains("error[refcount]: duplicate drop-lint annotation for drop Value"));
    let mir = Mir::parse(OWNER).unwrap();
    for key in ["finding_ignores", "discard_exceptions"] {
        assert!(
            scan(&mir, &format!("[[{key}]]"), ScanMode::WholeCrate, false)
                .unwrap_err()
                .contains("unknown field")
        );
    }
}

#[test]
fn explicit_discard_cannot_be_ignored_or_detached() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(&source, "// drop-lint: ignore call Value -- audited\ndiscard(value);\n").unwrap();
    let findings = [
        Finding {
            detached: true,
            snapshot: true,
            ..finding("drop")
        },
        Finding {
            detached: true,
            snapshot: true,
            ..finding("std::mem::drop")
        },
    ];
    let (output, result) = report(&annotated(&source, 2), &findings, root.path());
    assert!(output.ends_with("2 errors; 0 ignored; 0 allowed\n"));
    assert_eq!(result, ExitCode::from(2));
    assert!(output.contains("stale ignore: no finding matched"));
}
