use std::{collections::HashMap, mem, time::Duration};

use insta::assert_snapshot;
use monty::MontyRun;
use monty_proto::{
    ProtoConvertError, WireArena, decode_frame, ext_result_from_proto, ext_result_to_proto, named_values_from_proto,
    named_values_to_proto, os_call_from_proto, os_call_to_proto, pb,
};
use monty_types::{
    CodeLoc, CompileOptions, CreateExclusiveCallArgs, DateTimeSource, ExcData, ExcType, ExtFunctionResult, GetenvArgs,
    ImportArgs, JsonErrorData, MAX_SLEEP_SECONDS, MkdirCallArgs, ModuleFile, MontyDate, MontyDateTime, MontyException,
    MontyFileHandle, MontyObject, MontyPath, MontyTime, MontyTimeDelta, MontyTimeZone, MontyType, MontyUuid,
    NameLookupResult, NamedValues, OpenCallArgs, OsFunctionCall, OsPolicy, PathBytesDataArgs, PathStringDataArgs,
    ProcessTime, RandomSeed, RandomStart, RenameCallArgs, ResourceLimits, SandboxTimeZone, ScanArgs, SleepMode,
    SourceRange, StackFrame, TimeCaller, TypeHintsTarget, UnicodeErrorData, UrandomArgs, sleep_duration,
    sleep_duration_saturating,
    unstable::{self, MontyGraph, MontyNode, NodeId},
};
use num_bigint::BigInt;
use prost::Message;
use strum::IntoEnumIterator;

/// Asserts `graph` survives `MontyGraph -> wire bytes -> MontyGraph` through
/// the hand-written `WireArena` codec (both directions).
#[track_caller]
fn assert_graph_round_trip(graph: &MontyGraph) {
    let bytes = WireArena::new(graph.clone()).encode_to_vec();
    let back = decode_frame::<WireArena>(bytes.as_slice())
        .expect("wire bytes -> WireArena failed")
        .into_graph()
        .expect("decoded arena is invalid");
    assert_eq!(&back, graph);
}

/// Asserts `obj` survives the wire as the arena its tree converts to.
#[track_caller]
fn assert_value_round_trip(obj: &MontyObject) {
    assert_graph_round_trip(unstable::graph_parts(obj).0);
}

#[test]
fn scalar_values_round_trip() {
    assert_value_round_trip(&MontyObject::ellipsis());
    assert_value_round_trip(&MontyObject::none());
    assert_value_round_trip(&MontyObject::bool(true));
    assert_value_round_trip(&MontyObject::bool(false));
    assert_value_round_trip(&MontyObject::int(0));
    assert_value_round_trip(&MontyObject::int(i64::MIN));
    assert_value_round_trip(&MontyObject::int(i64::MAX));
    assert_value_round_trip(&MontyObject::string(String::new()));
    assert_value_round_trip(&MontyObject::string("héllo \u{1F40D}".to_owned()));
    assert_value_round_trip(&MontyObject::bytes(vec![]));
    assert_value_round_trip(&MontyObject::bytes(vec![0, 255, 128]));
    assert_value_round_trip(&MontyObject::path("/mnt/data/file.txt".to_owned()));
}

/// Mirrors the decoder's UTF-8 window: a multi-byte sequence is shifted through
/// the boundary at every offset, and invalid input is rejected throughout the
/// payload rather than only at the start or end of a window.
const UTF8_WINDOW: usize = 4 * 1024 * 1024;

#[test]
fn long_strings_round_trip_across_validation_windows() {
    for pad in 0..8 {
        let mut text = "x".repeat(UTF8_WINDOW - 4 + pad);
        text.push_str("\u{1F40D}héllo");
        assert_value_round_trip(&MontyObject::string(text));
    }

    assert_value_round_trip(&MontyObject::string("\u{1F40D}é".repeat(UTF8_WINDOW / 2)));

    for offset in [0, UTF8_WINDOW - 1, UTF8_WINDOW, UTF8_WINDOW + 7] {
        let node = MontyNode::String("x".repeat(2 * UTF8_WINDOW));
        let mut wire = WireArena(vec![node].into()).encode_to_vec();
        let start = wire
            .windows(4)
            .position(|w| w == b"xxxx")
            .expect("the payload is in the frame");
        wire[start + offset] = 0xFF;
        let err = decode_frame::<WireArena>(wire.as_slice()).expect_err("invalid UTF-8 is rejected");
        assert!(
            err.to_string().contains("data is not UTF-8 encoded"),
            "unexpected error: {err}"
        );
    }
}

#[test]
fn float_values_round_trip_bit_exact() {
    // MontyObject's PartialEq compares floats via to_bits, so these assert
    // bit-exact round-trips including NaN and signed zero.
    assert_value_round_trip(&MontyObject::float(0.0));
    assert_value_round_trip(&MontyObject::float(-0.0));
    assert_value_round_trip(&MontyObject::float(f64::NAN));
    assert_value_round_trip(&MontyObject::float(f64::INFINITY));
    assert_value_round_trip(&MontyObject::float(f64::NEG_INFINITY));
    assert_value_round_trip(&MontyObject::float(1.5e300));
}

#[test]
fn bigint_values_round_trip() {
    let huge: BigInt = "123456789012345678901234567890123456789".parse().unwrap();
    assert_value_round_trip(&MontyObject::bigint(huge.clone()));
    assert_value_round_trip(&MontyObject::bigint(-huge));
    assert_value_round_trip(&MontyObject::bigint(BigInt::ZERO));
    assert_value_round_trip(&MontyObject::bigint(BigInt::from(-1)));
}

#[test]
fn container_values_round_trip() {
    assert_value_round_trip(&MontyObject::list([]));
    assert_value_round_trip(&MontyObject::list([
        MontyObject::int(1),
        MontyObject::string("two".to_owned()),
        MontyObject::list([MontyObject::none()]),
    ]));
    assert_value_round_trip(&MontyObject::tuple([MontyObject::bool(true), MontyObject::float(2.5)]));
    assert_value_round_trip(&MontyObject::set([MontyObject::int(1), MontyObject::int(2)]));
    assert_value_round_trip(&MontyObject::frozenset([MontyObject::string("a".to_owned())]));
    // empty dict and a dict with non-string keys (impossible in a proto map)
    assert_value_round_trip(&MontyObject::dict(Vec::new()));
    assert_value_round_trip(&MontyObject::dict([
        (MontyObject::int(1), MontyObject::string("one".to_owned())),
        (
            MontyObject::tuple([MontyObject::int(1), MontyObject::int(2)]),
            MontyObject::none(),
        ),
    ]));
    assert_value_round_trip(&MontyObject::named_tuple(
        "os.stat_result".to_owned(),
        vec!["st_mode".to_owned(), "st_size".to_owned()],
        vec![MontyObject::int(0o644), MontyObject::int(1024)],
    ));
}

