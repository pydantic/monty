use std::{fs, path::Path};

use monty_refcount_lint::{Finding, Mir, Reports, audit_findings, report_findings};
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

fn finding(line: usize, function: &str, operation: &str) -> Finding {
    Finding {
        line,
        function: function.to_owned(),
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

#[test]
fn reports_source_location_and_keeps_mir_coordinates_in_details() {
    let root = tempdir().unwrap();
    let source = root.path().join("example.rs");
    fs::write(&source, "fn owner(value: Value) {\n    drop(value);\n}\n").unwrap();
    let text = annotated(&source, 2);
    let mir = Mir::parse(&text).unwrap();
    let mut stdout = Vec::new();
    let mut details = Vec::new();
    assert!(
        report_findings(
            &mir,
            &[finding(3, "owner", "drop")],
            None,
            false,
            Reports {
                mir_path: Path::new("temporary.mir"),
                source_root: root.path(),
                function: None,
                color: true,
                color_policy_errors: false,
                stdout: &mut stdout,
                ignored: None,
                detached: None,
                details: Some(&mut details),
            }
        )
        .unwrap()
    );
    let output = str::from_utf8(&stdout).unwrap();
    assert!(output.starts_with("\x1b[1;31merror[refcount]\x1b[0m: `Value` may be dropped without `drop_with`"));
    assert!(output.contains(&format!("  \x1b[1;34m-->\x1b[0m {}:2:5", source.display())));
    assert!(output.contains("2 |     drop(value);\n  |     \x1b[1;31m^^^^^^^^^^^\x1b[0m"));
    let details = str::from_utf8(&details).unwrap();
    assert!(details.contains("bb0; MIR line 3"));
    assert!(!details.contains('\x1b'));
}

#[test]
fn source_ignore_survives_mir_changes_but_requires_the_same_source_line_operation_and_type() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(&source, "// drop-lint: ignore drop Value — audited\ndrop(value);\n").unwrap();
    let text = annotated(&source, 2);
    let changed = text.replace("drop(_1)", "drop(_7)").replace("bb0", "bb3");
    let mut candidate = finding(3, "renamed_owner", "drop");
    candidate.block = "bb3".to_owned();
    candidate.place = "_7".to_owned();
    let mir = Mir::parse(&changed).unwrap();
    let audit = audit_findings(&mir, &[candidate], "", root.path()).unwrap();
    assert_eq!(audit.entries[0].ignore_reason.as_deref(), Some("audited"));
    assert!(audit.validation_error.is_none());

    let mut wrong_type = finding(3, "owner", "drop");
    wrong_type.ty = "Other".to_owned();
    for (text, candidate) in [
        (text.clone(), wrong_type),
        (text, finding(3, "owner", "unmodeled call consume")),
        (annotated(&source, 3), finding(3, "owner", "drop")),
        (OWNER.to_owned(), finding(3, "owner", "drop")),
    ] {
        let audit = audit_findings(&Mir::parse(&text).unwrap(), &[candidate], "", root.path()).unwrap();
        assert!(audit.entries[0].ignore_reason.is_none());
        let error = audit.validation_error.unwrap().to_string();
        let diagnostic = format!(
            "  stale ignore: no finding matched: {}:1 (drop Value)",
            source.display()
        );
        assert_eq!(error.lines().nth(1), Some(diagnostic.as_str()));
    }
}

#[test]
fn source_ignore_reason_can_span_multiple_comment_lines() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    for reason in [" audited here\n// and here", "\n// audited here\n// and here"] {
        fs::write(
            &source,
            format!("// drop-lint: ignore drop Value --{reason}\ndrop(value);\n"),
        )
        .unwrap();
        let text = annotated(&source, reason.lines().count() + 1);
        let mir = Mir::parse(&text).unwrap();
        let audit = audit_findings(&mir, &[finding(3, "owner", "drop")], "", root.path()).unwrap();
        assert_eq!(audit.entries[0].ignore_reason.as_deref(), Some("audited here and here"));
        assert!(audit.validation_error.is_none());
    }
    let text = annotated(&source, 4);
    let mir = Mir::parse(&text).unwrap();
    fs::write(
        &source,
        "// drop-lint: ignore drop Value -- audited\n// continuation\n\ndrop(value);\n",
    )
    .unwrap();
    let audit = audit_findings(&mir, &[finding(3, "owner", "drop")], "", root.path()).unwrap();
    assert!(audit.entries[0].ignore_reason.is_none());
    assert!(audit.validation_error.is_some());

    fs::write(&source, "// drop-lint: ignore drop Value --\ndrop(value);\n").unwrap();
    let error = audit_findings(&mir, &[], "", root.path()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("{}:1: missing drop-lint ignore reason", source.display())
    );
}

