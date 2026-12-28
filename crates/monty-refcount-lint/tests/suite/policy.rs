use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    process::{Command, ExitCode},
    slice,
};

use insta::assert_snapshot;
use monty_refcount_lint::{Finding, Mir, ScanMode, report_findings};

use crate::common::Fixture;

fn owner(annotation: &str) -> Fixture {
    Fixture::new(&format!(
        "pub struct Value(String);\npub fn owner(value: Value) {{\n    std::hint::black_box(&value);\n{annotation}}}\n"
    ))
}

fn finding(fixture: &Fixture, operation: &str) -> Finding {
    let mir = Mir::parse(&fixture.mir).unwrap();
    let line = mir
        .statements
        .iter()
        .find(|stmt| stmt.text.starts_with("drop(_1)"))
        .unwrap()
        .line;
    Finding {
        line,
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

#[test]
fn macro_spanned_closure_drop_points_to_its_parameter() {
    let mut fixture = owner("");
    let source = fixture.root.join("owner.rs");
    let closure = "    let _ = |_: Value| format!(\"{name}\");\n";
    fs::write(&source, format!("\n{closure}")).unwrap();
    let text = format!(
        "fn owner::{{closure#0}}(_1: {{closure@{}:2:13: 2:23}}, _2: Value) -> String {{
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
        line: 3,
        place: "_2".into(),
        ..finding(&fixture, "drop")
    };
    fixture.mir.clone_from(&text);
    let (report, code) = fixture.report(slice::from_ref(&drop_parameter), &[]);
    assert_eq!(code, ExitCode::FAILURE);
    assert_eq!(report.lines().nth(1), Some("  --> src/owner.rs:2:13"));
    assert_eq!(report.lines().last(), Some("1 error; 0 ignored; 0 allowed"));

    fs::write(
        &source,
        format!("    // drop-lint: ignore drop Value -- audited\n{closure}"),
    )
    .unwrap();
    assert_eq!(
        fixture.report(slice::from_ref(&drop_parameter), &[]).1,
        ExitCode::SUCCESS
    );

    fixture.mir = text
        .replace("    bb0:", "    let _3: Value;\n    bb0:")
        .replace("drop(_2)", "drop(_3)");
    let drop_temporary = Finding {
        line: 4,
        place: "_3".into(),
        ..drop_parameter
    };
    let (report, code) = fixture.report(&[drop_temporary], &[]);
    assert_eq!(code, ExitCode::from(2));
    assert_eq!(
        report.lines().nth(1),
        Some("  --> /rustc/hash/library/alloc/src/macros.rs:117:10")
    );
    assert_eq!(report.lines().last(), Some("2 errors; 0 ignored; 0 allowed"));
}

#[test]
fn validates_plain_contracts_and_reports_stale_entries() {
    let fixture = Fixture::new(
        r"
        pub mod pkg {
            pub struct Value(pub String);
            impl Value { pub fn drop_with(self) { drop(self.0); } }
        }
        pub fn owner(value: pkg::Value) {}
    ",
    );
    let policy = r"
[plain]
'Value' = 'short'
'pkg::Value' = 'conflict'
'pkg::*' = 'wildcard'
'pkg::E<T>' = 'generic'
'pkg::Unused' = 'not present'
'pkg::Blank' = ' '
";
    let (findings, errors) = fixture.scan(&fixture.mir, policy, ScanMode::WholeCrate, false);
    let (report, code) = fixture.report(&findings, &errors);
    assert_eq!(code, ExitCode::from(2));
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!("invalid_plain_contracts", report);
    });
}

#[test]
fn cli_applies_annotations_and_reports_on_stdout() {
    for (annotation, ignored) in [("", false), ("// drop-lint: ignore drop Value -- audited\n", true)] {
        let fixture = Fixture::new(&format!(
            r"
            pub struct Value(String);
            impl Value {{ pub fn drop_with(self) {{ drop(self.0); }} }}
            pub fn owner(value: Value) {{
                std::hint::black_box(&value);
                {annotation}}}
        "
        ));
        let run = |args: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_monty-refcount-lint"))
                .current_dir(fixture.dir.path())
                .args(args)
                .output()
                .unwrap()
        };
        let output = run(&["input.mir"]);
        // The fixture does not use the production contracts embedded in the CLI.
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stderr, b"");
        let report = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            report.contains("`value` (`Value`) may be dropped without `drop_with`"),
            !ignored,
            "{report}"
        );
        assert!(report.ends_with(if ignored {
            "; 1 ignored; 0 allowed\n"
        } else {
            "; 0 ignored; 0 allowed\n"
        }));
        assert!(report.contains("unmatched refcount policy entry: calls:"));
        assert_eq!(run(&["input.mir", "--include-unwind"]).status.code(), Some(2));
        assert!(run(&["--help"]).status.success());
    }
}

#[test]
fn color_highlights_only_the_success_line() {
    let fixture = owner("");
    let mir = Mir::parse(&fixture.mir).unwrap();
    let mut out = Vec::new();
    assert_eq!(
        report_findings(&mir, &[], &[], Path::new("input.mir"), &fixture.root, &mut out, true).unwrap(),
        ExitCode::SUCCESS
    );
    assert_eq!(out, b"\x1b[1;32mLint OK\x1b[0m\n0 errors; 0 ignored; 0 allowed\n");
}

