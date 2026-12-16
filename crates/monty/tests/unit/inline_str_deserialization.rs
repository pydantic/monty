use serde::{
    Deserialize,
    de::value::{BytesDeserializer, Error},
};

use super::InlineStr;

#[test]
fn serde_bytes_deserialize_as_inline_text() {
    let text = "éééééééa";
    let bytes = BytesDeserializer::<Error>::new(text.as_bytes());
    let decoded = InlineStr::deserialize(bytes).unwrap();
    assert_eq!(decoded.as_str(), text);
    assert!(!decoded.is_ascii());
}

#[test]
fn interned_inline_strings_keep_their_identity_across_dumps() {
    for len in 2..=InlineStr::CAPACITY {
        for text in ["x".repeat(len), format!("é{}", "x".repeat(len - 2))] {
            let computed = InlineStr::new(&text).unwrap();
            let literal = computed.interned();
            let encoded = minicbor_serde::to_vec(literal).unwrap();
            let restored: InlineStr = minicbor_serde::from_slice(&encoded).unwrap();
            assert_eq!(restored, literal);
            assert_ne!(restored, computed);
            assert_eq!(restored.as_str(), text);
            assert_eq!(restored.is_ascii(), text.is_ascii());
            assert_eq!(restored.char_len(), text.chars().count());
        }
    }
}

#[test]
fn serde_bytes_require_utf8_within_inline_capacity() {
    let invalid = BytesDeserializer::<Error>::new(&[0xff]);
    let error = InlineStr::deserialize(invalid).unwrap_err();
    assert_eq!(error.to_string(), "invalid value: byte array, expected a string");

    let too_long = BytesDeserializer::<Error>::new(b"abcdefghijklmnop");
    let error = InlineStr::deserialize(too_long).unwrap_err();
    assert_eq!(error.to_string(), "inline string exceeds capacity");
}