#[test]
fn datetime_values_round_trip() {
    assert_value_round_trip(&MontyObject::date(MontyDate {
        year: 2026,
        month: 6,
        day: 11,
    }));
    // naive datetime
    assert_value_round_trip(&MontyObject::datetime(MontyDateTime {
        year: 2026,
        month: 6,
        day: 11,
        hour: 23,
        minute: 59,
        second: 58,
        microsecond: 999_999,
        offset_seconds: None,
        timezone_name: None,
    }));
    // aware datetime with a named zone
    assert_value_round_trip(&MontyObject::datetime(MontyDateTime {
        year: 1999,
        month: 1,
        day: 2,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        offset_seconds: Some(-3600),
        timezone_name: Some("UTC-01:00".to_owned()),
    }));
    assert_value_round_trip(&MontyObject::timedelta(MontyTimeDelta {
        days: -2,
        seconds: 86399,
        microseconds: 999_999,
    }));
    assert_value_round_trip(&MontyObject::complex(1.5, -2.0));
    assert_value_round_trip(&MontyObject::complex(f64::NAN, f64::NEG_INFINITY));
    // A plain `double` field would drop `-0.0` as its default.
    assert_value_round_trip(&MontyObject::complex(-0.0, -0.0));
    for decimal in ["1.20", "-0", "1E+5", "-NaN12", "sNaN", "Infinity"] {
        assert_value_round_trip(&MontyObject::decimal(decimal));
    }
    assert_value_round_trip(&MontyObject::timezone(MontyTimeZone {
        offset_seconds: 19800,
        name: Some("IST".to_owned()),
    }));
    assert_value_round_trip(&MontyObject::timezone(MontyTimeZone {
        offset_seconds: 0,
        name: None,
    }));
}

/// The decode budget is charged `decoded_size`, so every owned string a decoded
/// value carries has to be counted there — the temporal values each hold a
/// caller-supplied timezone name, and the rest of their fields are scalars.
#[test]
fn timezone_names_are_charged_to_the_decode_budget() {
    let name = "z".repeat(500);
    let sizes = |name: Option<String>| {
        [
            MontyObject::datetime(MontyDateTime {
                year: 2026,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                microsecond: 0,
                offset_seconds: Some(0),
                timezone_name: name.clone(),
            }),
            MontyObject::time(MontyTime {
                hour: 0,
                minute: 0,
                second: 0,
                microsecond: 0,
                offset_seconds: Some(0),
                timezone_name: name.clone(),
                fold: 0,
            }),
            MontyObject::timezone(MontyTimeZone {
                offset_seconds: 0,
                name,
            }),
        ]
        .map(|obj| unstable::root_node(&obj).decoded_size())
    };
    let named = sizes(Some(name.clone()));
    let unnamed = sizes(None);
    for (named, unnamed) in named.into_iter().zip(unnamed) {
        assert_eq!(named - unnamed, name.len());
    }
}

#[test]
fn exception_and_type_values_round_trip() {
    assert_value_round_trip(&MontyObject::exception(
        ExcType::ValueError,
        Some("bad value".to_owned()),
    ));
    assert_value_round_trip(&MontyObject::exception(ExcType::JsonDecodeError, None));
    assert_value_round_trip(&MontyObject::type_object(MontyType::Int));
    assert_value_round_trip(&MontyObject::type_object(MontyType::DateTime));
    // Qualified name (`collections.deque`) must survive the wire round-trip.
    assert_value_round_trip(&MontyObject::type_object(MontyType::Deque));
    assert_value_round_trip(&MontyObject::type_object(MontyType::Exception(ExcType::KeyError)));
    // Class types round-trip with their uuid, origin and flags.
    assert_value_round_trip(&MontyObject::class_type(
        "Foo".to_owned(),
        MontyUuid::from_u128(0xFEED),
        false,
        false,
        [],
    ));
    assert_value_round_trip(&MontyObject::class_type(
        "Child".to_owned(),
        MontyUuid::from_u128(0xBEEF),
        true,
        true,
        [],
    ));
    let builtin = MontyObject::builtin_function_from_name("len").expect("len is a builtin");
    assert_value_round_trip(&builtin);
    // A dotted builtin name must survive too: `object.__setattr__` is the one
    // whose name is not just its lowercased variant, so it is the only variant
    // that can drift between the strum and serde spellings.
    let dotted =
        MontyObject::builtin_function_from_name("object.__setattr__").expect("object.__setattr__ is a builtin");
    assert_value_round_trip(&dotted);
    assert_eq!(
        serde_json::to_string(unstable::root_node(&dotted)).expect("serializes"),
        r#"{"BuiltinFunction":"object.__setattr__"}"#
    );
}

#[test]
fn file_handle_values_round_trip() {
    // every mode `open()` can currently produce (`+` modes are rejected by
    // FileMode's parser, so they cannot appear in a real FileHandle)
    for mode in ["r", "rb", "w", "wb", "a", "ab"] {
        assert_value_round_trip(&MontyObject::file_handle(MontyFileHandle {
            path: "/mnt/data/f.bin".to_owned(),
            mode: mode.parse().unwrap(),
            position: 42,
        }));
    }
}

#[test]
fn class_instance_and_function_values_round_trip() {
    assert_value_round_trip(&MontyObject::class_instance(
        MontyObject::class_type("Point".to_owned(), MontyUuid::from_u128(0xDEAD_BEEF), true, true, []),
        MontyUuid::from_u128(0xFEED_FACE),
        vec![
            (MontyObject::string("x".to_owned()), MontyObject::int(1)),
            (MontyObject::string("y".to_owned()), MontyObject::int(2)),
        ],
    ));
    // Sandbox-defined shape: worker-generated ids, non-dataclass, mutable.
    assert_value_round_trip(&MontyObject::class_instance(
        MontyObject::class_type("Widget".to_owned(), MontyUuid::from_u128(3), false, false, []),
        MontyUuid::from_u128(4),
        vec![],
    ));
    // The class branch carries eager class attrs alongside the instance attrs.
    assert_value_round_trip(&MontyObject::class_instance(
        MontyObject::class_type(
            "Square".to_owned(),
            MontyUuid::from_u128(5),
            true,
            false,
            vec![
                (MontyObject::string("SIDES".to_owned()), MontyObject::int(4)),
                (
                    MontyObject::string("KIND".to_owned()),
                    MontyObject::list([MontyObject::string("polygon".to_owned())]),
                ),
            ],
        ),
        MontyUuid::from_u128(6),
        vec![(MontyObject::string("size".to_owned()), MontyObject::int(3))],
    ));
    assert_value_round_trip(&MontyObject::function(
        "fetch".to_owned(),
        Some("fetches a url".to_owned()),
    ));
    assert_value_round_trip(&MontyObject::function("f".to_owned(), None));
}

#[test]
fn module_values_round_trip() {
    assert_value_round_trip(&MontyObject::module("tools", MontyUuid::from_u128(7), []));
    // a submodule is a module attr of its parent, functions are named by their dotted path
    assert_value_round_trip(&MontyObject::module(
        "pkg",
        MontyUuid::from_u128(8),
        vec![
            (
                MontyObject::string("add".to_owned()),
                MontyObject::function("pkg.add".to_owned(), None),
            ),
            (MontyObject::string("VERSION".to_owned()), MontyObject::int(3)),
            (
                MontyObject::string("sub".to_owned()),
                MontyObject::module("pkg.sub", MontyUuid::from_u128(9), []),
            ),
        ],
    ));
}

