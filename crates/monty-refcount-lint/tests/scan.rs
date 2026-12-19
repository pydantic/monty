use std::{fs, path::Path, process::Command};

use monty_refcount_lint::{
    AdapterProbes, Finding, Mir, ScanMode, discover_context_owners, scan, scan_checked, scan_with_probes,
};
use tempfile::tempdir;

// Emitted from probes.rs by the pinned nightly, using the Makefile flags.
const ADAPTER_MIR: &str = include_str!("fixtures/std_adapters.mir");

fn scan_probed(mir: &Mir<'_>, policy: &str, probe_mir: &str) -> Vec<Finding> {
    let probes = AdapterProbes::from_mir(&Mir::parse(probe_mir).unwrap()).unwrap();
    scan_with_probes(mir, policy, ScanMode::WholeCrate, false, &probes)
        .unwrap()
        .0
}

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

    let tickets = scan(&mir, "owned = ['Ticket']", ScanMode::WholeCrate, false).unwrap();
    for (name, expected) in [("ticket_or_return", 1), ("transfer_ticket", 0), ("abandon_argument", 1)] {
        let ops: Vec<_> = tickets
            .iter()
            .filter(|f| f.function == name)
            .map(|f| f.operation.as_str())
            .collect();
        assert_eq!(ops, vec!["abandon"; expected], "{name}");
    }

    for (name, expected) in [
        ("forget_ticket_map", Some("drop")),
        ("phantom_ticket", None),
        ("first_ticket", Some("abandon")),
        ("both_tickets", None),
    ] {
        let ops: Vec<_> = tickets
            .iter()
            .filter(|f| f.function == name)
            .map(|f| f.operation.as_str())
            .collect();
        assert_eq!(ops, expected.into_iter().collect::<Vec<_>>(), "{name}");
    }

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

    let whole_crate = scan(&mir, policy, ScanMode::WholeCrate, false).unwrap();
    let operations = |function| {
        whole_crate
            .iter()
            .filter(|f| f.function == function)
            .map(|f| f.operation.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(operations("panic_on_wrapped_error"), [] as [&str; 0]);
    let unwind = scan(&mir, policy, ScanMode::WholeCrate, true).unwrap();
    assert!(unwind.iter().any(|finding| {
        finding.function == "panic_on_wrapped_error"
            && finding.operation == "drop"
            && mir
                .blocks
                .iter()
                .any(|block| block.cleanup && block.lines.contains(&finding.line))
    }));
    assert_eq!(operations("discard_wrapped_error"), ["drop"]);
    assert_eq!(operations("discard_opaque_success"), ["drop"]);

    assert_eq!(operations("translate"), [] as [&str; 0]);
    assert_eq!(operations("translate_and_discard"), [] as [&str; 0]);
    assert!(whole_crate.iter().any(|finding| {
        finding.function.ends_with("::from") && finding.operation == "std::mem::drop" && finding.ty == "OwnedException"
    }));
    let (_, translate) = text.split_once("\nfn translate(").unwrap();
    let (translate, _) = translate.split_once("\n}\n").unwrap();
    let isolated = format!("fn translate({translate}\n}}\n");
    let unverified = scan(&Mir::parse(&isolated).unwrap(), policy, ScanMode::WholeCrate, false).unwrap();
    assert_eq!(unverified.len(), 1);
    assert!(unverified[0].operation.contains("FromResidual"));

    for function in [
        "swap_slots",
        "pop_owner",
        "pop_deque_owner",
        "replace_owner",
        "take_option",
        "take_all",
        "fill_empty",
    ] {
        assert_eq!(operations(function), [] as [&str; 0], "{function}");
    }
    for function in [
        "swap_into_empty",
        "discard_popped_owner",
        "discard_replaced_owner",
        "discard_taken_option",
        "overwrite_after_replace",
        "overwrite",
        "leave_rest",
        "leave_default",
    ] {
        assert_eq!(operations(function), ["drop"], "{function}");
    }
    assert_eq!(operations("replace_then_discard"), ["std::mem::drop"]);
    assert_eq!(operations("take_either"), ["drop", "drop"]);
    assert_eq!(operations("box_owner"), [] as [&str; 0]);
    assert_eq!(operations("discard_boxed_owner"), ["drop"]);
    for finding in &explicit {
        assert_eq!(
            whole_crate
                .iter()
                .filter(|candidate| same_site(candidate, finding))
                .count(),
            1,
            "{finding:?}"
        );
    }
}

#[test]
fn cleanup_impl_checks_the_bound_payload_inside_the_body() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("bag.rs");
    let output = dir.path().join("bag.mir");
    let program = r"
pub trait DropWithContext<C> { fn drop_with(self, ctx: &mut C); }
pub struct Owner(pub String);
impl DropWithContext<()> for Owner { fn drop_with(self, _: &mut ()) { std::mem::forget(self); } }
pub struct Bag<U> { value: U }
impl<C, U: DropWithContext<C>> DropWithContext<C> for Bag<U> {
    fn drop_with(self, ctx: &mut C) { self.value.drop_with(ctx); }
}
pub fn release(b: Bag<Owner>) { b.drop_with(&mut ()); }
pub fn release_again(b: Bag<Owner>) { b.drop_with(&mut ()); }
pub fn lose(_: Bag<Owner>) {}
pub fn unrelated<U>(value: U) { drop(value); }
";
    let compile = |program: &str| {
        fs::write(&source, program).unwrap();
        assert!(
            Command::new("rustc")
                .args(["--crate-type=lib", "--emit=mir", "-o"])
                .arg(&output)
                .arg(&source)
                .status()
                .unwrap()
                .success()
        );
        fs::read_to_string(&output).unwrap()
    };
    let check = |text: &str, policy: &str| {
        scan(&Mir::parse(text).unwrap(), policy, ScanMode::WholeCrate, false)
            .unwrap()
            .into_iter()
            .map(|f| (f.operation, f.ty))
            .collect::<Vec<_>>()
    };
    let policy = "owned = ['Owner']\ncalls = ['<.+ as DropWithContext<.+>>::drop_with']";
    let good = check(&compile(program), policy);
    assert_eq!(
        good,
        [
            ("std::mem::forget".into(), "Owner".into()),
            ("drop".into(), "Bag<Owner>".into())
        ]
    );
    let broken = program.replace("self.value.drop_with(ctx)", "{ let _ = ctx; drop(self.value) }");
    let text = compile(&broken);
    assert_eq!(
        check(&text, policy).strip_prefix(good.as_slice()).unwrap(),
        [("std::mem::drop".into(), "U".into())]
    );

    let start = text[..text.find("::drop_with(_1: Bag<U>").unwrap()]
        .rfind("\nfn ")
        .unwrap();
    let duplicate = &text[start..][..text[start..].find("\n}").unwrap() + 2];
    let unresolved = |unsupported: &str| {
        let findings = check(unsupported, "owned = ['Owner']");
        assert_eq!(
            findings
                .iter()
                .filter(|(op, _)| op.starts_with("unmodeled call <Bag<Owner>"))
                .count(),
            2
        );
        assert!(!findings.contains(&("std::mem::drop".into(), "U".into())));
    };
    unresolved(&format!("{text}{duplicate}"));
    unresolved(&compile(&broken.replace("U: DropWithContext<C>", "U: Sized")));
}

