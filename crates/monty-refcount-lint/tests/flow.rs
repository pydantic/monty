use std::fmt::Write;

use monty_refcount_lint::{Mir, scalar_reachability};

#[test]
fn tracks_scalar_copies_and_ignores_cleanup_blocks() {
    let mir = Mir::parse(
        "fn example() -> () {
    bb0: {
        _1 = const true;
        _2 = copy _1;
        switchInt(move _2) -> [1: bb1, otherwise: bb2];
    }
    bb1: {
        drop(_3) -> [return: bb3, unwind: bb4];
    }
    bb2: {
        return;
    }
    bb3: {
        return;
    }
    bb4 (cleanup): {
        resume;
    }
}",
    )
    .unwrap();
    assert_eq!(scalar_reachability(&mir, &mir.bodies[0]), Some(vec![0, 1, 3]));
}

#[test]
fn drops_facts_after_opaque_calls_and_projected_writes() {
    for write in [
        "_3 = external(copy _2) -> [return: bb1, unwind continue];",
        "(*_2) = const false;\n        goto -> bb1;",
    ] {
        let source = format!(
            "fn example() -> () {{
    bb0: {{
        _2 = &mut _1;
        _1 = const true;
        {write}
    }}
    bb1: {{
        switchInt(move _1) -> [1: bb2, otherwise: bb3];
    }}
    bb2: {{
        return;
    }}
    bb3: {{
        return;
    }}
}}"
        );
        let mir = Mir::parse(&source).unwrap();
        assert_eq!(scalar_reachability(&mir, &mir.bodies[0]), Some(vec![0, 1, 2, 3]));
    }
}

#[test]
fn retains_excluded_cases_across_a_loop() {
    let mir = Mir::parse(
        "fn example() -> () {
    bb0: {
        switchInt(copy _1) -> [1: bb1, otherwise: bb2];
    }
    bb1: {
        return;
    }
    bb2: {
        switchInt(copy _1) -> [1: bb3, otherwise: bb2];
    }
    bb3: {
        return;
    }
}",
    )
    .unwrap();
    assert_eq!(scalar_reachability(&mir, &mir.bodies[0]), Some(vec![0, 1, 2]));
}

#[test]
fn widening_keeps_only_facts_common_to_every_incoming_state() {
    let mut source = String::from("fn example() -> () {\n    bb0: {\n        switchInt(copy _1) -> [");
    for block in 1..=13 {
        write!(source, "{block}: bb{block}, ").unwrap();
    }
    source.push_str("otherwise: bb14];\n    }\n");
    for block in 1..=14 {
        writeln!(
            source,
            "    bb{block}: {{\n        _2 = const {block}_u32;\n        _3 = const true;\n        goto -> bb15;\n    }}"
        )
        .unwrap();
    }
    source.push_str(
        "    bb15: {
        switchInt(copy _3) -> [1: bb16, otherwise: bb18];
    }
    bb16: {
        switchInt(copy _2) -> [15: bb17, otherwise: bb19];
    }
    bb17: {
        return;
    }
    bb18: {
        return;
    }
    bb19: {
        return;
    }
}",
    );
    let mir = Mir::parse(&source).unwrap();
    let expected = (0..=17).chain([19]).collect();
    assert_eq!(scalar_reachability(&mir, &mir.bodies[0]), Some(expected));
}

#[test]
fn recognizes_unbracketed_unwind_only_calls() {
    for target in ["unwind continue", "bb2"] {
        let source = format!(
            "fn example() -> () {{\n    let _1: !;\n    bb0: {{\n        _1 = fail() -> {target};\n    }}\n    bb1: {{\n        return;\n    }}\n    bb2 (cleanup): {{\n        resume;\n    }}\n}}"
        );
        let mir = Mir::parse(&source).unwrap();
        assert_eq!(scalar_reachability(&mir, &mir.bodies[0]), Some(vec![0]));
        if target == "bb2" {
            let mistyped = source.replace("let _1: !", "let _1: ()");
            let mir = Mir::parse(&mistyped).unwrap();
            assert_eq!(scalar_reachability(&mir, &mir.bodies[0]), None);
        }
    }
}

#[test]
fn unsupported_control_flow_is_not_reported_as_an_unreachable_block() {
    for tail in ["goto -> bb9;", "unknown() -> [future edge];"] {
        let source = format!("fn example() -> () {{\n    bb0: {{\n        {tail}\n    }}\n}}");
        let mir = Mir::parse(&source).unwrap();
        assert_eq!(scalar_reachability(&mir, &mir.bodies[0]), None);
    }
}