#[test]
fn repr_and_cycle_round_trip() {
    assert_value_round_trip(&MontyObject::repr("<unrepresentable>".to_owned()));

    // Cycles appear in worker outputs (e.g. a returned cyclic list), so the
    // client must decode them; produce one via execution and round-trip it.
    // Using one as an *execution input* is rejected by `MontyObject::to_value`.
    let mut run = MontyRun::new(
        "a = []\na.append(a)\na".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    let cyclic = run.run_no_limits(vec![]).unwrap();
    assert_value_round_trip(&cyclic);
    assert!(
        matches!(cyclic.as_ref().items().as_deref(), Some([first]) if matches!(unstable::node(*first), MontyNode::Cycle(_)))
    );
}

// NOTE: rejection of semantically invalid wire values (bad dates, unknown
// enum names, missing oneofs, ...) now happens *during decode* and is tested
// in `tests/differential.rs`, which uses the fully-generated oracle to craft
// hostile frames the hand-written codec must reject.

/// A leap-day date is the trickiest valid temporal value — keep it as a
/// round-trip check here (rejection of invalid dates lives in the
/// differential tests).
#[test]
fn leap_day_round_trips() {
    assert_value_round_trip(&MontyObject::date(MontyDate {
        year: 2024,
        month: 2,
        day: 29, // 2024 is a leap year
    }));
}

/// `StackFrame`'s `Display` derives caret padding/width from the columns, so
/// frames whose columns underflow the caret subtraction or point far outside
/// the preview line (panic / unbounded-allocation vectors when rendering a
/// hostile traceback) must be rejected at the conversion boundary.
#[test]
fn invalid_stack_frame_coordinates_are_rejected() {
    let frame = |start_column, end_column| pb::StackFrame {
        filename: "main.py".to_owned(),
        start: Some(pb::CodeLoc {
            line: 1,
            column: start_column,
        }),
        end: Some(pb::CodeLoc {
            line: 1,
            column: end_column,
        }),
        frame_name: None,
        preview_line: Some("foo()".to_owned()),
        hide_caret: false,
        hide_frame_name: false,
    };
    // end before start would underflow the caret-width subtraction
    assert!(matches!(
        StackFrame::try_from(frame(5, 1)),
        Err(ProtoConvertError::InvalidValue {
            field: "StackFrame.end.column",
            ..
        })
    ));
    // a column far beyond the 5-character preview would allocate a
    // pathologically wide caret line
    assert!(matches!(
        StackFrame::try_from(frame(1, u32::MAX)),
        Err(ProtoConvertError::InvalidValue {
            field: "StackFrame.end.column",
            ..
        })
    ));
    StackFrame::try_from(frame(1, 6)).expect("in-range columns must convert");
}

/// Multi-line spans render their preview as a pre-computed block with no
/// caret math, and legitimately end on a lower column than they start (a
/// call closed by a hanging `)`), so the same-line column validation must
/// not reject them — regression test for issue #631, where such frames were
/// discarded as "invalid exception payload", replacing the real exception.
#[test]
fn multiline_stack_frame_with_lower_end_column_converts() {
    let frame = pb::StackFrame {
        filename: "main.py".to_owned(),
        start: Some(pb::CodeLoc { line: 4, column: 5 }),
        end: Some(pb::CodeLoc { line: 6, column: 2 }),
        frame_name: None,
        preview_line: Some("r = f(\n    a=1,\n)".to_owned()),
        hide_caret: false,
        hide_frame_name: false,
    };
    let frame = StackFrame::try_from(frame).expect("multi-line span must convert");
    // rendering takes the caret-free block path, so hostile columns are inert
    assert_snapshot!(frame, @r#"
      File "main.py", line 4, in <module>
        r = f(
            a=1,
        )
    "#);
}

#[test]
fn exceptions_round_trip_with_traceback() {
    let frames = vec![
        StackFrame {
            filename: "main.py".to_owned(),
            start: CodeLoc { line: 4, column: 1 },
            end: CodeLoc { line: 4, column: 6 },
            frame_name: None,
            preview_line: Some("foo()".into()),
            hide_caret: false,
            hide_frame_name: false,
        },
        StackFrame {
            filename: "main.py".to_owned(),
            start: CodeLoc { line: 2, column: 5 },
            end: CodeLoc { line: 2, column: 30 },
            frame_name: Some("foo".to_owned()),
            preview_line: Some("    raise ValueError('oops')".into()),
            hide_caret: true,
            hide_frame_name: false,
        },
    ];
    let exc = MontyException::with_traceback(ExcType::ValueError, Some("oops".to_owned()), frames);
    let proto = pb::RaisedException::from(&exc);
    let back = MontyException::try_from(proto).expect("proto -> MontyException failed");
    assert_eq!(back, exc);
    // the rendered traceback (the user-visible artifact) must be identical
    assert_eq!(back.to_string(), exc.to_string());
}

#[test]
fn exception_without_traceback_round_trips() {
    let exc = MontyException::new(ExcType::TypeError, None);
    let back = MontyException::try_from(pb::RaisedException::from(&exc)).unwrap();
    assert_eq!(back, exc);
}

/// A raised exception whose type a newer peer added decodes as `Exception`, its message led by the name.
#[test]
fn unknown_raised_exception_falls_back_to_exception() {
    let back = MontyException::try_from(raised("statistics.FutureError", Some("boom"))).unwrap();
    assert_eq!(back.exc_type(), ExcType::Exception);
    assert_eq!(back.message(), Some("statistics.FutureError: boom"));

    let back = MontyException::try_from(raised("statistics.FutureError", None)).unwrap();
    assert_eq!(back.exc_type(), ExcType::Exception);
    assert_eq!(back.message(), Some("statistics.FutureError"));
}

/// A wire exception with no traceback or payload.
fn raised(exc_type: &str, message: Option<&str>) -> pb::RaisedException {
    pb::RaisedException {
        exc_type: exc_type.to_owned(),
        message: message.map(ToOwned::to_owned),
        traceback: vec![].into(),
        data: None,
    }
}

/// Builds a wire `UnicodeDecodeError` whose payload fields a byzantine worker
/// controls, for probing the receive-side sanitizer.
fn unicode_exception(encoding: String, object: Vec<u8>, start: u64, end: u64, reason: String) -> pb::RaisedException {
    pb::RaisedException {
        exc_type: "UnicodeDecodeError".to_owned(),
        message: Some("boom".to_owned()),
        traceback: vec![].into(),
        data: Some(pb::ExcData {
            kind: Some(pb::exc_data::Kind::Unicode(pb::UnicodeErrorData {
                encoding,
                object: Some(pb::unicode_error_data::Object::ObjectBytes(object.into())),
                start,
                end,
                reason,
            })),
        }),
    }
}

#[test]
fn bogus_unicode_payloads_are_dropped_not_trusted() {
    let oversized = "x".repeat(UnicodeErrorData::MAX_OBJECT_LEN + 1);
    // Every rejected payload still converts — only the structured data is
    // dropped, since a hostile worker must not be able to block error reporting.
    let bogus = [
        unicode_exception(oversized.clone(), vec![0xFF], 0, 1, "reason".to_owned()),
        unicode_exception("utf-8".to_owned(), vec![0xFF], 0, 1, oversized.clone()),
        unicode_exception("utf-8".to_owned(), oversized.into_bytes(), 0, 1, "reason".to_owned()),
        // empty and inverted ranges, and a range beyond the object
        unicode_exception("utf-8".to_owned(), vec![0xFF], 1, 1, "reason".to_owned()),
        unicode_exception("utf-8".to_owned(), vec![0xFF], 1, 0, "reason".to_owned()),
        unicode_exception("utf-8".to_owned(), vec![0xFF], 0, 2, "reason".to_owned()),
    ];
    for proto in bogus {
        let back = MontyException::try_from(proto).expect("malformed payload must not block conversion");
        assert_eq!(back.data(), &ExcData::None);
    }

    // An in-bounds payload survives sanitization intact.
    let back = MontyException::try_from(unicode_exception(
        "utf-8".to_owned(),
        vec![0x61, 0xFF],
        1,
        2,
        "invalid start byte".to_owned(),
    ))
    .unwrap();
    assert!(matches!(back.data(), ExcData::Unicode(data) if data.start == 1 && data.end == 2));
}

#[test]
fn json_error_payload_round_trips() {
    let data = JsonErrorData {
        msg: "Expecting value".to_owned(),
        doc: Some("[1,\n2,]".to_owned()),
        pos: 6,
        lineno: 2,
        colno: 3,
    };
    let exc = MontyException::new(
        ExcType::JsonDecodeError,
        Some("Expecting value: line 2 column 3 (char 6)".to_owned()),
    )
    .with_data(ExcData::Json(Box::new(data)));
    let back = MontyException::try_from(pb::RaisedException::from(&exc)).unwrap();
    assert_eq!(back, exc);

    // A payload without a document (dropped for oversized inputs) also survives.
    let message = "Expecting value: line 5 column 2 (char 100000)".to_owned();
    let exc = MontyException::new(ExcType::JsonDecodeError, Some(message)).with_data(ExcData::Json(Box::new(
        JsonErrorData {
            msg: "Expecting value".to_owned(),
            doc: None,
            pos: 100_000,
            lineno: 5,
            colno: 2,
        },
    )));
    let back = MontyException::try_from(pb::RaisedException::from(&exc)).unwrap();
    assert_eq!(back, exc);
}

/// Builds a wire `json.JSONDecodeError` whose payload fields a byzantine
/// worker controls, for probing the receive-side sanitizer.
/// The message is `msg` with a location suffix, as both decode errors format it.
fn json_exception(msg: String, doc: Option<String>, pos: u64, lineno: u64, colno: u64) -> pb::RaisedException {
    pb::RaisedException {
        exc_type: "json.JSONDecodeError".to_owned(),
        message: Some(format!("{msg}: line {lineno} column {colno} (char {pos})")),
        traceback: vec![].into(),
        data: Some(pb::ExcData {
            kind: Some(pb::exc_data::Kind::Json(pb::JsonErrorData {
                msg,
                doc,
                pos,
                lineno,
                colno,
            })),
        }),
    }
}

#[test]
fn bogus_json_payloads_are_dropped_not_trusted() {
    let oversized = "x".repeat(JsonErrorData::MAX_DOC_LEN + 1);
    // As with unicode payloads, rejected data must not block conversion.
    // `msg` longer than the message it should prefix
    let mut longer_msg = json_exception("Expecting value".to_owned(), None, 0, 1, 1);
    longer_msg.message = Some("boom".to_owned());
    let bogus = [
        longer_msg,
        json_exception("msg".to_owned(), Some(oversized.clone()), 0, 1, 1),
        // 0 is not a valid 1-based line/column
        json_exception("msg".to_owned(), None, 0, 0, 1),
        json_exception("msg".to_owned(), None, 0, 1, 0),
        // pos more than one past the end of the document
        json_exception("msg".to_owned(), Some("[]".to_owned()), 4, 1, 1),
    ];
    for proto in bogus {
        let back = MontyException::try_from(proto).expect("malformed payload must not block conversion");
        assert_eq!(back.data(), &ExcData::None);
    }

    // An in-bounds payload survives sanitization intact; pos may equal the
    // document length (errors at end of input).
    let back = MontyException::try_from(json_exception(
        "Expecting value".to_owned(),
        Some("[1,".to_owned()),
        3,
        1,
        4,
    ))
    .unwrap();
    assert!(matches!(back.data(), ExcData::Json(data) if data.pos == 3 && data.colno == 4));

    // `tomllib` reports an escape cut off by the end of input one past it.
    let back = MontyException::try_from(json_exception(
        "Unescaped '\\' in a string".to_owned(),
        Some("a = \"\\".to_owned()),
        7,
        1,
        8,
    ))
    .unwrap();
    assert!(matches!(back.data(), ExcData::Json(data) if data.pos == 7));

    // A `msg` past the document cap survives while its message carries it
    // (a `tomllib` error naming a very long key).
    let back = MontyException::try_from(json_exception(oversized.clone(), None, 0, 1, 1)).unwrap();
    assert!(matches!(back.data(), ExcData::Json(data) if data.msg.len() == JsonErrorData::MAX_DOC_LEN + 1));

    // Without a message, `msg` falls back to the document cap.
    let mut no_message = json_exception("Expecting value".to_owned(), None, 0, 1, 1);
    no_message.message = None;
    let back = MontyException::try_from(no_message).unwrap();
    assert!(matches!(back.data(), ExcData::Json(data) if data.msg == "Expecting value"));
    let mut no_message = json_exception(oversized, None, 0, 1, 1);
    no_message.message = None;
    assert_eq!(MontyException::try_from(no_message).unwrap().data(), &ExcData::None);
}

#[test]
fn resource_limits_round_trip() {
    let limits = ResourceLimits {
        max_feed_duration: Some(Duration::from_millis(900)),
        max_turn_duration: Some(Duration::from_millis(250)),
        max_memory: Some(64 * 1024 * 1024),
        gc_interval: Some(100),
        max_recursion_depth: 50,
        max_suspensions: 7,
        max_total_sleep: Some(Duration::from_secs(30)),
    };
    let back = ResourceLimits::from(pb::ResourceLimits::from(&limits));
    assert_eq!(back.max_feed_duration, limits.max_feed_duration);
    assert_eq!(back.max_turn_duration, limits.max_turn_duration);
    assert_eq!(back.max_total_sleep, limits.max_total_sleep);
    assert_eq!(back.max_memory, limits.max_memory);
    assert_eq!(back.gc_interval, limits.gc_interval);
    assert_eq!(back.max_recursion_depth, limits.max_recursion_depth);
    assert_eq!(back.max_suspensions, limits.max_suspensions);
}

#[test]
fn os_policy_round_trip() {
    let seeds = [
        RandomSeed::Int(BigInt::from(-7)),
        RandomSeed::Int(BigInt::from(2u8).pow(70)),
        RandomSeed::Float(1.5),
        RandomSeed::Str("abc".to_owned()),
        RandomSeed::Bytes(b"abc".to_vec()),
    ];
    for seed in seeds {
        let calls = OsPolicy {
            datetime: DateTimeSource::Fixed {
                unix_seconds: 1_700_000_000,
                microsecond: 999_999,
            },
            timezone: SandboxTimeZone::Fixed {
                offset_seconds: -3_600,
                name: Some("EST".to_owned()),
            },
            sleep: SleepMode::System(Duration::from_millis(250)),
            process_time: ProcessTime::Elapsed,
            random_start: RandomStart::Seed(seed),
        };
        let back = OsPolicy::try_from(pb::OsPolicy::from(&calls)).unwrap();
        assert_eq!(back, calls);
    }
    for sleep in [SleepMode::CallHost, SleepMode::Zero] {
        let calls = OsPolicy {
            datetime: DateTimeSource::CallHost,
            timezone: SandboxTimeZone::named("Europe/London").unwrap(),
            sleep,
            process_time: ProcessTime::Zero,
            random_start: RandomStart::CallHost,
        };
        assert_eq!(OsPolicy::try_from(pb::OsPolicy::from(&calls)).unwrap(), calls);
    }
    // the UTC default has its own arm, so an explicit UTC survives a client with a different default
    let utc = pb::OsPolicy::from(&OsPolicy::default());
    assert_eq!(
        utc.timezone,
        Some(pb::SandboxTimeZone {
            zone: Some(pb::sandbox_time_zone::Zone::Utc(pb::Unit {})),
        })
    );
    assert_eq!(OsPolicy::try_from(utc).unwrap().timezone, SandboxTimeZone::utc());
    // a named zone crosses as its IANA name, which the worker resolves against its own database
    let london = pb::OsPolicy::from(&OsPolicy {
        timezone: SandboxTimeZone::named("Europe/London").unwrap(),
        ..OsPolicy::default()
    });
    assert_eq!(
        london.timezone,
        Some(pb::SandboxTimeZone {
            zone: Some(pb::sandbox_time_zone::Zone::Named("Europe/London".to_owned())),
        })
    );
    let unknown = pb::OsPolicy {
        timezone: Some(pb::SandboxTimeZone {
            zone: Some(pb::sandbox_time_zone::Zone::Named("Mars/Olympus".to_owned())),
        }),
        ..pb::OsPolicy::default()
    };
    assert_eq!(
        OsPolicy::try_from(unknown).unwrap_err().to_string(),
        "invalid value for SandboxTimeZone.named: unknown timezone 'Mars/Olympus'"
    );
}

#[test]
fn empty_os_policy_is_the_default() {
    let back = OsPolicy::try_from(pb::OsPolicy::default()).unwrap();
    assert_eq!(back, OsPolicy::default());
    assert_eq!(back.sleep, SleepMode::System(Duration::from_secs(10)));
    // An explicit system mode can also omit its maximum.
    let sandbox = pb::OsPolicy {
        sleep: Some(pb::SleepMode {
            mode: Some(pb::sleep_mode::Mode::System(pb::SystemSleep::default())),
        }),
        ..Default::default()
    };
    assert_eq!(OsPolicy::try_from(sandbox).unwrap(), OsPolicy::default());
}

#[test]
fn malformed_os_policy_are_rejected() {
    let fixed = pb::OsPolicy {
        datetime: Some(pb::os_policy::Datetime::Fixed(pb::FixedDateTime {
            unix_seconds: 0,
            microsecond: 1_000_000,
        })),
        ..Default::default()
    };
    assert_snapshot!(
        OsPolicy::try_from(fixed).unwrap_err().to_string(),
        @"invalid value for FixedDateTime.microsecond: 1000000 is not below 1000000"
    );
    // a fixed zone is bounded like `datetime.timezone`: strictly within a day of UTC
    let zone = pb::OsPolicy {
        timezone: Some(pb::SandboxTimeZone {
            zone: Some(pb::sandbox_time_zone::Zone::Fixed(pb::TimeZone {
                offset_seconds: 86_400,
                name: None,
            })),
        }),
        ..Default::default()
    };
    assert_snapshot!(OsPolicy::try_from(zone).unwrap_err().to_string(), @"invalid value for TimeZone.offset_seconds: 86400 is outside the range -86399..=86399");
    let seed = pb::OsPolicy {
        random_start: Some(pb::os_policy::RandomStart::Seed(pb::RandomSeed {
            value: Some(pb::random_seed::Value::Float(f64::NAN)),
        })),
        ..Default::default()
    };
    assert_snapshot!(
        OsPolicy::try_from(seed).unwrap_err().to_string(),
        @"invalid value for RandomSeed.float: NaN is not finite"
    );
    let empty_seed = pb::OsPolicy {
        random_start: Some(pb::os_policy::RandomStart::Seed(pb::RandomSeed { value: None })),
        ..Default::default()
    };
    assert_snapshot!(
        OsPolicy::try_from(empty_seed).unwrap_err().to_string(),
        @"missing required field RandomSeed.value"
    );
}

#[test]
fn empty_resource_limits_default_recursion_depth() {
    // an all-absent wire message must behave like ResourceLimits::default():
    // unlimited everything except the recursion-depth and suspension defaults
    let back = ResourceLimits::from(pb::ResourceLimits::default());
    let expected = ResourceLimits::default();
    assert_eq!(back.max_feed_duration, expected.max_feed_duration);
    assert_eq!(back.max_turn_duration, expected.max_turn_duration);
    assert_eq!(back.max_memory, expected.max_memory);
    assert_eq!(back.gc_interval, expected.gc_interval);
    assert_eq!(back.max_recursion_depth, expected.max_recursion_depth);
    assert_eq!(back.max_suspensions, expected.max_suspensions);
    assert_eq!(back.max_suspensions, 1000);
}

#[test]
fn ext_results_round_trip() {
    let cases = [
        ExtFunctionResult::Return(MontyObject::int(3)),
        ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("no".to_owned()))),
        ExtFunctionResult::Future(7),
        ExtFunctionResult::NotFound("missing".to_owned()),
        ExtFunctionResult::ModuleFile(ModuleFile {
            path: "/proj/m.py".to_owned(),
            source: "x = 1\n".to_owned(),
        }),
    ];
    for case in cases {
        let expected = format!("{case:?}");
        let (proto, values) = ext_result_to_proto(case);
        let back = ext_result_from_proto(proto, values).unwrap();
        // ExtFunctionResult has no PartialEq; compare via Debug
        assert_eq!(format!("{back:?}"), expected);
    }
    // a returned value with no arena to index is rejected
    let (proto, _) = ext_result_to_proto(ExtFunctionResult::Return(MontyObject::int(3)));
    assert!(matches!(
        ext_result_from_proto(proto, None),
        Err(ProtoConvertError::MissingField("values"))
    ));
}