#[test]
fn table_removal_transfers_entries_but_only_take_entries_empties_the_table() {
    let check = |method, result| {
        let text = format!(
            "\
fn discard(_1: PyHashTable<Owner>) -> () {{
    let mut _0: ();
    let mut _2: &mut PyHashTable<Owner>;
    let mut _3: {result};
    bb0: {{
        _2 = &mut _1;
        _3 = PyHashTable::<Owner>::{method}(move _2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        drop(_3) -> [return: bb2, unwind continue];
    }}
    bb2: {{
        drop(_1) -> [return: bb3, unwind continue];
    }}
    bb3: {{
        return;
    }}
}}"
        );
        let mir = Mir::parse(&text).unwrap();
        let policy = "owned = ['Owner', 'PyHashTable']\ncalls = ['PyHashTable::<Owner>::pop_last']";
        scan(&mir, policy, ScanMode::WholeCrate, false)
            .unwrap()
            .into_iter()
            .map(|f| (f.operation, f.place))
            .collect::<Vec<_>>()
    };
    let drop_site = |place: &str| ("drop".to_owned(), place.to_owned());
    assert_eq!(check("take_entries", "std::vec::Vec<Owner>"), [drop_site("_3")]);
    assert_eq!(check("pop_last", "Option<Owner>"), [drop_site("_3"), drop_site("_1")]);
}

