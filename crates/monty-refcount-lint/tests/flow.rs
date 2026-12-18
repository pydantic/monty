use std::{fmt::Write, slice::from_ref};

use monty_refcount_lint::{Mir, ScanMode, scan, scan_checked};

fn ticket_findings(text: &str) -> Vec<(String, String, String)> {
    scan(
        &Mir::parse(text).unwrap(),
        "owned = ['Ticket']\ncalls = ['release']",
        ScanMode::WholeCrate,
        false,
    )
    .unwrap()
    .into_iter()
    .map(|f| (f.block, f.operation, f.place))
    .collect()
}

#[test]
fn a_back_edge_can_bring_an_obligation_to_an_initially_empty_block() {
    let text = "fn example(_1: bool) -> () {
    let mut _0: ();
    let mut _2: Ticket;
    bb0: {
        goto -> bb1;
    }
    bb1: {
        switchInt(copy _1) -> [0: bb2, otherwise: bb3];
    }
    bb2: {
        _2 = make() -> [return: bb1, unwind continue];
    }
    bb3: {
        return;
    }
}";
    assert_eq!(
        ticket_findings(text),
        [
            ("bb2".into(), "abandon".into(), "_2".into()),
            ("bb3".into(), "abandon".into(), "_2".into())
        ]
    );
    let released = text
        .replace("make() -> [return: bb1", "make() -> [return: bb4")
        .replace(
            "    bb3: {",
            "    bb4: {\n        _0 = release(move _2) -> [return: bb1, unwind continue];\n    }\n    bb3: {",
        );
    assert_eq!(ticket_findings(&released), []);
}

#[test]
fn a_loan_is_not_a_transfer_and_a_loss_is_not_reported_twice() {
    let text = "fn example(_1: Ticket) -> () {
    let mut _0: ();
    let _2: &Ticket;
    bb0: {
        _2 = &_1;
        _0 = look(move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        StorageDead(_1);
        return;
    }
}";
    assert_eq!(ticket_findings(text), [("bb1".into(), "abandon".into(), "_1".into())]);
    let unknown = text.replace("look(move _2)", "unknown(move _1)");
    assert_eq!(
        ticket_findings(&unknown),
        [("bb0".into(), "unmodeled call unknown".into(), "_1".into())]
    );
    let dropped = text.replace("_0 = look(move _2)", "drop(_1)");
    assert_eq!(ticket_findings(&dropped), [("bb0".into(), "drop".into(), "_1".into())]);
    let literal = text
        .replace("let _2: &Ticket;", "let _2: (&str, bool);")
        .replace("_2 = &_1;", "_2 = (const \"move _1\", const true);");
    assert!(
        ticket_findings(&literal)
            .iter()
            .any(|(_, op, p)| op == "abandon" && p == "_1")
    );
    let invalid = text.replace("return: bb1", "return: bb9");
    assert_eq!(ticket_findings(&invalid)[0].1, "unmodeled obligation control flow");
}

