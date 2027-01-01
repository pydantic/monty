//! Tests for the structured [`JsonErrorData`] payload attached to
//! `json.JSONDecodeError`, which lets hosts rebuild the real CPython
//! exception (`msg`/`doc`/`pos`/`lineno`/`colno`) instead of a message-only
//! fallback. Host-facing payload behavior is invisible to `test_cases/`, so
//! it is pinned here.

use monty::MontyRun;
use monty_types::{CompileOptions, JsonErrorData, MontyException};

/// Runs `code` and returns the resulting `MontyException`.
fn run_exc(code: &str) -> MontyException {
    MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default())
        .unwrap()
        .run_no_limits(vec![])
        .unwrap_err()
}

#[test]
fn json_decode_error_carries_structured_data() {
    let exc = run_exc("import json\njson.loads('[1,\\n2,]')");
    assert_eq!(exc.exc_type().to_string(), "json.JSONDecodeError");
    assert_eq!(
        exc.message(),
        Some("Illegal trailing comma before end of array: line 2 column 2 (char 5)")
    );
    let data = exc.json_data().unwrap();
    assert_eq!(data.msg, "Illegal trailing comma before end of array");
    assert_eq!(data.doc.as_deref(), Some("[1,\n2,]"));
    assert_eq!(data.pos, 5);
    assert_eq!(data.lineno, 2);
    assert_eq!(data.colno, 2);
}

/// `pos`/`colno` count characters like CPython, not `jiter`'s byte offsets —
/// multibyte UTF-8 before the error must not inflate them.
#[test]
fn json_error_positions_count_characters_not_bytes() {
    let exc = run_exc("import json\njson.loads('[\"日本語\", x]')");
    assert_eq!(exc.message(), Some("Expecting value: line 1 column 9 (char 8)"));
    let data = exc.json_data().unwrap();
    assert_eq!(data.doc.as_deref(), Some("[\"日本語\", x]"));
    assert_eq!(data.pos, 8);
    assert_eq!(data.lineno, 1);
    assert_eq!(data.colno, 9);
}

/// A lone surrogate escape is parsed as `\ufffd`, but `doc` keeps the text as given.
#[test]
fn json_error_doc_keeps_lone_surrogate_escapes() {
    let exc = run_exc("import json\njson.loads('[\"\\\\ud83d\", x]')");
    assert_eq!(exc.message(), Some("Expecting value: line 1 column 12 (char 11)"));
    let data = exc.json_data().unwrap();
    assert_eq!(data.doc.as_deref(), Some("[\"\\ud83d\", x]"));
    assert_eq!(data.pos, 11);
}

#[test]
fn json_error_data_survives_reraise() {
    let exc = run_exc("import json\ntry:\n    json.loads('nope')\nexcept ValueError as e:\n    raise e");
    assert_eq!(exc.exc_type().to_string(), "json.JSONDecodeError");
    assert!(exc.json_data().is_some());
}

/// Documents larger than `JsonErrorData::MAX_DOC_LEN` are dropped from the
/// payload (the location fields are kept) so a huge input can't be copied into
/// and pinned by the host exception.
#[test]
fn json_error_doc_omitted_for_huge_documents() {
    let exc = run_exc(&format!(
        "import json\njson.loads('[' + '1,' * {} + 'x')",
        JsonErrorData::MAX_DOC_LEN / 2
    ));
    assert_eq!(exc.exc_type().to_string(), "json.JSONDecodeError");
    let data = exc.json_data().unwrap();
    assert_eq!(data.doc, None);
    assert_eq!(data.pos, JsonErrorData::MAX_DOC_LEN + 1);
}

/// `bytes` input that is not valid UTF-8 cannot be carried as a `str` `doc`;
/// the rest of the payload is still attached.
#[test]
fn json_error_doc_omitted_for_invalid_utf8() {
    let exc = run_exc("import json\njson.loads(b'[1, \\xff]')");
    assert_eq!(exc.exc_type().to_string(), "json.JSONDecodeError");
    let data = exc.json_data().unwrap();
    assert_eq!(data.doc, None);
    assert_eq!(data.pos, 4);
}

/// A manually raised `JSONDecodeError` is message-only — no payload, so hosts
/// fall back to a plain `ValueError`.
#[test]
fn manually_raised_json_decode_error_has_no_data() {
    let exc = run_exc("import json\nraise json.JSONDecodeError('nope')");
    assert_eq!(exc.exc_type().to_string(), "json.JSONDecodeError");
    assert_eq!(exc.json_data(), None);
}

/// `tomllib.TOMLDecodeError` defines the same five attributes, so it rides the
/// same payload; `pos` counts characters of the `\r\n`-normalised document.
#[test]
fn toml_decode_error_carries_structured_data() {
    let exc = run_exc("import tomllib\ntomllib.loads('a = \"☃\"\\r\\nb = [1,,]')");
    assert_eq!(exc.exc_type().to_string(), "tomllib.TOMLDecodeError");
    assert_eq!(exc.message(), Some("Invalid value (at line 2, column 8)"));
    let data = exc.json_data().unwrap();
    assert_eq!(data.msg, "Invalid value");
    assert_eq!(data.doc.as_deref(), Some("a = \"☃\"\nb = [1,,]"));
    assert_eq!(data.pos, 15);
    assert_eq!(data.lineno, 2);
    assert_eq!(data.colno, 8);
}

/// An error past the last character reports `end of document` while still
/// carrying CPython's `pos`, which can exceed the document length.
#[test]
fn toml_decode_error_at_end_of_document() {
    let exc = run_exc("import tomllib\ntomllib.loads('a = \"\\\\')");
    assert_eq!(exc.message(), Some("Unescaped '\\' in a string (at end of document)"));
    let data = exc.json_data().unwrap();
    assert_eq!(data.doc.as_deref(), Some("a = \"\\"));
    assert_eq!((data.pos, data.lineno, data.colno), (7, 1, 8));

    // The escape steps over a whole multibyte character, as CPython's two-character `pos += 2`.
    let exc = run_exc("import tomllib\ntomllib.loads('a = \"\\\\é')");
    assert_eq!(exc.message(), Some("Unescaped '\\' in a string (at end of document)"));
    let data = exc.json_data().unwrap();
    assert_eq!((data.pos, data.lineno, data.colno), (7, 1, 8));
}