#[test]
fn forwarding_requires_the_return_type_to_preserve_the_payload() {
    for (callee, input, output) in [
        ("Box::<Owner>::new", "Owner", "Box<Option<Owner>>"),
        ("Vec::<Owner>::pop", "Vec<Owner>", "Option<Owner>"),
    ] {
        let text = format!(
            "fn wrap(_1: {input}) -> {output} {{
    let mut _0: {output};
    bb0: {{
        _0 = {callee}(move _1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
        );
        let mir = Mir::parse(&text).unwrap();
        let findings = scan(&mir, "owned = ['Owner']", ScanMode::WholeCrate, false).unwrap();
        assert_eq!(findings.len(), 1, "{callee}: {findings:?}");
        assert_eq!(findings[0].operation, format!("unmodeled call {callee}"));
    }
}

#[test]
fn replacement_requires_the_same_type_in_both_slots() {
    for (callee, slot, second, ret) in [
        ("std::mem::replace::<Owner>", "&mut a::Owner", "b::Owner", "a::Owner"),
        (
            "Option::<Owner>::replace",
            "&mut Option<a::Owner>",
            "b::Owner",
            "Option<a::Owner>",
        ),
    ] {
        let text = format!(
            "fn exchange(_1: {slot}, _2: {second}) -> {ret} {{
    let mut _0: {ret};
    bb0: {{
        _0 = {callee}(copy _1, move _2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
        );
        let check = |text: &str| {
            scan(
                &Mir::parse(text).unwrap(),
                "owned = ['Owner']",
                ScanMode::WholeCrate,
                false,
            )
            .unwrap()
        };
        assert!(check(&text.replace("b::Owner", "a::Owner")).is_empty(), "{callee}");
        let findings = check(&text);
        assert_eq!(findings.len(), 1, "{callee}: {findings:?}");
        assert_eq!(findings[0].operation, format!("unmodeled call {callee}"));
        assert_eq!(findings[0].place, "_2");
    }
}

#[test]
fn configured_storage_accepts_only_the_named_field() {
    let mir = Mir::parse(
        r"
fn save(_1: Owner, _2: Owner) -> state::Saved<'_> {
    let mut _0: state::Saved<'_>;
    bb0: {
        _0 = state::Saved::<'_> { accepted: move _1, unchecked: move _2 };
        return;
    }
}",
    )
    .unwrap();
    let policy = "owned = ['Owner']\n[aggregate_storage]\n'state::Saved' = { __struct__ = ['accepted'] }";
    let (findings, stale) = scan_checked(&mir, policy, ScanMode::WholeCrate, false).unwrap();
    assert_eq!(stale, Vec::<String>::new());
    let renamed = policy.replace("'accepted'", "'missing'");
    assert_eq!(
        scan_checked(&mir, &renamed, ScanMode::WholeCrate, false).unwrap().1,
        ["unmatched refcount policy entry: aggregate_storage: state::Saved.__struct__.missing"]
    );
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].place, "_2");
    assert_eq!(findings[0].operation, "unmodeled ownership transfer");
}

#[test]
fn stale_contracts_match_whole_callee_names_and_guard_types() {
    let text = "fn caller() -> () {\n    let _1: heap::Guard<Value>;\n    bb0: {\n        _0 = handler(move _1) -> [return: bb1, unwind continue];\n    }\n    bb1: {\n        return;\n    }\n}";
    let policy =
        "guards = ['heap::Guard', 'other::Guard']\ncalls = ['handler', 'hand']\nstorage_calls = ['hand.*', 'other']";
    assert_eq!(
        scan_checked(&Mir::parse(text).unwrap(), policy, ScanMode::WholeCrate, false)
            .unwrap()
            .1,
        [
            "unmatched refcount policy entry: calls: hand",
            "unmatched refcount policy entry: guards: other::Guard",
            "unmatched refcount policy entry: storage_calls: other"
        ]
    );
}

#[test]
fn infers_nested_aggregate_owners_but_not_borrowers() {
    let mir = Mir::parse(
        r"
fn discard(_1: state::Outer, _2: state::Borrowed) -> () {
    bb0: {
        drop(_1) -> [return: bb1, unwind continue];
    }
    bb1: {
        drop(_2) -> [return: bb2, unwind continue];
    }
    bb2: {
        return;
    }
}
fn wrap(_1: state::Record) -> state::Outer {
    let mut _0: state::Outer;
    bb0: {
        _0 = Outer::Saved(move _1);
        return;
    }
}
fn save(_1: std::vec::Vec<Owner>) -> state::Record {
    let mut _0: state::Record;
    bb0: {
        _0 = Record { field: move _1 };
        return;
    }
}
fn borrow(_1: &Owner) -> state::Borrowed {
    let mut _0: state::Borrowed;
    bb0: {
        _0 = Borrowed { field: copy _1 };
        return;
    }
}
fn <impl at example.rs:1:1: 1:1>::drop_with(_1: Owner, _2: &mut ()) -> () {
    bb0: {
        return;
    }
}",
    )
    .unwrap();
    for policy in ["owned = []", "owned = ['Owner']"] {
        let findings = scan(&mir, policy, ScanMode::WholeCrate, false).unwrap();
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert_eq!(findings[1].operation, "abandon");
        assert_eq!(findings[1].ty, "Owner");
        assert_eq!(findings[0].function, "discard");
        assert_eq!(findings[0].ty, "state::Outer");
        assert_eq!(findings[0].operation, "drop");
    }
}

#[test]
fn lifetime_struct_transfers_its_owned_field_but_not_its_borrow() {
    let text = r"
fn wrap(_1: Owner, _2: &Owner) -> state::Wrapper<'_, '_> {
    let mut _0: state::Wrapper<'_, '_>;
    bb0: {
        _0 = Wrapper::<'_, '_> { owned: move _1, borrowed: copy _2 };
        return;
    }
}
fn borrow(_1: &Owner) -> other::Wrapper<'_, '_> {
    let mut _0: other::Wrapper<'_, '_>;
    bb0: {
        _0 = Wrapper::<'_, '_> { borrowed: copy _1 };
        return;
    }
}
fn discard(_1: Owner, _2: &Owner, _3: other::Wrapper<'_, '_>) -> () {
    let mut _4: state::Wrapper<'_, '_>;
    bb0: {
        _4 = wrap(move _1, copy _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        drop(_4) -> [return: bb2, unwind continue];
    }
    bb2: {
        drop(_3) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}";
    let mir = Mir::parse(text).unwrap();
    let findings = scan(&mir, "owned = ['Owner']", ScanMode::WholeCrate, false).unwrap();
    let [finding] = findings.as_slice() else {
        panic!("{findings:?}")
    };
    assert_eq!(finding.function, "discard");
    assert_eq!(finding.operation, "drop");
    assert_eq!(finding.ty, "state::Wrapper<'_, '_>");
}

#[test]
fn lifetime_aggregate_formals_inherit_unambiguous_qualified_ownership() {
    let text = r"
fn wrap(_1: Owner) -> Wrapper<'_> {
    let mut _0: state::Wrapper<'_>;
    bb0: {
        _0 = Wrapper::<'_> { owned: move _1 };
        return;
    }
}
fn consume(_1: Wrapper<'_>) -> () {
    bb0: {
        drop(_1) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}
fn caller(_1: Owner) -> () {
    let mut _0: ();
    let _2: state::Wrapper<'_>;
    bb0: {
        _2 = wrap(move _1) -> [return: bb1, unwind continue];
    }
    bb1: {
        _0 = consume(move _2) -> [return: bb2, unwind continue];
    }
    bb2: {
        return;
    }
}";
    let check = |text: &str| {
        scan(
            &Mir::parse(text).unwrap(),
            "owned = ['Owner']",
            ScanMode::WholeCrate,
            false,
        )
        .unwrap()
        .into_iter()
        .map(|f| (f.function, f.operation))
        .collect::<Vec<_>>()
    };
    let drop_in_callee = [("consume".into(), "drop".into())];
    assert_eq!(check(text), drop_in_callee);
    let partial = text
        .replace("state::Wrapper", "compiler::state::Wrapper")
        .replace("-> Wrapper<'_>", "-> state::Wrapper<'_>")
        .replace("fn consume(_1: Wrapper", "fn consume(_1: state::Wrapper");
    assert_eq!(check(&partial), drop_in_callee);

    let unchecked_handoff = [("caller".into(), "unmodeled call consume".into())];
    let other_type = r"
fn unrelated(_1: &()) -> () {
    let _2: Wrapper<'_>;
    bb0: {
        _2 = Wrapper::<'_>(copy _1);
        drop(_2) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}";
    assert_eq!(check(&format!("{text}\n{other_type}")), unchecked_handoff);
    let qualified = other_type.replace("Wrapper", "other::Wrapper");
    assert_eq!(check(&format!("{text}\n{qualified}")), unchecked_handoff);
    assert_eq!(
        check(&text.replace("-> Wrapper<'_>", "-> state::Wrapper<'_>")),
        unchecked_handoff,
    );
}

#[test]
fn return_places_qualify_only_their_scoped_owner_receiver() {
    let text = r"
fn slots::<impl at src/slots.rs:1:1: 1:20>::wrap(_1: Owner) -> slots::Record<'_, 7> {
    let mut _0: one::slots::Record<'_, 7>;
    bb0: {
        _0 = slots::Record::<'_, 7> { value: move _1 };
        return;
    }
}
fn slots::<impl at src/slots.rs:8:1: 8:20>::drop_with(_1: slots::Record<'_, 7>, _2: &mut ()) -> () {
    bb0: {
        return;
    }
}
fn discard(_1: one::slots::Record<'_, 7>, _2: two::slots::Record<'_, 7>, _3: one::slots::Record<'_, 42>) -> () {
    bb0: {
        drop(_1) -> [return: bb1, unwind continue];
    }
    bb1: {
        drop(_2) -> [return: bb2, unwind continue];
    }
    bb2: {
        drop(_3) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}";
    let findings = |text: &str| {
        scan(
            &Mir::parse(text).unwrap(),
            "owned = ['Owner']",
            ScanMode::WholeCrate,
            false,
        )
        .unwrap()
        .into_iter()
        .map(|finding| (finding.operation, finding.ty))
        .collect::<Vec<_>>()
    };
    assert_eq!(
        findings(text),
        [("drop".to_owned(), "one::slots::Record<'_, 7>".to_owned())]
    );
    let unresolved = [("unmodeled ownership transfer".to_owned(), "Owner".to_owned())];
    for other in ["slots::<impl at src/other.rs:8", "other::<impl at src/slots.rs:8"] {
        assert_eq!(
            findings(&text.replace("slots::<impl at src/slots.rs:8", other)),
            unresolved
        );
    }
    let conflict = r"
fn slots::<impl at src/slots.rs:9:1: 9:20>::other() -> slots::Record<'_, 7> {
    let mut _0: two::slots::Record<'_, 7>;
    bb0: {
        unreachable;
    }
}
";
    assert_eq!(findings(&format!("{text}{conflict}")), unresolved);
}

#[test]
fn only_identity_conversions_stored_in_the_returned_product_forward_ownership() {
    let text = r"
fn Parcel::make(_1: impl Into<Owner>, _2: Owner) -> Parcel {
    let mut _0: Parcel;
    let _3: Owner;
    bb0: {
        _3 = <impl Into<Owner> as Into<Owner>>::into(move _1) -> [return: bb1, unwind continue];
    }
    bb1: {
        _0 = Parcel { name: move _3, item: move _2 };
        return;
    }
}
fn Parcel::wrap(_1: impl Into<Owner>, _2: Owner) -> Parcel {
    let mut _0: Parcel;
    bb0: {
        _0 = Parcel::make::<impl Into<Owner>>(move _1, move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}
fn caller(_1: Owner, _2: Owner) -> Parcel {
    let mut _0: Parcel;
    bb0: {
        _0 = Parcel::wrap::<Owner>(move _1, move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}";
    let calls = |text: &str| {
        scan(
            &Mir::parse(text).unwrap(),
            "owned = ['Owner', 'Parcel']",
            ScanMode::WholeCrate,
            false,
        )
        .unwrap()
        .into_iter()
        .filter(|f| f.function == "caller")
        .count()
    };
    assert_eq!(calls(text), 0);
    let discard = text.replace("_0 = Parcel { name: move _3, item: move _2 };", "drop(_2) -> [return: bb2, unwind continue];\n    }\n    bb2: {\n        _0 = Parcel { name: move _3, item: const Owner };");
    assert_eq!(calls(&discard), 2);
    assert_eq!(calls(&text.replace("::wrap::<Owner>", "::wrap::<Other>")), 2);
    assert_eq!(
        calls(&text.replace("<impl Into<Owner> as Into<Owner>>::into", "unresolved_conversion")),
        2
    );
}

#[test]
fn payload_constructors_forward_directly_and_as_result_mappers() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("parcel.rs");
    let header = "impl<T> Parcel<T>";
    fs::write(&source, format!("{header} {{")).unwrap();
    let text = r"
fn parcel::<impl at SPAN>::pack(_1: T) -> parcel::Parcel<T> {
    let mut _0: pkg::parcel::Parcel<T>;
    bb0: {
        _0 = parcel::Parcel::<T> { item: move _1 };
        return;
    }
}
fn direct(_1: Owner) -> () {
    let _2: pkg::parcel::Parcel<Owner>;
    bb0: {
        _2 = parcel::Parcel::<Owner>::pack(move _1) -> [return: bb1, unwind continue];
    }
    bb1: {
        drop(_2) -> [return: bb2, unwind continue];
    }
    bb2: {
        return;
    }
}
fn mapped(_1: std::result::Result<Owner, ()>) -> std::result::Result<pkg::parcel::Parcel<Owner>, ()> {
    let mut _0: std::result::Result<pkg::parcel::Parcel<Owner>, ()>;
    bb0: {
        _0 = Result::<Owner, ()>::map::<parcel::Parcel<Owner>, fn(Owner) -> parcel::Parcel<Owner> {parcel::Parcel::<Owner>::pack}>(move _1, parcel::Parcel::<Owner>::pack) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}";
    let text = text.replace("SPAN", &format!("{}:1:1: 1:{}", source.display(), header.len() + 1));
    let findings = |text: &str| {
        scan_probed(&Mir::parse(text).unwrap(), "owned = ['Owner']", ADAPTER_MIR)
            .into_iter()
            .map(|f| (f.function, f.operation))
            .collect::<Vec<_>>()
    };
    assert_eq!(findings(&text), [("direct".to_owned(), "drop".to_owned())]);
    let tuple = text.replace("parcel::Parcel::<T> { item: move _1 }", "parcel::Parcel::<T>(move _1)");
    assert_eq!(findings(&tuple), findings(&text));
    let option = tuple
        .replace("std::result::Result<", "std::option::Option<")
        .replace("Result::<", "Option::<")
        .replace(", ()>", ">");
    assert_eq!(findings(&option), findings(&text));
    let outer = "\nfn outer(_1: pkg::parcel::Parcel<Owner>) -> () {\n    let _2: Outer;\n    bb0: {\n        _2 = Outer { item: move _1 };\n        drop(_2) -> [return: bb1, unwind continue];\n    }\n    bb1: {\n        return;\n    }\n}";
    assert!(findings(&format!("{text}{outer}")).contains(&("outer".into(), "drop".into())));
    let discard = "drop(_1) -> [return: bb1, unwind continue];\n    }\n    bb1: {\n        _0 = replacement() -> [return: bb2, unwind continue];\n    }\n    bb2: {";
    let lost = findings(&text.replace("_0 = parcel::Parcel::<T> { item: move _1 };", discard));
    assert_eq!(
        lost.iter()
            .filter(|(_, op)| op.starts_with("unmodeled call"))
            .map(|(function, _)| function.as_str())
            .collect::<Vec<_>>(),
        ["direct", "mapped"]
    );
    assert!(
        findings(&text.replace("pkg::parcel::Parcel<Owner>", "other::parcel::Parcel<Owner>"))
            .iter()
            .any(|(f, op)| f == "mapped" && op.starts_with("unmodeled call"))
    );
}

#[test]
fn probed_adapters_forward_only_the_untouched_arm() {
    for (method, input, output, mapper_output) in [
        ("map", "i64, Owner", "bool, Owner", "bool"),
        ("map_err", "Owner, i64", "Owner, bool", "bool"),
        ("and_then", "i64, Owner", "bool, Owner", "Result<bool, Owner>"),
        ("or_else", "Owner, i64", "Owner, bool", "Result<Owner, bool>"),
        ("custom", "i64, Owner", "bool, Owner", "bool"),
    ] {
        let probes = ADAPTER_MIR.replace(">::map::<", ">::custom::<");
        let probes = if method == "custom" { &probes } else { ADAPTER_MIR };
        let text = format!("\
fn adapt(_1: std::result::Result<{input}>) -> Result<{output}> {{
    let mut _0: std::result::Result<{output}>;
    bb0: {{
        _0 = Result::<{input}>::{method}::<bool, fn(i64) -> {mapper_output} {{convert}}>(move _1, convert) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}");
        let check = |text: &str| scan_probed(&Mir::parse(text).unwrap(), "owned = ['Owner']", probes);
        assert_eq!(check(&text), []);
        let unknown = check(&text.replace("i64", "Opaque"));
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].unknown_type.as_deref(), Some("Opaque"));
        let owning = check(&text.replace("i64", "Owner"));
        assert_eq!(owning.len(), 1);
        let changed = text.replace(
            &format!("Result<{output}>"),
            &format!("Result<{}>", output.replace("Owner", "Other")),
        );
        assert_eq!(check(&changed).len(), 1);
        let unproven_callback = text
            .replacen(") -> Result<", ", _2: {closure@somewhere}) -> Result<", 1)
            .replace(
                &format!("fn(i64) -> {mapper_output} {{convert}}"),
                "{closure@somewhere}",
            )
            .replace("move _1, convert)", "move _1, move _2)");
        assert_eq!(check(&unproven_callback).len(), 1);
        let capturing_callback = unproven_callback
            .replace("_2: {closure@somewhere})", "_3: Owner)")
            .replace(
                "    bb0: {",
                "    let _2: {closure@somewhere};\n    bb0: {\n        _2 = {closure@somewhere} { capture: move _3 };",
            );
        assert!(check(&capturing_callback).iter().any(|finding| finding.place == "_1"));
        assert_eq!(check(&capturing_callback.replace("_3: Owner", "_3: &Owner")), []);
    }
}

#[test]
fn option_probes_return_a_variant_or_the_whole_callback_result() {
    for (method, output, body) in [
        ("map", "Owner", "_0 = move _1;"),
        (
            "and_then",
            "std::option::Option<Owner>",
            "_0 = Option::<Owner>::Some(move _1);",
        ),
    ] {
        let text = format!("\
fn pass(_1: Owner) -> {output} {{
    let mut _0: {output};
    bb0: {{
        {body}
        return;
    }}
}}
fn adapt(_1: std::option::Option<Owner>) -> std::option::Option<Owner> {{
    let mut _0: std::option::Option<Owner>;
    bb0: {{
        _0 = Option::<Owner>::{method}::<Owner, fn(Owner) -> {output} {{pass}}>(move _1, pass) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}");
        let policy = "owned = ['Owner']";
        let mir = Mir::parse(&text).unwrap();
        assert_eq!(scan(&mir, policy, ScanMode::WholeCrate, false).unwrap().len(), 1);
        assert_eq!(scan_probed(&mir, policy, ADAPTER_MIR), []);
        let lost = text.replace(body, "drop(_1) -> [return: bb1, unwind continue];\n    }\n    bb1: {");
        let findings = scan_probed(&Mir::parse(&lost).unwrap(), policy, ADAPTER_MIR);
        assert_eq!(findings.len(), 1);
        assert_eq!((&*findings[0].function, &*findings[0].operation), ("pass", "drop"));
    }
}

#[test]
fn probed_drops_of_callback_results_still_require_cleanup() {
    // An otherwise identical probe explicitly drops the callback result and returns None.
    let probe = ADAPTER_MIR.replace(
        "_0 = Option::<U>::Some(move _6);\n        goto -> bb1;",
        "_0 = Option::<U>::None;\n        drop(_6) -> [return: bb1, unwind continue];",
    );
    assert_ne!(probe, ADAPTER_MIR);
    let text = "fn adapt(_1: std::option::Option<Owner>) -> Option<Owner> {
    let mut _0: std::option::Option<Owner>;
    bb0: {
        _0 = Option::<Owner>::map::<Owner, fn(Owner) -> Owner {pass}>(move _1, pass) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}
fn pass(_1: Owner) -> Owner {
    let mut _0: Owner;
    bb0: {
        _0 = move _1;
        return;
    }
}";
    let mir = Mir::parse(text).unwrap();
    let policy = "owned = ['Owner']";
    assert_eq!(scan_probed(&mir, policy, ADAPTER_MIR), []);
    assert_eq!(scan_probed(&mir, policy, &probe).len(), 1);
}

#[test]
fn rejects_adapters_with_unproved_effects() {
    for mir in [
        ADAPTER_MIR.replace(" (inlined Result::<T, E>::map::<U, F>)", ""),
        ADAPTER_MIR.replace("drop(_3) -> [return: bb1, unwind continue];", "goto -> bb1;"),
        ADAPTER_MIR.replace("move _7, move _8)", "move _7, move _3)"),
        ADAPTER_MIR.replace(
            "_0 = Result::<U, E>::Err(copy _9);",
            "_0 = Result::<U, E>::Err(const E);",
        ),
    ] {
        assert!(AdapterProbes::from_mir(&Mir::parse(&mir).unwrap()).is_err());
    }
}

#[test]
fn map_err_moves_an_opaque_error_into_the_returned_variant() {
    let text = r"
fn Wrapped::Source(_1: Opaque) -> Wrapped {
    let mut _0: errors::Wrapped;
    bb0: {
        _0 = Wrapped::Source(move _1);
        return;
    }
}
fn adapt(_1: std::result::Result<Owner, Opaque>) -> std::result::Result<Owner, errors::Wrapped> {
    let mut _0: std::result::Result<Owner, errors::Wrapped>;
    bb0: {
        _0 = Result::<Owner, Opaque>::map_err::<Wrapped, fn(Opaque) -> Wrapped {Wrapped::Source}>(move _1, Wrapped::Source) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}";
    let scan_ops = |text: &str| {
        scan_probed(
            &Mir::parse(text).unwrap(),
            "owned = ['Owner', 'errors::Wrapped']",
            ADAPTER_MIR,
        )
        .into_iter()
        .map(|f| (f.function, f.operation))
        .collect::<Vec<_>>()
    };
    assert_eq!(scan_ops(text), []);
    for bad in [
        text.replace("fn Wrapped::Source", "fn Other::Source"),
        text.replace("Result::<Owner, Opaque>", "Result::<Owner, Other>"),
        text.replace("Result<Owner, errors::Wrapped>", "Result<Other, errors::Wrapped>"),
        text.replace("fn(Opaque) -> Wrapped {", "fn(Other) -> Wrapped {"),
        text.replace("move _1, Wrapped::Source)", "move _1, other::Wrapped::Source)"),
        format!("{text}\n{}", text.split("fn adapt").next().unwrap()),
    ] {
        assert!(
            matches!(scan_ops(&bad).as_slice(), [(f, op)] if f == "adapt" && op.starts_with("unmodeled call ")),
            "{bad}"
        );
    }
    let bad_mapper = text.replace("Opaque", "Owner").replace(
        "_0 = Wrapped::Source(move _1);",
        "drop(_1) -> [return: bb1, unwind continue];\n    }\n    bb1: {\n        _0 = Wrapped::Empty;",
    );
    // The concrete mapper accepts an owner, so its body reports the discard.
    assert_eq!(scan_ops(&bad_mapper), [("Wrapped::Source".into(), "drop".into())]);
}

#[test]
fn enum_layout_distinguishes_unit_variants_from_payloads() {
    let root = tempdir().unwrap();
    let src = root.path().join("crates/monty/src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("lib.rs"),
        "pub(crate) enum Choice {\n    Pending(Value),\n    Finished,\n}\n",
    )
    .unwrap();
    let text = r"
fn Choice::drop_with(_1: Choice, _2: &mut ()) -> () {
    bb0: {
        return;
    }
}
fn caller(_1: Choice) -> () {
    let _2: isize;
    bb0: {
        _2 = discriminant(_1);
        switchInt(copy _2) -> [1: bb1, otherwise: bb2];
    }
    bb1: {
        drop(_1) -> [return: bb2, unwind continue];
    }
    bb2: {
        return;
    }
}";
    for (case, expected) in [("1: bb1", 0), ("0: bb1", 1)] {
        fs::write(root.path().join("test.mir"), text.replace("1: bb1", case)).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_monty-refcount-lint"))
            .arg("test.mir")
            .current_dir(root.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2)); // The production contracts are absent from this fixture.
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .matches("may be dropped without `drop_with`")
                .count(),
            expected
        );
    }
}

#[test]
fn copying_a_heap_field_only_transfers_ownership_if_the_id_is_released() {
    let root = tempdir().unwrap();
    let src = root.path().join("crates/monty/src");
    fs::create_dir_all(&src).unwrap();
    let declaration = "pub(crate) enum Lease {\n    Empty,\n    Held { count: i64, id: HeapId },\n}\n";
    let text = r"
fn lease::<impl at lease.rs:8:1: 8:30>::drop_with(_1: Lease, _2: &mut Context) -> () {
    let mut _0: ();
    let mut _3: isize;
    let _4: heap::HeapId;
    let _5: ();
    let mut _6: value::Value;
    bb0: {
        _3 = discriminant(_1);
        switchInt(move _3) -> [0: bb2, 1: bb1, otherwise: bb3];
    }
    bb1: {
        _4 = copy ((_1 as Held).1: heap::HeapId);
        _6 = value::Value::Ref(copy _4);
        _5 = value::Value::drop_with::<Context>(move _6, copy _2) -> [return: bb2, unwind continue];
    }
    bb2: {
        return;
    }
    bb3: {
        unreachable;
    }
}";
    let check = |declaration: &str, text: &str, expected| {
        fs::write(src.join("lease.rs"), declaration).unwrap();
        fs::write(root.path().join("test.mir"), text).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_monty-refcount-lint"))
            .arg("test.mir")
            .current_dir(root.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2)); // The production contracts are absent from this fixture.
        let report = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            report.matches("(`Lease`) may still own a cleanup obligation").count(),
            expected,
            "{report}"
        );
    };
    check(declaration, text, 0);
    for bad in [
        text.replace(
            "value::Value::Ref(copy _4)",
            "value::Value::Ref(const heap::HeapId(7_usize))",
        ),
        text.replace(
            "_5 = value::Value::drop_with::<Context>(move _6, copy _2) -> [return: bb2, unwind continue];",
            "goto -> bb2;",
        ),
        text.replace("0: bb2, 1: bb1", "0: bb2, 1: bb2"),
    ] {
        check(declaration, &bad, 1);
    }
    let direct = text.replace(
        "_6 = value::Value::Ref(copy _4);\n        _5 = value::Value::drop_with::<Context>(move _6, copy _2)",
        "_5 = <Context as ContainsHeap>::dec_ref(copy _2, copy _4)",
    );
    check(declaration, &direct, 0);
    check(declaration, &direct.replace("ContainsHeap", "Unrelated"), 1);
    check(
        declaration,
        &direct.replace("copy _4)", "const heap::HeapId(7_usize))"),
        1,
    );
    for extra in ["extra: Value", "extra: HeapId"] {
        let with_extra = declaration.replace("count: i64", extra);
        check(&with_extra, text, 1);
        check(&with_extra, &direct, 1);
    }

    let newtype_release = r"
fn lease::<impl at lease.rs:8:1: 8:30>::drop_with(_1: Lease, _2: &mut Context) -> () {
    let mut _0: ();
    bb0: {
        _0 = <Context as ContainsHeap>::dec_ref(copy _2, copy (_1.0: heap::HeapId)) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}";
    let constructor = r"
fn Lease(_1: HeapId) -> Lease {
    let mut _0: lease::Lease;
    bb0: {
        _0 = Lease(move _1);
        return;
    }
}";
    check("", newtype_release, 1);
    check("", &format!("{newtype_release}\n{constructor}"), 0);
}

#[test]
fn only_the_ref_arm_owes_cleanup_with_or_without_rust_drop_glue() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("crates/monty/src");
    fs::create_dir_all(&src).unwrap();
    for glue in [false, true] {
        let mut definition =
            "type HeapId = u32;\npub(crate) enum Value {\n    None,\n    Undefined,\n    Ref(HeapId),\n}\n".to_owned();
        if glue {
            definition.push_str("impl Drop for Value { fn drop(&mut self) {} }");
        }
        definition.push_str("impl Value { fn drop_with(self) { std::process::abort() } }");
        fs::write(src.join("value.rs"), definition).unwrap();
        for (arm, expected) in [("Some(v)", 0), ("None", 1)] {
            let source = r"
mod value;
use value::Value;

fn check(input: Option<Value>) -> Option<Value> {
    let v = input?;
    match v {
        Value::Ref(id) => { std::hint::black_box(id); ARM },
        _ => None,
    }
}";
            fs::write(src.join("lib.rs"), source.replace("ARM", arm)).unwrap();
            assert!(
                Command::new("rustc")
                    .current_dir(dir.path())
                    .args([
                        "--edition=2024",
                        "--crate-type=lib",
                        "-Awarnings",
                        "--emit=mir=test.mir",
                        "crates/monty/src/lib.rs"
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
            let output = Command::new(env!("CARGO_BIN_EXE_monty-refcount-lint"))
                .arg("test.mir")
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2)); // Production contracts not used in this fixture.
            let report = String::from_utf8(output.stdout).unwrap();
            let losses: Vec<_> = report
                .lines()
                .filter(|line| line.starts_with("error[refcount]") && !line.contains("unmatched refcount policy entry"))
                .collect();
            assert_eq!(losses.len(), expected, "{losses:?}");
            if let [loss] = losses.as_slice() {
                assert!(
                    loss.contains(if glue { "may be dropped" } else { "may still own" }),
                    "{loss}"
                );
            }
        }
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
            .iter()
            .filter(|f| f.operation == "drop")
            .count()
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
            .filter(|f| f.operation == "drop")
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
fn resolves_pyattrs_handlers_without_waiving_drops_in_their_bodies() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("handlers.rs");
    for (attribute, trait_name, resolves) in [
        ("#[pyattrs]", "PyAttrs", true),
        (
            "#[pyattrs(pytrait_adapters(\n    __len__,\n    __iter__\n))]",
            "PyAttrs",
            true,
        ),
        ("#[monty_macros::pyattrs(pytrait_adapters(__len__))]", "PyAttrs", true),
        ("#[other::pyattrs(pytrait_adapters(__len__))]", "PyAttrs", false),
        ("#[pyattrs(pytrait_adapters(__len__))]", "OtherTrait", false),
    ] {
        fs::write(&path, format!("{attribute}\nimpl {trait_name} for Methods {{\n}}\n")).unwrap();
        let end_line = attribute.lines().count();
        let end_col = attribute.lines().last().unwrap().len() + 1;
        let handler = format!("<impl at {}:1:1: {end_line}:{end_col}>::handle", path.display());
        let text = format!(
            "fn {handler}(_1: &Receiver, _2: ArgValues) -> () {{
    bb0: {{
        drop(_2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}
fn dispatch(_1: &Receiver, _2: ArgValues) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = Methods::handle(copy _1, move _2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
        );
        let mir = Mir::parse(&text).unwrap();
        let findings = scan(&mir, "owned = ['ArgValues']", ScanMode::WholeCrate, false).unwrap();
        let sites: Vec<_> = findings
            .iter()
            .map(|f| (f.function.as_str(), f.operation.as_str()))
            .collect();
        let mut expected = vec![(handler.as_str(), "drop")];
        if !resolves {
            expected.push(("dispatch", "unmodeled call Methods::handle"));
        }
        assert_eq!(sites, expected, "{attribute} on {trait_name}");
    }
}

#[test]
fn trait_defaults_forward_to_checked_parameters_not_just_matching_method_names() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("dispatch.rs");
    let check = |visibility: &str, (target, receiver): (&str, &str), override_ty: &str, trait_path: &str| {
        fs::write(&path, format!("{visibility}trait Handle {{ fn handle(&self, args: ArgValues) {{ args.release() }} }}\nimpl Handle for Other {{}}\n")).unwrap();
        let path = path.display();
        let text = format!(
            "fn Handle::handle(_1: &Self, _2: ArgValues) -> () {{
    bb0: {{
        drop(_2) -> [return: bb1, unwind continue]; // scope 0 at {path}:1:55: 1:59
    }}
    bb1: {{
        return;
    }}
}}
fn <impl at {path}:2:1: 2:22>::handle(_1: &Other, _2: {override_ty}) -> () {{
    bb0: {{
        drop(_2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}
fn dispatch(_1: &{receiver}, _2: ArgValues) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = <{target} as {trait_path}>::handle(copy _1, move _2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
        );
        let mir = Mir::parse(&text).unwrap();
        let findings = scan(&mir, "owned = ['ArgValues']", ScanMode::WholeCrate, false).unwrap();
        (
            findings.iter().any(|f| f.function == "dispatch"),
            findings.iter().filter(|f| f.operation == "drop").count(),
        )
    };
    for receiver in ["Inherited", "Other", "Self"] {
        assert_eq!(check("", (receiver, receiver), "ArgValues", "Handle"), (false, 2));
    }
    // A possibly selected override with an untracked parameter cannot discharge the caller.
    assert_eq!(check("", ("Self", "Self"), "T", "Handle"), (true, 1));
    assert_eq!(check("pub ", ("Self", "Self"), "ArgValues", "Handle"), (true, 2));
    assert_eq!(
        check("", ("Inherited", "Inherited"), "ArgValues", "elsewhere::Handle"),
        (true, 2)
    );
    assert_eq!(
        check("", ("Wrapper<A>", "Wrapper<B>"), "ArgValues", "Handle"),
        (true, 2)
    );
}

#[test]
fn default_receiver_loan_requires_direct_forwarding_to_a_checked_impl() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("loan.rs");
    fs::write(
        &path,
        "trait Loan {\nfn read(&mut self, item: Owner);\nfn lend(&mut self, item: Owner) { self.read(item) }\n}\nimpl Loan for Owner {}\n",
    )
    .unwrap();
    let check = |callee: &str, extra_use: &str, implementation: &str, result: &str| {
        let path = path.display();
        let text = format!(
            "fn Loan::lend(_1: &mut Self, _2: Owner) -> () {{
    let mut _0: ();
    bb0: {{
        {extra_use}
        _0 = {callee}(copy _1, move _2) -> [return: bb1, unwind continue]; // scope 0 at {path}:3:37: 3:52
    }}
    bb1: {{
        return;
    }}
}}
fn <impl at {path}:5:1: 5:20>::read(_1: &mut {implementation}, _2: Owner) -> {result} {{
    bb0: {{
        return;
    }}
}}
fn dispatch(_1: &mut Owner, _2: Owner) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = <Owner as Loan>::lend(copy _1, move _2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
        );
        let mir = Mir::parse(&text).unwrap();
        scan(&mir, "owned = ['Owner']", ScanMode::WholeCrate, false)
            .unwrap()
            .iter()
            .any(|f| f.function == "dispatch")
    };
    let required = "<Self as Loan>::read";
    assert!(!check(required, "", "Owner", "()"));
    assert!(check(required, "_3 = copy _1;", "Owner", "()"));
    assert!(check(required, "", "T", "()"));
    assert!(check(required, "", "Owner", "&mut Owner"));
    assert!(check("<Self as Other>::read", "", "Owner", "()"));
    let source = fs::read_to_string(&path)
        .unwrap()
        .replace("fn read(&mut self,", "fn read<'a>(&'a mut self,");
    fs::write(&path, source).unwrap();
    assert!(check(required, "", "Owner", "()"));
}

#[test]
fn panicking_result_methods_transfer_only_the_success_arm() {
    let check = |method: &str, error: &str, method_error: &str, output: &str, unwind: bool| {
        let message = if method == "expect" { ", const \"ok\"" } else { "" };
        let text = format!(
            "fn caller(_1: std::result::Result<Owner, {error}>) -> {output} {{
    let mut _0: {output};
    bb0: {{
        _0 = Result::<Owner, {method_error}>::{method}(move _1{message}) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
        );
        scan(
            &Mir::parse(&text).unwrap(),
            "owned = ['Owner']",
            ScanMode::WholeCrate,
            unwind,
        )
        .unwrap()
        .into_iter()
        .map(|f| (f.operation, f.unknown_type))
        .collect::<Vec<_>>()
    };
    for method in ["unwrap", "expect"] {
        for err in ["u8", "std::marker::PhantomData<Owner>", "Opaque", "Owner"] {
            assert_eq!(check(method, err, err, "Owner", false), []);
        }
        assert_eq!(check(method, "u8", "u8", "Owner", true), []);
        for (err, callee, output, unwind, unknown) in [
            ("Opaque", "Opaque", "Owner", true, Some("Opaque")),
            ("Owner", "Owner", "Owner", true, None),
            ("u8", "u16", "Owner", false, None),
            ("u8", "u8", "(Owner, Owner)", false, None),
        ] {
            assert_eq!(
                check(method, err, callee, output, unwind),
                [(
                    format!("unmodeled call Result::<Owner, {callee}>::{method}"),
                    unknown.map(str::to_owned)
                )]
            );
        }
    }
}

#[test]
fn normally_discarded_errors_need_an_exact_plain_proof() {
    let text = "fn adapt(_1: std::result::Result<Owner, dep::Error>) -> std::result::Result<Owner, ()> {
    let mut _0: std::result::Result<Owner, ()>;
    bb0: {
        _0 = Result::<Owner, Error>::map_err::<(), fn(Error) -> () {forget_error}>(move _1, forget_error) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}";
    let audit = "owned = ['Owner']\n[plain]\n'dep::Error' = 'Only a host string.'";
    let check = |text: &str, policy: &str| scan_probed(&Mir::parse(text).unwrap(), policy, ADAPTER_MIR);
    for text in [
        text.to_owned(),
        text.replace("std::result::Result<Owner, ()>", "std::option::Option<Owner>")
            .replace(
                "map_err::<(), fn(Error) -> () {forget_error}>(move _1, forget_error)",
                "ok(move _1)",
            ),
    ] {
        let found = check(&text, "owned = ['Owner']");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].unknown_type.as_deref(), Some("dep::Error"));
        assert_eq!(check(&text, audit), []);
        assert_eq!(check(&text.replace("dep::Error", "other::Error"), audit).len(), 1);
    }
    assert_eq!(check(&text.replace("std::result::Result", "Result"), audit).len(), 1);
    let thrown_away = text
        .replace("fn adapt", "fn lose")
        .replace("-> std::result::Result<Owner, ()> {", "-> () {")
        .replace("_0", "_2")
        .replace(
            "        return;",
            "        drop(_2) -> [return: bb2, unwind continue];\n    }\n    bb2: {\n        return;",
        );
    let findings = check(&thrown_away, audit);
    assert_eq!(findings.len(), 1);
    assert_eq!(
        (&*findings[0].operation, &*findings[0].ty),
        ("drop", "std::result::Result<Owner, ()>")
    );
    let lost_success = thrown_away
        .replace("let mut _2: std::result::Result<Owner, ()>;", "let mut _2: Owner;")
        .replace(
            "map_err::<(), fn(Error) -> () {forget_error}>(move _1, forget_error)",
            "expect(move _1, const \"checked\")",
        );
    let findings = check(&lost_success, "owned = ['Owner']");
    assert_eq!(findings.len(), 1);
    assert_eq!((&*findings[0].operation, &*findings[0].ty), ("drop", "Owner"));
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
fn with_loan(_1: &'a mut Owner, _2: Owner) -> () {
    let mut _0: ();
    bb0: {
        drop(_2) -> [return: bb1, unwind continue];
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
fn handoff(_1: Owner, _2: Owner, _3: Owner, _4: &'a mut Owner, _5: Owner) -> () {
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
        _0 = with_loan(move _4, move _5) -> [return: bb4, unwind continue];
    }
    bb4: {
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
            ("Owner::drop_with", "abandon"),
            ("concrete", "drop"),
            ("with_loan", "drop"),
            ("handoff", "unmodeled call generic::<Owner>"),
            ("handoff", "unmodeled call unknown"),
        ]
    );
}
