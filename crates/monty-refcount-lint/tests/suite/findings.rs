use insta::assert_snapshot;
use monty_refcount_lint::{Mir, ScanMode, discover_context_owners};

use crate::common::Fixture;

fn check(name: &str, program: &str, policy: &str) {
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!(name, Fixture::new(program).findings(policy));
    });
}

#[test]
fn receiver_postconditions() {
    check(
        "receivers",
        include_str!("../fixtures/receivers.rs"),
        r"
owned = ['Ticket']
calls = ['<(?:Mapped|Wrapped|Both|HoldsTicket|Filters|Refills) as IntoIterator>::into_iter']",
    );
}

#[test]
fn product_layouts() {
    check(
        "products",
        include_str!("../fixtures/products.rs"),
        "owned = ['other::Wrapper']",
    );
}

#[test]
fn enum_layouts() {
    check("enums", include_str!("../fixtures/enums.rs"), "");
}

#[test]
fn ownership_flow() {
    check(
        "flow",
        include_str!("../fixtures/flow.rs"),
        "owned = ['Ticket']\ncalls = ['release']",
    );
}

#[test]
fn generic_calls() {
    check(
        "dispatch",
        include_str!("../fixtures/dispatch.rs"),
        r"
owned = ['Owner']
calls = ['<.+ as DropWithContext<.+>>::drop_with']",
    );
}

#[test]
fn transfers_and_policy() {
    let fixture = Fixture::new(include_str!("../fixtures/transfers.rs"));
    let policy = r"
owned = ['Owner', 'PyHashTable']
guards = ['heap::Guard']
calls = ['release', 'handler::<.+>', 'PyHashTable::<Owner>::pop_last']
[aggregate_storage]
'state::Saved' = { __struct__ = ['accepted'] }
";
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!("transfers", fixture.findings(policy));
        let (_, errors) = fixture.scan(&fixture.mir, &policy.replace("'accepted'", "'missing'"), ScanMode::WholeCrate, false);
        assert_eq!(errors, ["unmatched refcount policy entry: aggregate_storage: state::Saved.__struct__.missing"]);
    });
}

#[test]
fn result_arms_with_and_without_unwind() {
    let fixture = Fixture::new(include_str!("../fixtures/results.rs"));
    let policy = "owned = ['Owner']\n[plain]\n'dep::Error' = 'Only a host string.'";
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!("results", fixture.findings(policy));
        assert_snapshot!("results_unwind", fixture.describe(&fixture.mir, policy, ScanMode::WholeCrate, true));
    });
}

#[test]
fn values_with_and_without_rust_drop_glue() {
    let program = include_str!("../fixtures/values.rs");
    let value = r"
pub type HeapId = u32;
pub struct InlineRange(i32, i32, i32);
pub(crate) enum Value {
    None,
    Undefined,
    InlineRange(InlineRange),
    Ref(HeapId),
}
impl Value { fn drop_with(self) { std::process::abort() } }
";
    let glue = format!("{value}\nimpl Drop for Value {{ fn drop(&mut self) {{}} }}");
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!("value_without_glue", Fixture::with_files(&[("lib.rs", program), ("value.rs", value)]).findings(""));
        assert_snapshot!("value_with_glue", Fixture::with_files(&[("lib.rs", program), ("value.rs", &glue)]).findings(""));
    });
}

#[test]
fn scan_modes() {
    let fixture = Fixture::new(include_str!("../fixtures/collections.rs"));
    let mir = Mir::parse(&fixture.mir).unwrap();
    assert_eq!(
        discover_context_owners(&mir),
        ["GenericOwner", "OwnedException", "heap::HeapOwner"].into()
    );
    let policy = "owned = ['OwnedException', 'Ticket']";
    let (explicit, _) = fixture.scan(&fixture.mir, policy, ScanMode::ExplicitDiscards, false);
    let (whole, _) = fixture.scan(&fixture.mir, policy, ScanMode::WholeCrate, false);
    let (unwind, _) = fixture.scan(&fixture.mir, policy, ScanMode::WholeCrate, true);
    assert!(unwind.iter().any(|finding| {
        finding.function == "panic_on_wrapped_error"
            && finding.operation == "drop"
            && mir
                .blocks
                .iter()
                .any(|block| block.cleanup && block.lines.contains(&finding.line))
    }));

    let (_, translate) = fixture.mir.split_once("\nfn translate(").unwrap();
    let (translate, _) = translate.split_once("\n}\n").unwrap();
    let isolated = format!("fn translate({translate}\n}}\n");
    let (unverified, _) = fixture.scan(&isolated, "owned = ['OwnedException']", ScanMode::WholeCrate, false);
    assert_eq!(unverified.len(), 1);
    assert!(unverified[0].operation.contains("FromResidual"));

    assert!(
        explicit
            .iter()
            .any(|finding| finding.function == "discard_error" && finding.operation == "Result::ok")
    );
    for finding in &explicit {
        assert_ne!(finding.operation, "drop");
        assert_eq!(
            whole
                .iter()
                .filter(|candidate| candidate.line == finding.line
                    && candidate.operation == finding.operation
                    && candidate.place == finding.place
                    && candidate.ty == finding.ty)
                .count(),
            1,
            "{finding:?}"
        );
    }
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!("collections", fixture.findings(policy));
    });
    for unwind in [false, true] {
        let (drops, _) = fixture.scan(&fixture.mir, policy, ScanMode::Drops, unwind);
        assert_eq!(
            drops
                .iter()
                .filter(|finding| finding.function == "early_return" && finding.operation == "drop")
                .count(),
            1 + usize::from(unwind)
        );
    }
}

#[test]
fn visitor_origin_must_hold_on_every_path() {
    let source = include_str!("../fixtures/visitor.rs");
    for (name, program) in [
        ("visitor_detached", source.to_owned()),
        (
            "visitor_mixed",
            source.replace("Ok(Owner::EMPTY)", "Ok(visitor.existing)"),
        ),
        (
            "visitor_unknown_call",
            source.replace("map.next_value::<Owner>()", "map.opaque::<Owner>()"),
        ),
    ] {
        let fixture = Fixture::new(&program);
        // Use the derive's function identity with the control flow emitted for the fixture.
        let text = fixture.mir.replace(
            "fn visit_map(_1: Visitor, _2: __A)",
            "fn sample::_::<impl at src.rs:1:1: 1:2>::deserialize::<impl at src.rs:1:1: 1:2>::visit_map(_1: <Owner as sample::_::_serde::Deserialize<'_>>::__Visitor<'_>, _2: __A)",
        );
        assert_ne!(text, fixture.mir);
        insta::with_settings!({snapshot_path => "../snapshots"}, {
            assert_snapshot!(name, fixture.describe(&text, "owned = ['Owner']", ScanMode::WholeCrate, false));
        });
    }
}

#[test]
fn unknown_control_flow_cannot_hide_a_drop() {
    let fixture = Fixture::new(
        "pub struct Owner(String); pub fn example(owner: Owner, check: fn() -> bool) { if check() { drop(owner); } }",
    );
    let text = &fixture.mir;
    let call = text
        .lines()
        .find(|line| line.contains("= copy _2() -> [return:"))
        .unwrap();
    let changed = text.replace(call, &call.replacen("return:", "future edge:", 1));
    assert_ne!(text, &changed);
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        assert_snapshot!("unknown_control_flow", fixture.describe(&changed, "owned = ['Owner']", ScanMode::WholeCrate, false));
    });
}
