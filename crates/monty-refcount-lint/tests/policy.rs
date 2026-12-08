use std::fs;

use monty_refcount_lint::{Finding, Mir, audit_findings};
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
const OWNER_BODY: &str = "a33b450a77fa48c90cabd82ed2ae8a928b8dc80c837079654496e0fcddf181ea";
const OWNER_ID: &str = "48ea6129e6f889ab";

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

#[test]
fn exact_body_and_site_match_toml_debt() {
    let mir = Mir::parse(OWNER).unwrap();
    let root = tempdir().unwrap();
    let policy = format!(
        "[[finding_ignores]]\nsite = 'owner (bb0): drop of _1: Value'\nbody = '{OWNER_BODY}'\nreason = ' TODO: triage '\n"
    );
    let audit = audit_findings(&mir, &[finding(3, "owner", "drop")], &policy, root.path()).unwrap();
    assert!(audit.validation_error.is_none());
    let entry = &audit.entries[0];
    assert_eq!(entry.body, OWNER_BODY);
    assert_eq!(entry.id, OWNER_ID);
    assert_eq!(entry.ignore_reason.as_deref(), Some("TODO: triage"));
}

#[test]
fn preserves_ctfe_identity_but_not_source_offsets() {
    let header = "owner::<impl at crates/monty/src/lib.rs:5:2: 5:9>::make";
    let shifted_header = "owner::<impl at crates/monty/src/lib.rs:8:2: 8:9>::make";
    let source = OWNER.replace("fn owner", &format!("fn {header}"));
    let shifted = OWNER.replace("fn owner", &format!("fn {shifted_header}"));
    let source = format!("{source}// MIR FOR CTFE\n{source}{shifted}");
    let mir = Mir::parse(&source).unwrap();
    let root = tempdir().unwrap();
    let findings = [
        finding(3, header, "drop"),
        finding(12, header, "drop"),
        finding(20, shifted_header, "drop"),
    ];
    let audit = audit_findings(&mir, &findings, "", root.path()).unwrap();
    assert_eq!(audit.entries[0], audit.entries[2]);
    assert_ne!(audit.entries[0].body, audit.entries[1].body);
    assert_ne!(audit.entries[0].id, audit.entries[1].id);
}

#[test]
fn reports_stale_ambiguous_and_duplicate_source_ignores() {
    let mir = Mir::parse(OWNER).unwrap();
    let root = tempdir().unwrap();
    let source = root.path().join("owner.rs");
    fs::write(&source, format!("    // drop-lint: ignore {OWNER_ID} — audited\n")).unwrap();
    let audit = audit_findings(&mir, &[finding(3, "owner", "drop")], "", root.path()).unwrap();
    assert_eq!(audit.entries[0].ignore_reason.as_deref(), Some("audited"));
    assert!(audit.validation_error.is_none());
    for copies in [0, 2] {
        let findings: Vec<_> = (0..copies).map(|_| finding(3, "owner", "drop")).collect();
        let audit = audit_findings(&mir, &findings, "", root.path()).unwrap();
        let error = audit.validation_error.unwrap().to_string();
        let row = format!("  {copies} matches: {}:1 ({OWNER_ID})", source.display());
        assert_eq!(error.lines().nth(1), Some(row.as_str()));
    }
    fs::write(
        &source,
        format!("// drop-lint: ignore {OWNER_ID},{OWNER_ID} — audited\n"),
    )
    .unwrap();
    let error = audit_findings(&mir, &[], "", root.path()).unwrap_err().to_string();
    assert_eq!(
        error,
        format!(
            "duplicate finding ignore {OWNER_ID}: {}:1; first at {}:1",
            source.display(),
            source.display()
        )
    );
}

#[test]
fn discard_exceptions_require_one_exact_site() {
    let mir = Mir::parse(OWNER).unwrap();
    let root = tempdir().unwrap();
    let policy = "[[discard_exceptions]]\nfunction = 'owner'\noperation = 'Option::filter'\ntype = 'Value'\nreason = 'audited'\n";
    let findings = [
        finding(3, "owner", "Option::filter"),
        finding(3, "another_owner", "drop"),
    ];
    let audit = audit_findings(&mir, &findings, policy, root.path()).unwrap();
    assert_eq!(audit.entries.len(), 1);
    assert!(audit.entries[0].ignore_reason.is_none());
    let unused = audit_findings(&mir, &[finding(3, "not_owner", "Option::filter")], policy, root.path());
    assert_eq!(
        unused.unwrap_err().to_string(),
        "unused discard exception for owner: audited"
    );
    let duplicate = audit_findings(
        &mir,
        &[
            finding(3, "owner", "Option::filter"),
            finding(3, "owner", "Option::filter"),
        ],
        policy,
        root.path(),
    );
    assert_eq!(
        duplicate.unwrap_err().to_string(),
        "ambiguous discard exception for owner:3"
    );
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
fn explicit_discard_cannot_consume_a_whole_crate_ignore() {
    let mir = Mir::parse(OWNER).unwrap();
    let root = tempdir().unwrap();
    let findings = [finding(3, "owner", "Option::filter")];
    let audit = audit_findings(&mir, &findings, "", root.path()).unwrap();
    fs::write(
        root.path().join("owner.rs"),
        format!("// drop-lint: ignore {} — audited\n", audit.entries[0].id),
    )
    .unwrap();
    let audit = audit_findings(&mir, &findings, "", root.path()).unwrap();
    assert!(audit.entries[0].ignore_reason.is_none());
    assert!(audit.validation_error.is_some());
}
