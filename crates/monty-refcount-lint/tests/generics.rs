use std::fs;

use monty_refcount_lint::{Mir, ScanMode, scan, scan_checked};
use tempfile::tempdir;

fn operations(text: &str) -> Vec<(String, String)> {
    scan(
        &Mir::parse(text).unwrap(),
        "owned = ['NewOwner']\ncalls = ['release']",
        ScanMode::WholeCrate,
        false,
    )
    .unwrap()
    .into_iter()
    .map(|f| (f.function, f.operation))
    .collect()
}

#[test]
fn default_checks_the_contents_of_a_mutable_loan_once() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("slot.rs");
    fs::write(
        &path,
        "trait Slot { fn put(slot: &mut Option<Self>, item: Self) { todo!() } }",
    )
    .unwrap();
    let span = format!("scope 0 at {}:1:60: 1:67", path.display());
    let body = format!(
        "fn Slot::put(_1: &mut Option<Self>, _2: Self) -> () {{
    let mut _0: ();
    let _3: Option<Self>;
    bb0: {{
        _3 = Option::<Self>::replace(copy _1, move _2) -> [return: bb1, unwind continue]; // {span}
    }}
    bb1: {{
        _0 = release(move _3) -> [return: bb2, unwind continue];
    }}
    bb2: {{
        return;
    }}
}}"
    );
    let caller = |name, ty| {
        format!(
            "fn {name}(_1: &mut Option<{ty}>, _2: {ty}) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = <{ty} as Slot>::put(copy _1, move _2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
        )
    };
    let calls = [
        caller("first", "NewOwner"),
        caller("second", "NewOwner"),
        caller("primitive", "u8"),
    ]
    .join("\n");
    assert_eq!(operations(&format!("{body}\n{calls}")), []);
    let broken = body
        .replace("_3 = Option::<Self>::replace(copy _1, move _2)", "drop((*_1))")
        .replace(
            "_0 = release(move _3) -> [return: bb2, unwind continue];",
            "(*_1) = Option::<Self>::Some(move _2);\n        goto -> bb2;",
        );
    assert_eq!(
        operations(&format!("{broken}\n{calls}")),
        [("Slot::put".into(), "drop".into())]
    );
    let two_owners = format!("{broken}\n{calls}\n{}", caller("third", "Option<NewOwner>"));
    let findings = scan(
        &Mir::parse(&two_owners).unwrap(),
        "owned = ['NewOwner']",
        ScanMode::WholeCrate,
        false,
    )
    .unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!((&*findings[0].place, &*findings[0].ty), ("(*_1)", "Option<Self>"));
    let changed = format!(
        "{body}\nfn after(_1: NewOwner) -> () {{
    let mut _0: ();
    let mut _2: Option<NewOwner>;
    let _3: &mut Option<NewOwner>;
    let _4: &mut Option<NewOwner>;
    bb0: {{
        _2 = Option::<NewOwner>::None;
        _3 = &mut _2;
        _4 = copy _3;
        _0 = <NewOwner as Slot>::put(move _4, move _1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        drop(_2) -> [return: bb2, unwind continue];
    }}
    bb2: {{
        return;
    }}
}}"
    );
    assert_eq!(operations(&changed), [("after".into(), "drop".into())]);
    let nested = format!("{body}\n{calls}").replace("release(move _3)", "<Self as Handler>::consume(move _3)");
    assert_eq!(
        operations(&nested),
        [("Slot::put".into(), "unmodeled call <Self as Handler>::consume".into())]
    );
    assert_eq!(
        scan_checked(
            &Mir::parse(&nested).unwrap(),
            "owned = ['NewOwner']\ncalls = ['<NewOwner as Handler>::consume']",
            ScanMode::WholeCrate,
            false
        )
        .unwrap(),
        (vec![], vec![])
    );
    let unknown = caller("first", "NewOwner").replace("as Slot", "as Missing");
    let unresolved = (
        "first".to_owned(),
        "unmodeled call <NewOwner as Missing>::put".to_owned(),
    );
    assert_eq!(operations(&format!("{body}\n{unknown}")), [unresolved]);
}

