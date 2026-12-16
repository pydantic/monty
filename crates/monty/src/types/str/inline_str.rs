//! Fixed-capacity UTF-8 strings shared by values, views and iterators.

use std::{fmt, str};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{bytecode::VM, value::Value};

/// UTF-8 text of at most 15 bytes.
/// The tag enum supplies niches so a containing `Value` remains 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct InlineStr {
    tag: InlineTag,
    bytes: [u8; Self::CAPACITY],
}

impl InlineStr {
    pub(crate) const CAPACITY: usize = 15;

    /// Returns `None` when the text exceeds the 15-byte inline capacity.
    pub(crate) fn new(text: &str) -> Option<Self> {
        Self::with_ascii(text, None)
    }

    /// Copies text into inline storage, using the ASCII status if supplied.
    pub(crate) fn with_ascii(text: &str, ascii: Option<bool>) -> Option<Self> {
        let mut bytes = [0; Self::CAPACITY];
        bytes.get_mut(..text.len())?.copy_from_slice(text.as_bytes());

        let ascii = ascii.unwrap_or_else(|| text.is_ascii());
        debug_assert_eq!(ascii, text.is_ascii());
        let tag = InlineTag::from_len(text.len(), ascii)?;
        Some(Self { tag, bytes })
    }

    /// Keep a literal or `sys.intern` result distinct from equal text built at runtime.
    pub(crate) fn interned(mut self) -> Self {
        self.tag = InlineTag::from_repr(self.tag as u8 | 32).expect("inline tag has an interned counterpart");
        self
    }

    pub(crate) fn is_interned(&self) -> bool {
        self.tag as u8 & 32 != 0
    }

    #[inline]
    pub(crate) fn is_ascii(&self) -> bool {
        self.tag.is_ascii()
    }

    pub(crate) fn char_len(&self) -> usize {
        if self.is_ascii() {
            self.tag.byte_len()
        } else {
            self.as_str().chars().count()
        }
    }

    /// Compares without validating UTF-8; non-string operands return `None`.
    pub(crate) fn eq_value(&self, other: &Value, vm: &VM<'_>) -> Option<bool> {
        match other {
            Value::InlineString(other) => Some(self.as_bytes() == other.as_bytes()),
            _ => other.as_str(vm).map(|s| self.as_bytes() == s.as_bytes()),
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.tag.byte_len()]
    }

    pub(crate) fn as_str(&self) -> &str {
        // `with_ascii` is the only constructor: it copies a whole `&str` and records its
        // byte length in the tag, so the stored prefix is always valid UTF-8.
        str::from_utf8(self.as_bytes()).expect("inline string contains valid UTF-8")
    }
}

impl Serialize for InlineStr {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.is_interned() {
            [self.as_str()].serialize(serializer)
        } else {
            serializer.serialize_str(self.as_str())
        }
    }
}

impl<'de> Deserialize<'de> for InlineStr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(InlineStrVisitor)
    }
}

/// Copies decoded text directly into inline storage.
struct InlineStrVisitor;

impl<'de> de::Visitor<'de> for InlineStrVisitor {
    type Value = InlineStr;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
        InlineStr::new(text).ok_or_else(|| E::custom("inline string exceeds capacity"))
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let text: InlineStr = seq.next_element()?.ok_or_else(|| de::Error::invalid_length(0, &self))?;
        Ok(text.interned())
    }

    fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
        let text = str::from_utf8(bytes).map_err(|_| E::invalid_value(de::Unexpected::Bytes(bytes), &self))?;
        self.visit_str(text)
    }
}

/// Bits 0–3 store byte length, bit 4 marks non-ASCII text and bit 5 marks interned text.
/// Tags 64 and above provide niches for `Value`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::FromRepr)]
#[repr(u8)]
enum InlineTag {
    A0,
    A1,
    A2,
    A3,
    A4,
    A5,
    A6,
    A7,
    A8,
    A9,
    A10,
    A11,
    A12,
    A13,
    A14,
    A15,