#[test]
fn name_lookup_results_convert() {
    let value = pb::ResumeNameLookup::from(NameLookupResult::from(MontyObject::int(1)));
    assert!(matches!(
        NameLookupResult::try_from(value),
        Ok(NameLookupResult::Value(v)) if v == MontyObject::int(1)
    ));
    // the root must index the arena the message carries
    let out_of_range = pb::ResumeNameLookup {
        values: Some(WireArena::new(unstable::into_graph_parts(MontyObject::int(1)).0)),
        kind: Some(pb::resume_name_lookup::Kind::Value(1)),
    };
    assert!(matches!(
        NameLookupResult::try_from(out_of_range),
        Err(ProtoConvertError::InvalidValue { field: "Arena", .. })
    ));
    let undefined = pb::ResumeNameLookup {
        values: None,
        kind: Some(pb::resume_name_lookup::Kind::Undefined(pb::Unit {})),
    };
    assert!(matches!(
        NameLookupResult::try_from(undefined),
        Ok(NameLookupResult::Undefined)
    ));
    let error = pb::ResumeNameLookup {
        values: None,
        kind: Some(pb::resume_name_lookup::Kind::Error(
            (&MontyException::new(ExcType::KeyError, Some("boom".to_owned()))).into(),
        )),
    };
    let back = NameLookupResult::try_from(error).unwrap();
    let NameLookupResult::Error(exc) = back else {
        panic!("expected Error, got {back:?}");
    };
    assert_eq!(exc.exc_type(), ExcType::KeyError);
    assert_eq!(exc.message(), Some("boom"));
    // an error arm resolves its name like any exception crossing the wire
    let unknown = pb::ResumeNameLookup {
        values: None,
        kind: Some(pb::resume_name_lookup::Kind::Error(raised("NotARealError", None))),
    };
    let NameLookupResult::Error(exc) = NameLookupResult::try_from(unknown).unwrap() else {
        panic!("expected Error");
    };
    assert_eq!(exc.exc_type(), ExcType::Exception);
    assert_eq!(exc.message(), Some("NotARealError"));
}