#[test]
fn unknown_mutable_loan_preserves_the_callers_obligation() {
    let text = r"
fn example(_1: Ticket, _2: Ticket) -> () {
    let mut _0: ();
    let _3: &mut Ticket;
    bb0: {
        _3 = &mut _1;
        _0 = unknown(move _3, move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}";
    let by_value = ("bb0".into(), "unmodeled call unknown".into(), "_2".into());
    assert_eq!(
        ticket_findings(text),
        [("bb1".into(), "abandon".into(), "_1".into()), by_value.clone()]
    );
    let released = text.replace(
        "bb1: {\n        return;",
        "bb1: {\n        _0 = release(move _1) -> [return: bb2, unwind continue];\n    }\n    bb2: {\n        return;",
    );
    assert_eq!(ticket_findings(&released), from_ref(&by_value));
    let returned = text
        .replace("-> () {", "-> Ticket {")
        .replace("    let mut _0: ();", "    let mut _0: Ticket;\n    let _4: ();")
        .replace("_0 = unknown", "_4 = unknown")
        .replace("        return;", "        _0 = move _1;\n        return;");
    assert_eq!(ticket_findings(&returned), [by_value]);

    let initially_empty = r"
fn example() -> () {
    let mut _0: ();
    let mut _1: std::option::Option<Ticket>;
    let _2: &mut std::option::Option<Ticket>;
    bb0: {
        _1 = Option::<Ticket>::None;
        _2 = &mut _1;
        _0 = unknown(move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}";
    assert_eq!(
        ticket_findings(initially_empty),
        [("bb1".into(), "abandon".into(), "_1".into())]
    );
}

#[test]
fn moving_into_some_transfers_the_payload_but_reading_its_field_does_not() {
    let text = "fn example(_1: Ticket) -> () {
    let _2: Option<Ticket>;
    let _3: usize;
    bb0: {
        _2 = Option::<Ticket>::Some(move _1);
        _3 = copy (((_2 as Some).0: Ticket).0: usize);
        return;
    }
}";
    assert_eq!(ticket_findings(text), [("bb0".into(), "abandon".into(), "_2".into())]);
    let returned = text
        .replace(" -> () {", " -> Option<Ticket> {\n    let mut _0: Option<Ticket>;")
        .replace("        return;", "        _0 = move _2;\n        return;");
    assert_eq!(ticket_findings(&returned), []);
}

#[test]
fn unknown_error_payload_is_not_a_plain_discard() {
    let text = "fn example(_1: Result<Ticket, Opaque>) -> Result<Ticket, Opaque> {
    let mut _0: Result<Ticket, Opaque>;
    let _2: isize;
    bb0: {
        _2 = discriminant(_1);
        switchInt(move _2) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        _0 = move _1;
        return;
    }
    bb2: {
        drop(((_1 as Err).0: Opaque)) -> [return: bb3, unwind continue];
    }
    bb3: {
        _0 = replacement() -> [return: bb4, unwind continue];
    }
    bb4: {
        return;
    }
}";
    assert_eq!(
        ticket_findings(text),
        [("bb2".into(), "drop".into(), "((_1 as Err).0: Opaque)".into())]
    );
    assert_eq!(ticket_findings(&text.replace("Opaque", "u8")), []);

    let audit = "owned = ['Ticket']\n[plain]\n'dep::Error' = 'Only host strings.'";
    let check = |text: &str| scan_checked(&Mir::parse(text).unwrap(), audit, ScanMode::WholeCrate, false).unwrap();
    let qualified = text.replace("Opaque", "dep::Error");
    assert_eq!(check(&qualified), (vec![], vec![]));
    for ty in ["Error", "other::Error", "other::dep::Error", "dep::Error<Ticket>"] {
        let (found, invalid) = check(&text.replace("Opaque", ty));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].unknown_type.as_deref(), Some(ty));
        assert_eq!(invalid, ["unmatched refcount policy entry: plain: dep::Error"]);
    }
    let lost_ok = qualified.replace(
        "_0 = move _1;\n        return;",
        "drop(_1) -> [return: bb3, unwind continue];",
    );
    let (found, invalid) = check(&lost_ok);
    assert_eq!(invalid, Vec::<String>::new());
    assert_eq!(found.len(), 1);
    assert_eq!(
        (&*found[0].block, &*found[0].operation, &found[0].unknown_type),
        ("bb1", "drop", &None)
    );
}

#[test]
fn a_switch_on_an_old_discriminant_cannot_clear_the_new_owner() {
    let text = "fn example(_1: Option<Ticket>, _2: Ticket) -> Option<Ticket> {
    let mut _0: Option<Ticket>;
    let _3: isize;
    let _4: ();
    bb0: {
        _3 = discriminant(_1);
        _0 = move _1;
        _1 = Option::<Ticket>::Some(move _2);
        switchInt(move _3) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        return;
    }
    bb2: {
        _4 = release(move _1) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}";
    assert_eq!(ticket_findings(text), [("bb1".into(), "abandon".into(), "_1".into())]);
}