#[test]
fn ambiguous_source_ignore_suppresses_neither_finding() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(&source, "// drop-lint: ignore drop Value — audited\ndrop(value);\n").unwrap();
    let text = annotated(&source, 2);
    let mir = Mir::parse(&text).unwrap();
    let findings = [finding(3, "owner", "drop"), finding(3, "other", "drop")];
    let audit = audit_findings(&mir, &findings, "", root.path()).unwrap();
    assert!(audit.entries.iter().all(|entry| entry.ignore_reason.is_none()));
    let error = audit.validation_error.unwrap().to_string();
    let diagnostic = format!(
        "  ambiguous ignore: 2 findings matched: {}:1 (drop Value)",
        source.display()
    );
    assert_eq!(error.lines().nth(1), Some(diagnostic.as_str()));
}

#[test]
fn counted_source_ignore_suppresses_only_an_exact_count() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(
        &source,
        "// drop-lint: ignore 2 drop Value -- TODO: audit ownership\ndrop(value);\n",
    )
    .unwrap();
    let text = annotated(&source, 2);
    let mir = Mir::parse(&text).unwrap();
    for count in 0..=3 {
        let findings: Vec<_> = (0..count).map(|_| finding(3, "owner", "drop")).collect();
        let audit = audit_findings(&mir, &findings, "", root.path()).unwrap();
        assert!(
            audit
                .entries
                .iter()
                .all(|entry| entry.ignore_reason.is_some() == (count == 2))
        );
        if count == 2 {
            assert!(audit.validation_error.is_none());
        } else {
            let error = audit.validation_error.unwrap().to_string();
            assert!(error.contains(&format!(
                "ignore expected 2 findings, matched {count}: {}:1",
                source.display()
            )));
        }
    }
    fs::write(
        &source,
        "// drop-lint: ignore 0 drop Value -- TODO: audit ownership\ndrop(value);\n",
    )
    .unwrap();
    assert!(audit_findings(&mir, &[], "", root.path()).is_err());
}

#[test]
fn rejects_duplicate_and_legacy_ignores() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    let mir = Mir::parse(OWNER).unwrap();
    let error = audit_findings(&mir, &[], "[[finding_ignores]]\nsite = 'owner'", root.path()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "TOML finding_ignores are no longer supported; audit findings in Rust source"
    );
    let annotation = "// drop-lint: ignore drop Value — audited\n";
    fs::write(&source, format!("{annotation}{annotation}drop(value);\n")).unwrap();
    let error = audit_findings(&mir, &[], "", root.path()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("{}:2: duplicate drop-lint annotation for drop Value", source.display())
    );
}

#[test]
fn allow_requires_one_discard_of_the_named_operation_and_type() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(
        &source,
        "// drop-lint: allow Option::filter Value -- audited\ndiscard(value);\n",
    )
    .unwrap();
    let text = annotated(&source, 2);
    let mir = Mir::parse(&text).unwrap();
    let discard = || finding(3, "owner", "Option::filter");
    let audit = audit_findings(&mir, &[discard(), finding(3, "owner", "drop")], "", root.path()).unwrap();
    assert!(audit.validation_error.is_none());
    assert_eq!(audit.entries[0].ignore_reason.as_deref(), Some("audited"));
    assert!(audit.entries[1].ignore_reason.is_none());

    for findings in [
        vec![],
        vec![discard(), discard()],
        vec![finding(3, "owner", "std::mem::drop")],
        vec![Finding {
            ty: "Other".into(),
            ..discard()
        }],
    ] {
        let audit = audit_findings(&mir, &findings, "", root.path()).unwrap();
        assert!(audit.validation_error.is_some());
        assert!(audit.entries.iter().all(|entry| entry.ignore_reason.is_none()));
    }
    for selector in [
        "allow drop Value",
        "allow 2 Option::filter Value",
        "ignore Option::filter Value",
    ] {
        fs::write(
            &source,
            format!("// drop-lint: {selector} -- audited\ndiscard(value);\n"),
        )
        .unwrap();
        assert!(audit_findings(&mir, &[discard()], "", root.path()).is_err());
    }
}

#[test]
fn proven_detachment_does_not_waive_explicit_discards() {
    let mir = Mir::parse(OWNER).unwrap();
    let root = tempdir().unwrap();
    let findings = [
        Finding {
            detached: true,
            ..finding(3, "owner", "drop")
        },
        Finding {
            detached: true,
            ..finding(3, "owner", "Option::filter")
        },
    ];
    let audit = audit_findings(&mir, &findings, "", root.path()).unwrap();
    let explicit = audit_findings(&mir, &findings[1..], "", root.path()).unwrap();
    assert_eq!(audit.entries, explicit.entries);
    assert_eq!(audit.entries.len(), 1);
    assert!(audit.entries[0].ignore_reason.is_none());
}

#[test]
fn explicit_discard_cannot_consume_a_source_ignore() {
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(&source, "// drop-lint: ignore call Value — audited\ndiscard(value);\n").unwrap();
    let text = annotated(&source, 2);
    let mir = Mir::parse(&text).unwrap();
    let audit = audit_findings(&mir, &[finding(3, "owner", "std::mem::drop")], "", root.path()).unwrap();
    assert!(audit.entries[0].ignore_reason.is_none());
    assert!(audit.validation_error.is_some());
}