#[test]
fn specialized_result_checks_the_active_payload() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("result.rs");
    let decl = "fn consume<Element>(result: Result<Element, u8>)";
    fs::write(&path, format!("{decl} {{ todo!() }}")).unwrap();
    let text = format!(
        "fn consume(_1: std::result::Result<Element, u8>) -> () {{
    let mut _0: (); // return place in scope 0 at {}:1:{col}: 1:{col}
    let _2: isize;
    let _3: Element;
    bb0: {{
        _2 = discriminant(_1);
        switchInt(move _2) -> [0: bb1, 1: bb2, otherwise: bb4];
    }}
    bb1: {{
        _3 = move ((_1 as Ok).0: Element);
        _0 = release(move _3) -> [return: bb3, unwind continue];
    }}
    bb2: {{
        drop(_1) -> [return: bb3, unwind continue];
    }}
    bb3: {{
        return;
    }}
    bb4: {{
        unreachable;
    }}
}}
fn caller(_1: std::result::Result<NewOwner, u8>) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = consume::<NewOwner>(move _1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}",
        path.display(),
        col = decl.len() + 1
    );
    assert_eq!(operations(&text), []);
    for broken in [
        text.replace("_0 = release(move _3)", "drop(_3)"),
        text.replace(", u8>", ", NewOwner>"),
    ] {
        assert_eq!(operations(&broken), [("consume".into(), "drop".into())]);
    }
}