#[test]
fn widening_preserves_common_facts_without_hiding_a_possible_drop() {
    let mut text = String::from(
        "fn example(_1: usize, _2: Owner) -> () {\n    let _3: usize;\n    let _4: bool;\n    bb0: {\n        switchInt(copy _1) -> [",
    );
    for n in 1..=13 {
        write!(text, "{n}: bb{n}, ").unwrap();
    }
    text.push_str("otherwise: bb14];\n    }\n");
    for n in 1..=14 {
        writeln!(
            text,
            "    bb{n}: {{\n        _3 = const {n}_usize;\n        _4 = const true;\n        goto -> bb15;\n    }}"
        )
        .unwrap();
    }
    text.push_str(
        "    bb15: {
        switchInt(copy _4) -> [0: bb16, otherwise: bb17];
    }
    bb16: {
        drop(_2) -> [return: bb19, unwind continue];
    }
    bb17: {
        switchInt(copy _3) -> [14: bb18, otherwise: bb19];
    }
    bb18: {
        drop(_2) -> [return: bb19, unwind continue];
    }
    bb19: {
        return;
    }
}",
    );
    let mir = Mir::parse(&text).unwrap();
    let findings = scan(&mir, "owned = ['Owner']", ScanMode::WholeCrate, false).unwrap();
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.block.as_str(), f.operation.as_str()))
            .collect::<Vec<_>>(),
        [("bb18", "drop"), ("bb19", "abandon")]
    );
}

#[test]
fn projected_reborrow_preserves_the_payload_and_original_drop_sites() {
    for (rhs, expected_spans) in [
        ("Option::<Owner>::None", vec!["case.rs:9:1: 9:2"]),
        ("move _1", vec!["case.rs:5:1: 5:2", "case.rs:9:1: 9:2"]),
    ] {
        let text = format!(
            "fn first() -> () {{
    bb0: {{
        return;
    }}
}}
fn example(_1: Option<Owner>, _2: Owner) -> () {{
    let mut _3: Option<Owner>;
    let _4: &mut Option<Owner>;
    bb0: {{
        _3 = {rhs};
        _4 = &mut _3;
        drop((*_4)) -> [return: bb1, unwind: bb3]; // scope 0 at case.rs:5:1: 5:2
    }}
    bb1: {{
        drop(_2) -> [return: bb2, unwind: bb3]; // scope 0 at case.rs:9:1: 9:2
    }}
    bb2: {{
        return;
    }}
    bb3 (cleanup): {{
        resume;
    }}
}}"
        );
        let mir = Mir::parse(&text).unwrap();
        let findings = scan(&mir, "owned = ['Owner']", ScanMode::WholeCrate, false).unwrap();
        let mut spans: Vec<_> = findings
            .iter()
            .filter(|f| f.operation == "drop")
            .map(|f| mir.source_span(f.line).unwrap())
            .collect();
        spans.sort_unstable();
        assert_eq!(spans, expected_spans);
    }
}

#[test]
fn changing_the_index_invalidates_the_synthetic_element() {
    let index_mut = "<std::vec::Vec<value::Value> as IndexMut<usize>>::index_mut";
    for (change, expected) in [
        ("_0 = const ();", vec![]),
        ("_2 = copy _3;", vec!["element.rs:8:1: 8:2"]),
    ] {
        let text = format!(
            "fn element(_1: &mut std::vec::Vec<value::Value>, _2: usize, _3: usize) -> () {{
    let mut _0: ();
    let _4: &mut value::Value;
    let _5: &mut value::Value;
    bb0: {{
        _4 = {index_mut}(copy _1, copy _2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        (*_4) = value::Value::None;
        {change}
        _5 = {index_mut}(copy _1, copy _2) -> [return: bb2, unwind continue];
    }}
    bb2: {{
        drop((*_5)) -> [return: bb3, unwind continue]; // scope 0 at element.rs:8:1: 8:2
    }}
    bb3: {{
        return;
    }}
}}"
        );
        let mir = Mir::parse(&text).unwrap();
        let findings = scan(&mir, "owned = ['value::Value']", ScanMode::WholeCrate, false).unwrap();
        let drops: Vec<_> = findings
            .iter()
            .filter(|f| f.operation == "drop")
            .map(|f| mir.source_span(f.line).unwrap())
            .collect();
        assert_eq!(drops, expected);
    }
}

