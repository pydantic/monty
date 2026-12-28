use std::fs;

use monty_refcount_lint::{AdapterProbes, Finding, Mir, ScanMode, scan, scan_with_probes};
use tempfile::tempdir;

// Emitted from probes.rs by the pinned nightly, using the Makefile flags.
const ADAPTER_MIR: &str = include_str!("../fixtures/std_adapters.mir");

fn scan_probed(mir: &Mir<'_>, policy: &str, probe_mir: &str) -> Vec<Finding> {
    let probes = AdapterProbes::from_mir(&Mir::parse(probe_mir).unwrap()).unwrap();
    scan_with_probes(mir, policy, ScanMode::WholeCrate, false, &probes)
        .unwrap()
        .0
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