/// The arena is flat, so nesting is not bounded by prost's recursion limit:
/// a chain far deeper than any tree message could carry decodes inside the
/// deepest legitimate frame wrapper (`Request` → `Feed`).
#[test]
fn deep_values_cross_the_wire() {
    let mut graph = MontyGraph::new();
    let mut id = graph.push(MontyNode::Int(1));
    for _ in 0..10_000 {
        id = graph.push(MontyNode::List(vec![id]));
    }
    assert_graph_round_trip(&graph);
    let mut inputs = NamedValues::new();
    inputs.push("v", unstable::object_from_graph(graph, id).unwrap());
    let (refs, values) = named_values_to_proto(inputs.clone());
    let request = pb::ClientRequest {
        kind: Some(pb::client_request::Kind::Feed(pb::Feed {
            code: String::new(),
            inputs: refs,
            values: Some(values),
            skip_type_check: false,
            cwd: "/work".to_owned(),
            async_functions: Vec::new().into(),
            stream_async_calls: false,
            resolve_type_check_imports: false,
        })),
        traceparent: None,
    };
    let back = decode_frame::<pb::ClientRequest>(request.encode_to_vec().as_slice()).expect("deep feed decodes");
    let Some(pb::client_request::Kind::Feed(feed)) = back.kind else {
        panic!("expected a feed");
    };
    assert_eq!(named_values_from_proto(feed.inputs, feed.values).unwrap(), inputs);
}