#[test]
fn allowances_match_operation_type_and_exact_count() {
    for (selector, operation, expected) in [
        ("ignore drop", "drop", 1),
        ("ignore 2 drop", "drop", 2),
        ("allow Option::filter", "Option::filter", 1),
    ] {
        let fixture = owner(&format!("// drop-lint: {selector} Value -- audited\n"));
        for count in 0..=3 {
            let findings = (0..count).map(|_| finding(&fixture, operation)).collect::<Vec<_>>();
            let (report, code) = fixture.report(&findings, &[]);
            if count == expected {
                assert_eq!(code, ExitCode::SUCCESS, "{report}");
            } else {
                assert_eq!(code, ExitCode::from(2), "{report}");
                assert_eq!(report.matches("error[refcount]").count(), count + 1, "{report}");
            }
        }
        let wrong_type = Finding {
            ty: "Other".to_owned(),
            ..finding(&fixture, operation)
        };
        assert_eq!(fixture.report(&[wrong_type], &[]).1, ExitCode::from(2));
        let wrong_line = Finding {
            line: 1,
            ..finding(&fixture, operation)
        };
        assert_eq!(fixture.report(&[wrong_line], &[]).1, ExitCode::from(2));
        let wrong_operation = finding(&fixture, "std::mem::drop");
        assert_eq!(fixture.report(&[wrong_operation], &[]).1, ExitCode::from(2));
    }
}

#[test]
fn multiline_reasons_must_be_nonempty_and_adjacent() {
    for (reason, accepted) in [
        (" audited here\n// and here\n", true),
        ("\n// audited here\n// and here\n", true),
        (" audited here\n// continuation\n\n", false),
        ("\n", false),
    ] {
        let fixture = owner(&format!("// drop-lint: ignore drop Value --{reason}"));
        let (report, code) = fixture.report(&[finding(&fixture, "drop")], &[]);
        assert_eq!(code == ExitCode::SUCCESS, accepted, "{report}");
    }
}

#[test]
fn rejects_invalid_duplicate_and_legacy_selectors() {
    for selector in [
        "allow drop",
        "allow 2 Option::filter",
        "ignore Option::filter",
        "ignore 0 drop",
    ] {
        let fixture = owner(&format!("// drop-lint: {selector} Value -- audited\n"));
        assert_eq!(fixture.report(&[], &[]).1, ExitCode::from(2));
    }
    let annotation = "// drop-lint: ignore drop Value -- audited\n";
    let fixture = owner(&format!("{annotation}{annotation}"));
    let (report, code) = fixture.report(&[], &[]);
    assert_eq!(code, ExitCode::from(2));
    assert!(report.contains("duplicate drop-lint annotation for drop Value"));
    let mir = Mir::parse(&fixture.mir).unwrap();
    for key in ["finding_ignores", "discard_exceptions"] {
        assert!(
            monty_refcount_lint::scan_checked_in(
                &mir,
                &format!("[[{key}]]"),
                ScanMode::WholeCrate,
                false,
                &fixture.root
            )
            .unwrap_err()
            .contains("unknown field")
        );
    }
}

#[test]
fn detached_origin_does_not_waive_explicit_discard() {
    let fixture = owner("// drop-lint: ignore call Value -- audited\n");
    let findings = ["drop", "std::mem::drop"].map(|operation| Finding {
        detached: true,
        snapshot: true,
        ..finding(&fixture, operation)
    });
    let (report, code) = fixture.report(&findings, &[]);
    assert_eq!(code, ExitCode::from(2));
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!("detached_explicit_discard", report);
    });
}

#[test]
fn counted_hints_round_trip_without_hiding_other_findings() {
    let fixture = owner(
        "// drop-lint: ignore drop Value -- audited\n// drop-lint: ignore call -- missing type\n// drop-lint: allow Option::map_or Value --\n",
    );
    let extra_findings = |fixture: &Fixture| {
        [
            Finding {
                ty: "std::vec::Vec<value::Value>".into(),
                ..finding(fixture, "unmodeled call append")
            },
            Finding {
                ty: "std::vec::Vec<value::Value>".into(),
                ..finding(fixture, "unmodeled call append")
            },
            finding(fixture, "drop"),
            finding(fixture, "Option::map_or"),
        ]
    };
    let (report, code) = fixture.report(&extra_findings(&fixture), &[]);
    assert_eq!(code, ExitCode::from(2));
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!("counted_hints", report);
    });
    let hints: BTreeSet<_> = report
        .lines()
        .filter(|line| line.starts_with("// drop-lint:"))
        .collect();
    let fixed = hints.into_iter().fold(
        "// drop-lint: ignore drop Value -- audited\n".to_owned(),
        |text, hint| format!("{text}{hint} audited\n"),
    );
    let fixture = owner(&fixed);
    assert_eq!(
        fixture.report(&extra_findings(&fixture), &[]),
        (
            "Lint OK\n0 errors; 3 ignored; 1 allowed\n".to_owned(),
            ExitCode::SUCCESS
        )
    );
}
