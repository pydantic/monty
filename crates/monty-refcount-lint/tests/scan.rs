use std::{fs, path::Path, process::Command};

use monty_refcount_lint::{Finding, Mir, ScanMode, discover_context_owners, scan};
use tempfile::tempdir;

#[test]
fn scans_rustc_emitted_context_owners_and_discards() {
    let dir = tempdir().unwrap();
    let output = dir.path().join("fixture.mir");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fixtures/refcount_mir.rs");
    let status = Command::new("rustc")
        .args([
            "--edition=2024",
            "--crate-type=lib",
            "-Copt-level=0",
            "-Cpanic=unwind",
            "--emit=mir",
            "-o",
        ])
        .arg(&output)
        .arg(fixture)
        .status()
        .unwrap();
    assert!(status.success());
    let text = fs::read_to_string(output).unwrap();
    let mir = Mir::parse(&text).unwrap();
    assert_eq!(
        discover_context_owners(&mir),
        ["GenericOwner", "OwnedException", "heap::HeapOwner"].into()
    );

    let policy = "owned = ['OwnedException']";
    let normal = scan(&mir, policy, ScanMode::Drops, false).unwrap();
    let unwind = scan(&mir, policy, ScanMode::Drops, true).unwrap();
    let findings = |function, operation| {
        normal
            .iter()
            .filter(move |f| f.function == function && f.operation == operation)
            .count()
    };
    assert_eq!(findings("early_return", "drop"), 1);
    assert_eq!(
        unwind
            .iter()
            .filter(|f| f.function == "early_return" && f.operation == "drop")
            .count(),
        2
    );
    assert_eq!(findings("partial_move", "drop"), 1);
    assert_eq!(findings("discard_error", "Result::ok"), 1);
    assert_eq!(findings("discard_ok", "Result::err"), 1);
    assert_eq!(findings("eager_conditional", "bool::then_some"), 1);
    assert_eq!(findings("eager_option_default", "Option::unwrap_or"), 1);
    assert_eq!(findings("eager_option_map", "Option::map_or"), 1);
    assert_eq!(findings("discard_vec_items", "Vec::truncate"), 1);

    let explicit = scan(&mir, policy, ScanMode::ExplicitDiscards, false).unwrap();
    assert!(explicit.iter().all(|f| f.operation != "drop"));
    assert!(
        explicit
            .iter()
            .any(|f| f.function == "discard_heap_owner" && f.operation == "VecDeque::clear")
    );
    assert!(
        explicit
            .iter()
            .any(|f| f.function == "discard_generic" && f.operation == "std::mem::drop")
    );

    let vm = scan(&mir, policy, ScanMode::VmTransfers, false).unwrap();
    let combined = scan(&mir, policy, ScanMode::Combined, false).unwrap();
    assert!(!vm.is_empty());
    for finding in &vm {
        assert_eq!(
            combined
                .iter()
                .filter(|candidate| candidate.vm_exception && same_site(candidate, finding))
                .count(),
            1,
            "{finding:?}"
        );
    }
    for finding in &explicit {
        assert_eq!(
            combined
                .iter()
                .filter(|candidate| same_site(candidate, finding))
                .count(),
            1,
            "{finding:?}"
        );
    }
}

fn same_site(left: &Finding, right: &Finding) -> bool {
    left.line == right.line && left.operation == right.operation && left.place == right.place && left.ty == right.ty
}

#[test]
fn joins_retain_an_owner_unless_every_incoming_path_supplies_an_immediate() {
    let text = r"
fn value::Value::drop_with(_1: value::Value) -> () {
    let mut _0: ();
    bb0: {
        return;
    }
}
fn branch(_1: value::Value, _2: bool) -> () {
    let mut _0: ();
    let mut _3: value::Value;
    bb0: {
        switchInt(copy _2) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        _3 = value::Value::None;
        goto -> bb3;
    }
    bb2: {
        _3 = move _1;
        goto -> bb3;
    }
    bb3: {
        drop(_3) -> [return: bb4, unwind continue];
    }
    bb4: {
        return;
    }
}";
    let check = |text: &str| {
        let mir = Mir::parse(text).unwrap();
        scan(&mir, "owned = ['value::Value']", ScanMode::WholeCrate, false)
            .unwrap()
            .len()
    };
    assert_eq!(check(text), 1);
    assert_eq!(check(&text.replace("move _1;", "value::Value::Undefined;")), 0);
    assert_eq!(
        check(&text.replace("        switchInt", "        _2 = const false;\n        switchInt")),
        0
    );
}

#[test]
fn optional_payload_proof_follows_the_tested_discriminant_not_the_old_place() {
    let text = r"
fn Owner::drop_with(_1: Owner) -> () {
    let mut _0: ();
    bb0: {
        return;
    }
}
fn branch(_1: Option<Owner>, _2: Option<Owner>) -> () {
    let mut _0: ();
    let mut _3: isize;
    bb0: {
        _3 = discriminant(_1);
        switchInt(copy _3) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb2: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}";
    let check = |text: &str| {
        let mir = Mir::parse(text).unwrap();
        scan(&mir, "owned = ['Owner']", ScanMode::WholeCrate, false)
            .unwrap()
            .into_iter()
            .map(|f| f.block)
            .collect::<Vec<_>>()
    };
    assert_eq!(check(text), ["bb2"]);
    let replaced = text.replace(
        "        switchInt(copy _3)",
        "        _1 = move _2;\n        switchInt(copy _3)",
    );
    assert_eq!(check(&replaced), ["bb1", "bb2"]);
    let borrowed = text.replace(
        "        switchInt(copy _3)",
        "        _4 = &mut _1;\n        switchInt(copy _3)",
    );
    assert_eq!(check(&borrowed), ["bb1", "bb2"]);
}

#[test]
fn emitted_callee_handoff_requires_a_tracked_formal_parameter() {
    let text = "\
fn Owner::drop_with(_1: Owner) -> () {
    let mut _0: ();
    bb0: {
        return;
    }
}
fn concrete(_1: Owner) -> () {
    let mut _0: ();
    bb0: {
        drop(_1) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}
fn generic(_1: T) -> () {
    let mut _0: ();
    bb0: {
        return;
    }
}
fn handoff(_1: Owner, _2: Owner, _3: Owner) -> () {
    let mut _0: ();
    bb0: {
        _0 = concrete(move _1) -> [return: bb1, unwind continue];
    }
    bb1: {
        _0 = generic::<Owner>(move _2) -> [return: bb2, unwind continue];
    }
    bb2: {
        _0 = unknown(move _3) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}";
    let mir = Mir::parse(text).unwrap();
    let findings = scan(&mir, "owned = ['Owner']", ScanMode::WholeCrate, false).unwrap();
    let operations: Vec<_> = findings
        .iter()
        .map(|f| (f.function.as_str(), f.operation.as_str()))
        .collect();
    assert_eq!(
        operations,
        [
            ("concrete", "drop"),
            ("handoff", "unmodeled call generic::<Owner>"),
            ("handoff", "unmodeled call unknown"),
        ]
    );
}