/// A sub-object referenced twice is one node referenced twice, on the wire as
/// in the arena: the doubling ladder stays linear.
#[test]
fn shared_nodes_stay_shared_on_the_wire() {
    let mut graph = MontyGraph::new();
    let mut x = graph.push(MontyNode::Int(0));
    for _ in 0..20 {
        x = graph.push(MontyNode::List(vec![x, x]));
    }
    assert_eq!(graph.len(), 21);
    let bytes = WireArena::new(graph.clone()).encode_to_vec();
    assert!(bytes.len() < 200, "{} bytes", bytes.len());
    assert_graph_round_trip(&graph);
    let cycle = MontyGraph::from_nodes(vec![
        MontyNode::Cycle("[...]".to_owned()),
        MontyNode::List(vec![NodeId(0)]),
    ]);
    assert_graph_round_trip(&cycle.unwrap());
}

/// Hostile arenas are rejected by `into_graph`, never trusted: an index that
/// is not lower than its holder, a root outside the arena, a class instance
/// whose class is not a class node, and a node with no kind.
#[test]
fn invalid_arenas_are_rejected() {
    let decode = |nodes: Vec<MontyNode>| {
        let bytes = WireArena(nodes.into()).encode_to_vec();
        decode_frame::<WireArena>(bytes.as_slice())
            .expect("structurally valid")
            .into_graph()
            .map_err(|err| err.to_string())
    };
    assert_eq!(
        decode(vec![MontyNode::List(vec![NodeId(0)])]).unwrap_err(),
        "invalid value for Arena: value node 0 references node 0, which is not below it"
    );
    assert_eq!(
        decode(vec![MontyNode::Int(1), MontyNode::List(vec![NodeId(7)])]).unwrap_err(),
        "invalid value for Arena: value node 1 references node 7, which is not below it"
    );
    assert_eq!(
        decode(vec![
            MontyNode::Int(1),
            MontyNode::ClassInstance {
                class_type: NodeId(0),
                instance_id: MontyUuid::from_u128(1),
                attrs: vec![],
            },
        ])
        .unwrap_err(),
        "invalid value for Arena: class instance node 1 does not point at a class type"
    );
    // an empty arena decodes, but no root can index it
    let empty = pb::Complete {
        value: 0,
        values: Some(WireArena::default()),
    };
    assert_eq!(
        MontyObject::try_from(empty).unwrap_err().to_string(),
        "invalid value for Arena: value root 0 is out of range for an arena of 0 nodes"
    );
    let absent = pb::Complete { value: 0, values: None };
    assert!(matches!(
        MontyObject::try_from(absent),
        Err(ProtoConvertError::MissingField("Complete.values"))
    ));
}

// =============================================================================
// OsCall conversions — the typed wire arms and `OsFunctionCall` map 1:1.
// =============================================================================

/// Asserts `call` survives `OsFunctionCall -> wire bytes -> OsFunctionCall`
/// through the generated `OsCall` message. Compared via `Debug` since
/// `OsFunctionCall` has no `PartialEq`.
#[track_caller]
fn assert_os_call_round_trip(call: OsFunctionCall) {
    let expected = format!("{call:?}");
    let position = SourceRange {
        filename: "main.py".to_owned(),
        start: 10,
        end: 18,
    };
    let bytes = os_call_to_proto(3, call, false, &position).encode_to_vec();
    let decoded = decode_frame::<pb::OsCall>(bytes.as_slice()).expect("wire bytes -> OsCall failed");
    let back = decoded.position.clone().expect("the position survives the wire");
    assert_eq!(SourceRange::from(back), position);
    let (call_id, back) = os_call_from_proto(decoded).expect("wire call -> OsFunctionCall failed");
    assert_eq!(call_id, 3);
    assert_eq!(format!("{back:?}"), expected);
}