#[test]
fn factory_result_is_checked_without_an_incoming_owner() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("factory.rs");
    let decl = "fn produce<T>(make: fn() -> T) -> Option<T>";
    fs::write(&path, format!("{decl} {{ Some(make()) }}")).unwrap();
    let text = format!(
        "fn produce(_1: fn() -> T) -> Option<T> {{
    let mut _0: Option<T>; // return place in scope 0 at {}:1:{col}: 1:{col}
    let _2: T;
    bb0: {{
        _2 = copy _1() -> [return: bb1, unwind continue];
    }}
    bb1: {{
        _0 = Option::<T>::Some(move _2);
        return;
    }}
}}
fn caller(_1: fn() -> NewOwner) -> Option<NewOwner> {{
    let mut _0: Option<NewOwner>;
    bb0: {{
        _0 = produce::<NewOwner>(copy _1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}",
        path.display(),
        col = decl.len() + 1
    );
    assert_eq!(operations(&text), []);
    let bad = text.replace("Option::<T>::Some(move _2)", "Option::<T>::None");
    assert_eq!(operations(&bad), [("produce".into(), "abandon".into())]);
}

#[test]
fn generic_slice_reorders_but_cannot_discard_an_element() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("slice.rs");
    let decl = "fn reorder<E>(items: &mut [E])";
    fs::write(&path, format!("{decl} {{ todo!() }}")).unwrap();
    let text = format!(
        "fn reorder(_1: &mut [E]) -> () {{
    let mut _0: (); // return place in scope 0 at {}:1:{col}: 1:{col}
    bb0: {{
        _0 = core::slice::<impl [E]>::swap(copy _1, const 0_usize, const 1_usize) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}
fn caller(_1: &mut [(NewOwner, NewOwner)]) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = reorder::<(NewOwner, NewOwner)>(copy _1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}",
        path.display(),
        col = decl.len() + 1
    );
    assert_eq!(operations(&text), []);
    let broken = text.replace(
        "_0 = core::slice::<impl [E]>::swap(copy _1, const 0_usize, const 1_usize)",
        "drop((*_1)[0 of 1])",
    );
    assert_eq!(operations(&broken), [("reorder".into(), "drop".into())]);
    let wrong = broken.replace("reorder::<(NewOwner, NewOwner)>", "reorder::<NewOwner>");
    assert_eq!(operations(&wrong), []);
}

#[test]
fn open_required_dispatch_checks_every_owner_parameter() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("decode.rs");
    let prefix = "trait Decode { fn read(x: NewOwner) -> Self; fn entry(x: NewOwner) -> Self { ";
    let leaf = "impl Decode for u32";
    let wrapper = "impl<T: Decode> Decode for Option<T>";
    let decl = format!(
        "{prefix}Self::read(x) }} }}\n{leaf} {{ fn read(x: NewOwner) -> Self {{ todo!() }} }}\n{wrapper} {{ fn read(x: NewOwner) -> Self {{ Some(T::read(x)) }} }}"
    );
    fs::write(&path, &decl).unwrap();
    let path = path.display();
    let shim = |line, col| format!("scope 0 at {path}:{line}:{col}: {line}:{col}");
    let concrete = format!("decode::<impl at {path}:2:1: 2:{}>::read", leaf.len() + 1);
    let wrapped = format!("decode::<impl at {path}:3:1: 3:{}>::read", wrapper.len() + 1);
    let relay = |name, target, span| {
        format!(
            "fn {name}(_1: NewOwner) -> {target} {{
    let mut _0: {target};
    bb0: {{
        _0 = <{target} as Decode>::read(move _1) -> [return: bb1, unwind continue]; // {span}
    }}
    bb1: {{
        return;
    }}
}}"
        )
    };
    let default = relay("Decode::entry", "Self", shim(1, prefix.len() + 1));
    let span = shim(3, decl.lines().nth(2).unwrap().find("T::read(x)").unwrap() + 1);
    let inner = format!(
        "fn {wrapped}(_1: NewOwner) -> Option<T> {{
    let mut _0: Option<T>;
    let _2: T;
    bb0: {{
        _2 = <T as Decode>::read(move _1) -> [return: bb1, unwind continue]; // {span}
    }}
    bb1: {{
        _0 = Option::<T>::Some(move _2);
        return;
    }}
}}"
    );
    let text = format!(
        "{default}\n{inner}\nfn {concrete}(_1: NewOwner) -> u32 {{
    let mut _0: u32;
    bb0: {{
        drop(_1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}
fn caller(_1: NewOwner) -> u32 {{
    let mut _0: u32;
    bb0: {{
        _0 = <u32 as Decode>::entry(move _1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
    );
    assert_eq!(operations(&text), [(concrete.clone(), "drop".into())]);
    let wrong_trait = text.replace("<T as Decode>::read", "<T as other::Decode>::read");
    assert!(operations(&wrong_trait).contains(&(wrapped.clone(), "unmodeled call <T as other::Decode>::read".into())));
    let wrong_result = text.replace("let _2: T;", "let _2: u8;");
    assert!(operations(&wrong_result).contains(&(wrapped.clone(), "unmodeled call <T as Decode>::read".into())));
    let untracked = text.replace(
        &format!("fn {concrete}(_1: NewOwner)"),
        &format!("fn {concrete}(_1: Unknown)"),
    );
    let findings = operations(&untracked);
    assert!(findings.contains(&(wrapped, "unmodeled call <T as Decode>::read".into())));
    assert!(findings.contains(&("Decode::entry".into(), "unmodeled call <Self as Decode>::read".into())));
}

#[test]
fn one_substitution_for_the_entire_signature() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("scope.rs");
    let check = |decl: &str, second: &str, result: &str, generics: &str| {
        let prefix = format!("fn relay{decl}(item: NewOwner, a: &Item, b: &Item) -> ");
        let col = prefix.len() + 1;
        fs::write(&path, format!("{prefix}Option<Item> {{ todo!() }}\n")).unwrap();
        let text = format!(
            "fn relay(_1: NewOwner, _2: &Item, _3: &Item) -> Option<Item> {{
    let mut _0: Option<Item>; // return place in scope 0 at {}:1:{col}: 1:{col}
    bb0: {{
        drop(_1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}
fn caller(_1: NewOwner, _2: &a::Thing, _3: &{second}) -> Option<{result}> {{
    let mut _0: Option<{result}>;
    bb0: {{
        _0 = relay{generics}(move _1, copy _2, copy _3) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}",
            path.display()
        );
        let findings = operations(&text);
        assert!(findings.contains(&("relay".into(), "drop".into())));
        findings.iter().any(|(f, _)| f == "caller")
    };
    assert!(!check("<Item>", "a::Thing", "a::Thing", "::<a::Thing>"));
    assert!(check("<Item>", "b::Thing", "Thing", ""));
    assert!(check("<Item>", "a::Thing", "b::Thing", ""));
    assert!(check("<Item>", "a::Thing", "a::Thing", "::<b::Thing>"));
    assert!(check("", "a::Thing", "a::Thing", ""));
}

#[test]
fn impl_receiver_and_trait_arguments_constrain_associated_calls() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("impl.rs");
    let decl = "impl<Element> Sink<Element> for Pair<Element>";
    fs::write(&path, format!("{decl} {{}}\n")).unwrap();
    let check = |receiver: &str, tr: &str, arg: &str| {
        let text = format!(
            "fn sample::<impl at {}:1:1: 1:{}>::consume(_1: NewOwner, _2: &Element) -> () {{
    bb0: {{
        drop(_1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}
fn caller(_1: NewOwner, _2: &{arg}) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = <Pair<{receiver}> as Sink<{tr}>>::consume(move _1, copy _2) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}",
            path.display(),
            decl.len() + 1
        );
        operations(&text).iter().any(|(f, _)| f == "caller")
    };
    assert!(!check("A", "A", "A"));
    assert!(check("A", "B", "A"));
    assert!(check("A", "A", "B"));
}

#[test]
fn generic_delegate_requires_the_instantiated_payload_override() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("clean.rs");
    let header = "impl<Payload: Clean> Clean for Option<Payload>";
    let leaf = "impl Clean for NewOwner";
    fs::write(
        &path,
        format!("trait Clean {{ fn tidy(self) {{ drop(self) }} }}\n{header} {{}}\n{leaf} {{}}\n"),
    )
    .unwrap();
    let path = path.display();
    let wrapper = format!("clean::<impl at {path}:2:1: 2:{}>::tidy", header.len() + 1);
    let owner = format!("clean::<impl at {path}:3:1: 3:{}>::tidy", leaf.len() + 1);
    let text = format!(
        "fn Clean::tidy(_1: Self) -> () {{
    bb0: {{
        drop(_1) -> [return: bb1, unwind continue]; // scope 0 at {path}:1:31: 1:40
    }}
    bb1: {{
        return;
    }}
}}
fn {wrapper}(_1: std::option::Option<Payload>) -> () {{
    let mut _0: ();
    let _2: isize;
    let _3: Payload;
    bb0: {{
        _2 = discriminant(_1);
        switchInt(move _2) -> [1: bb1, otherwise: bb2];
    }}
    bb1: {{
        _3 = move ((_1 as Some).0: Payload);
        _0 = <Payload as Clean>::tidy(move _3) -> [return: bb2, unwind continue];
    }}
    bb2: {{
        return;
    }}
}}
fn caller(_1: std::option::Option<NewOwner>) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = <std::option::Option<NewOwner> as Clean>::tidy(move _1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
    );
    let leaf_body = format!(
        "fn {owner}(_1: NewOwner) -> () {{
    let mut _0: ();
    bb0: {{
        _0 = release(move _1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
    );
    let blocks = |mir: &str| operations(mir).iter().any(|(f, _)| f == "caller");
    assert!(blocks(&text));
    let checked = format!("{text}\n{leaf_body}");
    assert!(!blocks(&checked));
    assert!(blocks(
        &checked.replace("1: bb1, otherwise: bb2", "1: bb2, otherwise: bb1")
    ));
    assert!(blocks(
        &checked.replace("<Payload as Clean>::tidy", "<Payload as Elsewhere>::tidy")
    ));
    assert!(blocks(
        &checked.replace("        _3 = move", "        _4 = &mut _1;\n        _3 = move")
    ));
    assert!(blocks(&checked.replace(
        "fn caller(_1: std::option::Option<NewOwner>",
        "fn caller(_1: std::option::Option<(NewOwner, NewOwner)>"
    )));
    let qualified = checked.replace(
        "fn caller(_1: std::option::Option<NewOwner>",
        "fn caller(_1: std::option::Option<other::NewOwner>",
    );
    assert!(blocks(&qualified));
    let sibling = owner.replace("::tidy", "::make");
    let witnessed = format!(
        "{qualified}\nfn {sibling}() -> NewOwner {{\n    let mut _0: other::NewOwner;\n    bb0: {{\n        return;\n    }}\n}}"
    );
    assert!(!blocks(&witnessed));
    assert!(blocks(
        &witnessed.replace("_0: other::NewOwner", "_0: different::NewOwner")
    ));
    let broken = checked.replace("_0 = release(move _1)", "drop(_1)");
    assert!(operations(&broken).contains(&(owner, "drop".into())));
}

#[test]
fn guarded_binders_require_the_matching_extractor() {
    let scope = "module::<impl at module.rs:1:10: 1:18>";
    let source = format!(
        "fn {scope}::from_args(_1: ArgValues, _2: &mut VM) -> Result<ItemArgs, Error> {{
    let mut _0: Result<ItemArgs, Error>;
    bb0: {{
        return;
    }}
}}
fn {scope}::bind_mut(_1: ArgValues, _2: &mut VM, _3: F) -> Result<R, Error> {{
    let mut _0: Result<R, Error>;
    bb0: {{
        drop(_1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}
fn caller(_1: ArgValues, _2: &mut VM, _3: Callback) -> Result<u8, Error> {{
    let mut _0: Result<u8, Error>;
    bb0: {{
        _0 = ItemArgs::bind_mut::<u8, Callback>(move _1, copy _2, move _3) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}"
    );
    let findings = |text: &str| {
        scan(
            &Mir::parse(text).unwrap(),
            "owned = ['ArgValues']",
            ScanMode::WholeCrate,
            false,
        )
        .unwrap()
    };
    for method in ["bind", "bind_mut"] {
        let text = source.replace("bind_mut", method);
        let errors = findings(&text);
        assert!(
            errors
                .iter()
                .any(|f| f.function == format!("{scope}::{method}") && f.operation == "drop")
        );
        assert!(!errors.iter().any(|f| f.function == "caller"));
        for mismatch in [
            text.replacen("1:10", "2:10", 1),
            text.replace("Result<ItemArgs,", "Result<OtherArgs,"),
            text.replacen("&mut VM", "&mut OtherVM", 1),
            text.replace("::<u8, Callback>", "::<u16, Callback>"),
        ] {
            assert!(findings(&mismatch).iter().any(|f| f.function == "caller"));
        }
    }
}