    // U0 and U1 are impossible: a non-ASCII UTF-8 character needs at least two bytes.
    U2 = 16 + 2,
    U3,
    U4,
    U5,
    U6,
    U7,
    U8,
    U9,
    U10,
    U11,
    U12,
    U13,
    U14,
    U15,

    IA0 = 32,
    IA1,
    IA2,
    IA3,
    IA4,
    IA5,
    IA6,
    IA7,
    IA8,
    IA9,
    IA10,
    IA11,
    IA12,
    IA13,
    IA14,
    IA15,
    IU2 = 32 + 16 + 2,
    IU3,
    IU4,
    IU5,
    IU6,
    IU7,
    IU8,
    IU9,
    IU10,
    IU11,
    IU12,
    IU13,
    IU14,
    IU15,
}

impl InlineTag {
    fn from_len(len: usize, ascii: bool) -> Option<Self> {
        debug_assert!(len <= InlineStr::CAPACITY);
        Self::from_repr(u8::try_from(len).ok()? | if ascii { 0 } else { 16 })
    }

    #[inline]
    fn byte_len(self) -> usize {
        (self as usize) & 15
    }

    #[inline]
    fn is_ascii(self) -> bool {
        (self as u8) & 16 == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{types::StringIterator, value::Value};

    #[test]
    fn capacity_counts_utf8_bytes() {
        assert_eq!(size_of::<InlineStr>(), 16);
        assert_eq!(size_of::<Value>(), 16);
        for text in ["", "a", "é", "abcdefghijklmno", "éééééééa"] {
            assert_eq!(InlineStr::new(text).unwrap().as_str(), text);
        }
        assert!(InlineStr::new("abcdefghijklmnop").is_none());
        assert!(InlineStr::new("éééééééé").is_none());
    }

    #[test]
    fn ascii_tag_and_length_roundtrip() {
        for len in 0..=15 {
            let mut texts = vec!["x".repeat(len)];
            if len >= 2 {
                texts.push(format!("é{}", "x".repeat(len - 2)));
            }
            for text in texts {
                let value = InlineStr::new(&text).unwrap();
                let encoded = minicbor_serde::to_vec(value).unwrap();
                let restored: InlineStr = minicbor_serde::from_slice(&encoded).unwrap();
                for value in [value, restored] {
                    assert_eq!(value.as_bytes().len(), len);
                    assert_eq!(value.is_ascii(), text.is_ascii());
                    assert_eq!(value.char_len(), text.chars().count());
                    assert_eq!(value.as_str(), text);
                }
                assert_eq!(value, restored);
            }
        }
    }

    #[test]
    fn values_serialize_as_text() {
        for length in 0..=15 {
            let text = "x".repeat(length);
            let value = Value::InlineString(InlineStr::new(&text).unwrap());
            let expected = format!(r#"{{"S":"{text}"}}"#);
            assert_eq!(serde_json::to_string(&value).unwrap(), expected);
            let encoded = minicbor_serde::to_vec(&value).unwrap();
            let restored: Value = minicbor_serde::from_slice(&encoded).unwrap();
            assert_eq!(restored.inline_str(), Some(text.as_str()));
        }
    }

    #[test]
    fn deserialization_requires_a_short_string() {
        let long = minicbor_serde::to_vec("x".repeat(16)).unwrap();
        assert!(minicbor_serde::from_slice::<InlineStr>(&long).is_err());
        let wrong_type = minicbor_serde::to_vec(42).unwrap();
        assert!(minicbor_serde::from_slice::<InlineStr>(&wrong_type).is_err());
    }

    #[test]
    fn iterator_roundtrip_preserves_its_position() {
        let stored = serde_json::json!({
            "source": {"Inline": "aé"}, "byte_offset": 1, "ascii": false,
        });
        let iterator: StringIterator = serde_json::from_value(stored.clone()).unwrap();
        let encoded = minicbor_serde::to_vec(&iterator).unwrap();
        let restored: StringIterator = minicbor_serde::from_slice(&encoded).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), stored);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/inline_str_deserialization.rs"]
mod deserialization_tests;