#[test]
fn os_calls_round_trip_all_variants() {
    let mut kinds_by_name = HashMap::new();
    let p = || MontyPath::new("/mnt/data/f.txt".to_owned());
    for call in [
        OsFunctionCall::Exists(p()),
        OsFunctionCall::IsFile(p()),
        OsFunctionCall::IsDir(p()),
        OsFunctionCall::IsSymlink(p()),
        OsFunctionCall::ReadText(p()),
        OsFunctionCall::ReadBytes(p()),
        OsFunctionCall::Stat(p()),
        OsFunctionCall::Iterdir(p()),
        OsFunctionCall::Resolve(p()),
        OsFunctionCall::Absolute(p()),
        OsFunctionCall::Unlink(p()),
        OsFunctionCall::Rmdir(p()),
        OsFunctionCall::WriteText(PathStringDataArgs {
            path: p(),
            data: "hello".to_owned(),
        }),
        OsFunctionCall::AppendText(PathStringDataArgs {
            path: p(),
            data: String::new(),
        }),
        OsFunctionCall::WriteBytes(PathBytesDataArgs {
            path: p(),
            data: vec![1, 2, 3],
        }),
        OsFunctionCall::AppendBytes(PathBytesDataArgs {
            path: p(),
            data: vec![],
        }),
        OsFunctionCall::Mkdir(MkdirCallArgs {
            path: p(),
            parents: true,
            exist_ok: false,
        }),
        OsFunctionCall::Rename(RenameCallArgs {
            src: p(),
            dst: MontyPath::new("/mnt/data/g.txt".to_owned()),
        }),
        OsFunctionCall::Getenv(GetenvArgs {
            key: "HOME".to_owned(),
            default: MontyObject::none(),
        }),
        OsFunctionCall::Getenv(GetenvArgs {
            key: "PATH".to_owned(),
            default: MontyObject::list([MontyObject::int(1)]),
        }),
        OsFunctionCall::GetEnviron,
        OsFunctionCall::DateToday,
        OsFunctionCall::DateTimeNow(None),
        OsFunctionCall::DateTimeNow(Some(MontyTimeZone {
            offset_seconds: 3600,
            name: Some("CET".to_owned()),
        })),
        OsFunctionCall::Urandom(UrandomArgs { size: 2496 }),
        OsFunctionCall::Scan(ScanArgs::listing(p(), Some(1), false)),
        OsFunctionCall::Scan(ScanArgs::listing(p(), None, true)),
        OsFunctionCall::Scan(ScanArgs::glob(
            p(),
            vec!["**".to_owned(), "*.py".to_owned(), String::new()],
            Some(false),
            true,
        )),
        OsFunctionCall::Sleep(Duration::ZERO),
        OsFunctionCall::Sleep(Duration::from_nanos(1)),
        OsFunctionCall::Sleep(Duration::from_millis(1_500)),
        OsFunctionCall::AsyncSleep(Duration::ZERO),
        OsFunctionCall::AsyncSleep(Duration::from_secs_f64(0.25)),
        OsFunctionCall::SystemSleep(Duration::from_millis(1_500)),
        OsFunctionCall::AsyncSystemSleep(Duration::from_secs_f64(0.25)),
        // the longest length either sleep accepts survives the f64 seconds on the wire
        OsFunctionCall::Sleep(sleep_duration(MAX_SLEEP_SECONDS).unwrap()),
        OsFunctionCall::AsyncSleep(sleep_duration_saturating(f64::INFINITY).unwrap()),
        OsFunctionCall::Import(ImportArgs::new("tools")),
        OsFunctionCall::Import(ImportArgs {
            module: "pkg.sub".to_owned(),
            search_path: vec!["/proj/pkg".to_owned(), "/lib".to_owned()],
        }),
        OsFunctionCall::GetTypeHints(TypeHintsTarget::Function("fetch".to_owned())),
        OsFunctionCall::GetTypeHints(TypeHintsTarget::Class(MontyUuid::from_u128(7))),
    ]
    .into_iter()
    // every caller, so a new one cannot be added without a wire round trip
    .chain(TimeCaller::iter().map(OsFunctionCall::Time))
    {
        // hosts dispatch on the name, so it must identify the kind
        let kind = kinds_by_name
            .entry(call.name())
            .or_insert_with(|| mem::discriminant(&call));
        assert_eq!(
            *kind,
            mem::discriminant(&call),
            "two call kinds share the name {}",
            call.name()
        );
        assert_os_call_round_trip(call);
    }
}

/// The byte count is unsigned on the wire, so the client cannot see a
/// negative one; a count above `i64::MAX` from a compromised worker still
/// converts, reaching the host handler as an exact `BigInt` for its cap to
/// reject.
#[test]
fn os_call_urandom_size_above_i64_converts_exactly() {
    let call = OsFunctionCall::Urandom(UrandomArgs { size: u64::MAX });
    assert_os_call_round_trip(call.clone());
    let args = call.to_args();
    assert_eq!(args.arg(0).unwrap(), MontyObject::bigint(BigInt::from(u64::MAX)));
    assert_eq!(args.args().count(), 1);
    assert_eq!(args.kwargs().count(), 0);
    let args = OsFunctionCall::Urandom(UrandomArgs { size: 2496 }).to_args();
    assert_eq!(args.arg(0).unwrap(), MontyObject::int(2496));
}

/// A worker that lies about a sleep length is refused rather than handed on: a
/// host would convert these to its own duration type, and the obvious
/// conversions panic on all three.
#[test]
fn os_call_conversion_rejects_impossible_sleep_lengths() {
    for seconds in [f64::NAN, -1.0, f64::INFINITY, 1e18] {
        let sleep = pb::os_call::Call::Sleep(pb::os_call::Sleep { seconds });
        assert!(
            matches!(
                OsFunctionCall::try_from(sleep),
                Err(ProtoConvertError::InvalidValue {
                    field: "Sleep.seconds",
                    ..
                })
            ),
            "{seconds} should not decode as a sleep length"
        );
        let async_sleep = pb::os_call::Call::AsyncSleep(pb::os_call::AsyncSleep { delay: seconds });
        assert!(
            matches!(
                OsFunctionCall::try_from(async_sleep),
                Err(ProtoConvertError::InvalidValue {
                    field: "AsyncSleep.delay",
                    ..
                })
            ),
            "{seconds} should not decode as an async sleep delay"
        );
    }
}

#[test]
fn os_call_open_round_trips_all_modes() {
    // Only the modes `FromStr` produces — the `+` update modes are reserved
    // and unreachable from user input.
    for mode in ["r", "rb", "w", "wb", "a", "ab"] {
        assert_os_call_round_trip(OsFunctionCall::Open(OpenCallArgs {
            path: MontyPath::new("/mnt/data/f.txt".to_owned()),
            mode: mode.parse().unwrap(),
        }));
    }
}

#[test]
fn os_call_create_exclusive_round_trips_modes_and_permissions() {
    for mode in ["r", "rb", "w", "wb", "a", "ab", "w+b"] {
        for permissions in [0, 0o600, 0o666] {
            assert_os_call_round_trip(OsFunctionCall::CreateExclusive(CreateExclusiveCallArgs {
                path: "/mnt/new".into(),
                mode: mode.parse().unwrap(),
                permissions,
            }));
        }
    }
}

#[test]
fn positional_writes_round_trip_and_reject_overflow() {
    assert_os_call_round_trip(OsFunctionCall::WriteBytesAt(monty_types::WriteBytesAtArgs {
        path: "/mnt/file".into(),
        offset: 7,
        data: b"abc".to_vec(),
    }));
    for (offset, data) in [(u64::MAX, vec![]), (i64::MAX as u64, vec![0])] {
        let call = pb::os_call::Call::WriteBytesAt(pb::os_call::WriteBytesAt {
            path: "/mnt/file".to_owned(),
            offset,
            data: data.into(),
        });
        assert!(matches!(
            OsFunctionCall::try_from(call),
            Err(ProtoConvertError::InvalidValue {
                field: "WriteBytesAt.offset",
                ..
            })
        ));
    }
}

