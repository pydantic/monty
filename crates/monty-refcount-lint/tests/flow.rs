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
