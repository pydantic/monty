use monty_refcount_lint::{Mir, ScanMode, scan};

#[test]
fn detached_visitor_requires_known_calls_and_a_proven_origin_on_every_path() {
    let text = r"
fn Owner::drop_with(_1: Owner) -> () {
    let mut _0: ();
    bb0: {
        return;
    }
}
fn snapshots::_::<impl at src.rs:1:1: 1:2>::deserialize::<impl at src.rs:1:1: 1:2>::visit_map(_1: <Owner as snapshots::_::_serde::Deserialize<'_>>::__Visitor<'_>, _2: __A) -> () {
    let mut _0: ();
    let mut _3: Result<Owner, Error>;
    let mut _4: bool;
    let mut _5: Owner;
    bb0: {
        switchInt(copy _4) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        _5 = Owner::Empty;
        _3 = Result::<Owner, Error>::Ok(move _5);
        goto -> bb3;
    }
    bb2: {
        _3 = <__A as MapAccess<'_>>::next_value::<Owner>(move _2) -> [return: bb3, unwind continue];
    }
    bb3: {
        drop(_3) -> [return: bb4, unwind continue];
    }
    bb4: {
        return;
    }
}";
    let policy = "owned = ['Owner']";
    let check = |text| {
        let mir = Mir::parse(text).unwrap();
        let found = scan(&mir, policy, ScanMode::WholeCrate, false).unwrap();
        found
            .into_iter()
            .find(|finding| finding.operation == "drop")
            .is_none_or(|finding| finding.detached)
    };
    assert!(!check(text));
    let both_detached = text.replace("Owner::Empty", "const Owner::Empty");
    assert!(check(&both_detached));
    // `_5` is initialized on only one incoming edge. Its write, not its value at the join,
    // must have detached provenance before the linear pass can omit an obligation.
    let loss = |text: &str| {
        let text = text.replace(
            "_3 = Result::<Owner, Error>::Ok(move _5);",
            "_3 = const Result::<Owner, Error>::Err(Error);",
        );
        scan(
            &Mir::parse(&text).unwrap(),
            "owned = ['Owner']",
            ScanMode::WholeCrate,
            false,
        )
        .unwrap()
        .into_iter()
        .any(|f| f.place == "_5" && f.operation == "abandon" && !f.detached)
    };
    assert!(loss(text));
    assert!(!loss(&both_detached));
    let unknown_call = both_detached.replace(
        "<__A as MapAccess<'_>>::next_value::<Owner>",
        "custom::next_value::<Owner>",
    );
    assert!(!check(&unknown_call));
    let borrowed = both_detached
        .replace("drop(_3)", "drop((*_3))")
        .replace("_3: Result<Owner, Error>", "_3: &Result<Owner, Error>");
    assert!(!check(&borrowed));
}