#[test]
fn receiver_postconditions_hold_on_every_return_and_replace_prior_facts() {
    let template = r"
fn Pair::change(_1: &mut Pair, _2: bool, _3: value::Value) -> () {
    bb0: {
        switchInt(copy _2) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        ((*_1).0: value::Value) = value::Value::None;
        goto -> bb2;
    }
    bb2: {
        ((*_1).1: value::Value) = move _3;
        return;
    }
}
fn caller(_1: Pair, _2: bool, _3: value::Value) -> () {
    let _4: &mut Pair;
    let _5: ();
    bb0: {
        (_1.1: value::Value) = value::Value::None;
        _4 = &mut _1;
        _5 = Pair::change(move _4, copy _2, move _3) -> [return: bb1, unwind continue];
    }
    bb1: {
        drop((_1.0: value::Value)) -> [return: bb2, unwind continue];
    }
    bb2: {
        drop((_1.1: value::Value)) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}";
    let drops = |text: &str| {
        scan(
            &Mir::parse(text).unwrap(),
            "owned = ['value::Value']",
            ScanMode::WholeCrate,
            false,
        )
        .unwrap()
        .into_iter()
        .filter(|f| f.function == "caller" && f.operation == "drop")
        .map(|f| f.place)
        .collect::<Vec<_>>()
    };
    assert_eq!(drops(template), ["(_1.0: value::Value)", "(_1.1: value::Value)"]);
    let always = template.replace("switchInt(copy _2) -> [0: bb1, otherwise: bb2];", "goto -> bb1;");
    assert_eq!(drops(&always), ["(_1.1: value::Value)"]);
    let rebound = always
        .replace("_3: value::Value) -> ()", "_3: value::Value, _6: &mut Pair) -> ()")
        .replace("copy _2, move _3)", "copy _2, move _3, move _6)")
        .replace("goto -> bb1;", "_1 = move _6;\n        goto -> bb1;");
    assert_eq!(drops(&rebound), ["(_1.0: value::Value)", "(_1.1: value::Value)"]);
    assert_eq!(
        drops(&always.replace(" = Pair::change(", " = Other::change(")),
        ["(_1.0: value::Value)", "(_1.1: value::Value)"]
    );
}

#[test]
fn returning_the_old_slot_into_a_sibling_invalidates_the_receiver() {
    let text = "fn exchange(_1: (Option<Owner>, Option<Owner>), _2: Owner) -> () {
    let _3: &mut Option<Owner>;
    bb0: {
        (_1.0: Option<Owner>) = Option::<Owner>::None;
        _3 = &mut (_1.0: Option<Owner>);
        (_1.1: Option<Owner>) = Option::<Owner>::replace(move _3, move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        drop((_1.0: Option<Owner>)) -> [return: bb2, unwind continue];
    }
    bb2: {
        return;
    }
}";
    let findings = scan(
        &Mir::parse(text).unwrap(),
        "owned = ['Owner']",
        ScanMode::WholeCrate,
        false,
    )
    .unwrap();
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.operation.as_str(), f.place.as_str()))
            .collect::<Vec<_>>(),
        [
            ("abandon", "_1"),
            ("abandon", "_1"),
            ("abandon", "_1"),
            ("drop", "(_1.0: Option<Owner>)")
        ]
    );
}

#[test]
fn unreachable_drops_require_a_known_control_flow_graph() {
    for (terminator, reports_drop) in [
        ("_2 = fail() -> unwind continue;", false),
        ("_2 = fail() -> bb2;", false),
        ("goto -> bb9;", true),
        ("unknown() -> [future edge];", true),
    ] {
        let text = format!(
            "fn example(_1: Owner) -> () {{
    let _2: !;
    bb0: {{
        {terminator}
    }}
    bb1: {{
        drop(_1) -> [return: bb3, unwind continue];
    }}
    bb2 (cleanup): {{
        resume;
    }}
    bb3: {{
        return;
    }}
}}"
        );
        let mir = Mir::parse(&text).unwrap();
        let findings = scan(&mir, "owned = ['Owner']", ScanMode::WholeCrate, false).unwrap();
        let operations: Vec<_> = findings.iter().map(|f| f.operation.as_str()).collect();
        if reports_drop {
            assert_eq!(
                operations,
                ["unmodeled obligation control flow", "drop"],
                "{terminator}"
            );
        } else {
            assert!(operations.is_empty(), "{terminator}: {findings:?}");
        }
    }
}