#[test]
fn os_call_create_exclusive_rejects_malformed_arguments() {
    for mode in ["x", "w+", "", "invalid"] {
        let call = pb::os_call::Call::CreateExclusive(pb::os_call::CreateExclusive {
            path: "/mnt/new".to_owned(),
            mode: mode.to_owned(),
            permissions: 0o600,
        });
        assert!(matches!(
            OsFunctionCall::try_from(call),
            Err(ProtoConvertError::InvalidFileMode(_))
        ));
    }
    for permissions in [0o001, 0o010, 0o100, 0o777, 0o1000, 0o7777, u32::MAX] {
        let call = pb::os_call::Call::CreateExclusive(pb::os_call::CreateExclusive {
            path: "/mnt/new".to_owned(),
            mode: "w".to_owned(),
            permissions,
        });
        assert!(matches!(
            OsFunctionCall::try_from(call),
            Err(ProtoConvertError::InvalidValue {
                field: "CreateExclusive.permissions",
                ..
            })
        ));
    }
    // An older schema discards the unknown arm. Conversion must reject a missing call,
    // never reinterpret it as an ordinary open that could truncate an existing file.
    let missing = pb::OsCall {
        call: None,
        ..Default::default()
    };
    assert!(matches!(
        os_call_from_proto(missing),
        Err(ProtoConvertError::MissingField("OsCall.call"))
    ));
}

#[test]
fn os_call_conversion_rejects_invalid_payloads() {
    // A bogus open mode the worker could never produce.
    let bad_mode = pb::os_call::Call::Open(pb::os_call::Open {
        path: "/mnt/data/f.txt".to_owned(),
        mode: "q".to_owned(),
    });
    assert!(matches!(
        OsFunctionCall::try_from(bad_mode),
        Err(ProtoConvertError::InvalidFileMode(mode)) if mode == "q"
    ));
    // os.getenv always carries a default (None when the sandbox omitted it),
    // which indexes the envelope's arena: absent, or out of range, is rejected.
    let getenv = |values| pb::OsCall {
        call_id: 1,
        values,
        allow_eager_await: false,
        call: Some(pb::os_call::Call::Getenv(pb::os_call::Getenv {
            key: "HOME".to_owned(),
            default: 1,
        })),
        position: None,
    };
    assert!(matches!(
        os_call_from_proto(getenv(None)),
        Err(ProtoConvertError::MissingField("OsCall.values"))
    ));
    let one_node = WireArena::new(unstable::into_graph_parts(MontyObject::none()).0);
    assert!(matches!(
        os_call_from_proto(getenv(Some(one_node))),
        Err(ProtoConvertError::InvalidValue { field: "Arena", .. })
    ));
}

#[test]
fn shutdown_event_round_trips() {
    let event = pb::WorkerEvent {
        kind: Some(pb::worker_event::Kind::Shutdown(pb::ShutdownDump {
            dump: Some(vec![1, 2, 3].into()),
        })),
        ..Default::default()
    };
    let back = decode_frame::<pb::WorkerEvent>(event.encode_to_vec().as_slice()).expect("ShutdownDump event decodes");
    assert_eq!(back, event);
    // a shutdown with nothing to dump (no session yet) also round-trips
    let bare = pb::WorkerEvent {
        kind: Some(pb::worker_event::Kind::Shutdown(pb::ShutdownDump { dump: None })),
        ..Default::default()
    };
    let back = decode_frame::<pb::WorkerEvent>(bare.encode_to_vec().as_slice()).expect("bare ShutdownDump decodes");
    assert_eq!(back, bare);
}

/// A stubs ask naming a module twice is refused: a host runs one factory per
/// name, and a compromised worker must not multiply that work.
#[test]
fn a_stubs_ask_repeating_a_module_is_rejected() {
    let call = pb::os_call::Call::ImportStubs(pb::os_call::ImportStubs {
        modules: ["tools", "other", "tools"].map(str::to_owned).into_iter().collect(),
        file: None,
    });
    assert_eq!(
        OsFunctionCall::try_from(call).unwrap_err().to_string(),
        "invalid value for ImportStubs.modules: module \"tools\" is asked about twice"
    );
}

#[test]
fn import_stubs_file_form_round_trips_and_cannot_mix_with_host_names() {
    assert_os_call_round_trip(OsFunctionCall::ImportTypeFile(ImportArgs {
        module: "pkg.helpers".to_owned(),
        search_path: vec!["/mnt/pkg".to_owned()],
    }));
    let call = pb::os_call::Call::ImportStubs(pb::os_call::ImportStubs {
        modules: ["tools".to_owned()].into_iter().collect(),
        file: Some(pb::os_call::Import {
            module: "pkg.helpers".to_owned(),
            search_path: ["/mnt/pkg".to_owned()].into_iter().collect(),
        }),
    });
    assert_eq!(
        OsFunctionCall::try_from(call).unwrap_err().to_string(),
        "invalid value for ImportStubs.file: file lookup requires a search path and no host module names"
    );
}

/// A `get_type_hints` ask needs a target, and a class id must be a 16-byte uuid.
#[test]
fn a_malformed_type_hints_ask_is_rejected() {
    let call = |target| pb::os_call::Call::GetTypeHints(pb::os_call::GetTypeHints { target });
    assert_eq!(
        OsFunctionCall::try_from(call(None)).unwrap_err().to_string(),
        "missing required field GetTypeHints.target"
    );
    let short_id = pb::os_call::get_type_hints::Target::ClassId(pb::Uuid {
        data: vec![1, 2, 3].into(),
    });
    assert_eq!(
        OsFunctionCall::try_from(call(Some(short_id))).unwrap_err().to_string(),
        "invalid value for GetTypeHints.class_id: uuid must be 16 bytes, got 3"
    );
}

/// A worker predating file imports sends an `import` with no search path, which
/// decodes as one only host modules can answer.
#[test]
fn an_import_without_a_search_path_is_host_modules_only() {
    let legacy = pb::os_call::Import {
        module: "tools".to_owned(),
        ..Default::default()
    };
    let call = OsFunctionCall::try_from(pb::os_call::Call::Import(legacy)).unwrap();
    let OsFunctionCall::Import(args) = call else {
        panic!("expected an import");
    };
    assert_eq!(args, ImportArgs::new("tools"));
    assert_eq!(args.candidates().count(), 0);
}

/// A worker-supplied fixed offset outside `datetime.timezone`'s range is refused
/// before it can reach a host as a `MontyTimeZone`.
#[test]
fn out_of_range_now_timezone_is_rejected() {
    let call = pb::os_call::Call::DateTimeNow(pb::os_call::DateTimeNow {
        tz: Some(pb::TimeZone {
            offset_seconds: i32::MIN,
            name: None,
        }),
    });
    assert_eq!(
        OsFunctionCall::try_from(call).unwrap_err().to_string(),
        "invalid value for TimeZone.offset_seconds: -2147483648 is outside the range -86399..=86399"
    );
}

#[test]
fn source_range_filename_is_capped_on_a_char_boundary() {
    let wire = pb::SourceRange {
        filename: "é".repeat(200),
        start: 1,
        end: 2,
    };
    let range = SourceRange::from(&wire);
    assert_eq!(range.filename, "é".repeat(SourceRange::MAX_FILENAME_LEN / 2));
    assert_eq!((range.start, range.end), (1, 2));
    let odd = format!("x{}", "é".repeat(200));
    assert_eq!(
        SourceRange::new(&odd, 0, 0).filename.len(),
        SourceRange::MAX_FILENAME_LEN - 1
    );
    assert_eq!(SourceRange::new("<python-input-3>", 0, 0).filename, "<python-input-3>");
}
