use std::fmt::Write;

use monty_refcount_lint::{Mir, ScanMode, scan};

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
    assert_eq!(findings.iter().map(|f| f.block.as_str()).collect::<Vec<_>>(), ["bb18"]);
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
        let spans: Vec<_> = findings.iter().map(|f| mir.source_span(f.line).unwrap()).collect();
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
        assert_eq!(findings.len(), usize::from(reports_drop), "{terminator}: {findings:?}");
    }
}
