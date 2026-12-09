use std::{fs, path::Path, process::Command};

use monty_refcount_lint::{Finding, Mir, ScanMode, report_findings, scan};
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

fn report(text: &str, findings: &[Finding], root: &Path) -> (String, Result<bool, String>) {
    let mir = Mir::parse(text).unwrap();
    let mut out = Vec::new();
    let result = report_findings(&mir, findings, Path::new("input.mir"), root, &mut out, false);
    (String::from_utf8(out).unwrap(), result.map_err(|e| e.to_string()))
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
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "error[refcount]: `Value` may be dropped without `drop_with`\n  --> crates/monty/src/example.rs:2:5\n  |\n2 |     drop(value);\n  |     ^^^^^^^^^^^\n\n1 blocking; 0 ignored; 0 allowed\n"
    );

    fs::write(
        &source,
        "// drop-lint: ignore drop Value -- audited\n    drop(value);\n",
    )
    .unwrap();
    let output = run(&["input.mir"]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"0 blocking; 1 ignored; 0 allowed\n");
    fs::write(
        &source,
        "// drop-lint: ignore drop Other -- audited\n    drop(value);\n",
    )
    .unwrap();
    let output = run(&["input.mir"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("stale ignore: no finding matched")
    );
    assert_eq!(run(&["input.mir", "--include-unwind"]).status.code(), Some(2));
    assert!(run(&["--help"]).status.success());
}

#[test]
fn allowances_and_ignores_match_only_their_operation_line_and_type() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(&source, "// drop-lint: allow Option::filter Value -- audited\n// drop-lint: ignore drop Value — audited\n    discard(value);\n").unwrap();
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
        ("0 blocking; 1 ignored; 1 allowed\n".into(), Ok(false))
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
        assert!(output.ends_with("1 blocking; 0 ignored; 0 allowed\n"));
        assert!(result.unwrap_err().contains("stale ignore: no finding matched"));
    }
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
        assert_eq!(report(&text, &[finding("drop")], root.path()).1, Ok(false));
    }
    fs::write(
        &source,
        "// drop-lint: ignore drop Value -- audited\n// continuation\n\ndrop(value);\n",
    )
    .unwrap();
    assert!(
        report(&annotated(&source, 4), &[finding("drop")], root.path())
            .1
            .is_err()
    );
    fs::write(&source, "// drop-lint: ignore drop Value --\ndrop(value);\n").unwrap();
    assert_eq!(
        report(OWNER, &[], root.path()).1,
        Err(format!("{}:1: missing drop-lint ignore reason", source.display()))
    );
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
                assert_eq!(result, Ok(false));
            } else {
                assert_eq!(output.matches("error[refcount]").count(), count);
                assert!(output.ends_with(&format!("{count} blocking; 0 ignored; 0 allowed\n")));
                assert!(result.unwrap_err().contains(&format!("{}:1", source.display())));
            }
        }
    }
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
        assert!(report(OWNER, &[], root.path()).1.is_err());
    }
    let annotation = "// drop-lint: ignore drop Value -- audited\n";
    fs::write(&source, format!("{annotation}{annotation}drop(value);\n")).unwrap();
    assert_eq!(
        report(OWNER, &[], root.path()).1,
        Err(format!(
            "{}:2: duplicate drop-lint annotation for drop Value",
            source.display()
        ))
    );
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
    assert!(output.ends_with("1 blocking; 0 ignored; 0 allowed\n"));
    assert!(result.unwrap_err().contains("stale ignore: no finding matched"));
}
