//! Text and byte strings used as regex patterns, subjects and replacements.

use std::fmt::{self, Write};

use fancy_regex::Input;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Visitor};

use crate::{
    bytecode::VM,
    exception_private::RunResult,
    heap::{Heap, HeapReader},
    types::{
        ByteArray, Bytes, MemoryView,
        bytes::bytes_repr_fmt,
        str::{InlineStr, string_repr_fmt},
    },
    value::Value,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ReText<S = String, B = Vec<u8>> {
    Str(S),
    Bytes(B),
}

pub(crate) type ReInput<'a> = ReText<&'a str, &'a [u8]>;

impl ReText {
    pub(crate) fn as_input(&self) -> ReInput<'_> {
        match self {
            Self::Str(s) => ReInput::Str(s),
            Self::Bytes(b) => ReInput::Bytes(b),
        }
    }

    pub(crate) fn is_bytes(&self) -> bool {
        matches!(self, Self::Bytes(_))
    }
}

impl<'a> ReInput<'a> {
    pub(crate) fn from_value(value: &'a Value, vm: &'a VM<'_>) -> Option<Self> {
        value
            .as_str(vm)
            .map(Self::Str)
            .or_else(|| value.as_bytes(vm).map(Self::Bytes))
    }

    /// Patterns must be immutable. Subjects and replacements accept contiguous buffers.
    pub(crate) fn from_subject(value: &'a Value, vm: &'a VM<'_>) -> RunResult<Option<Self>> {
        Ok(value
            .as_str(vm)
            .map(Self::Str)
            .or(value.contiguous_buffer(vm)?.map(Self::Bytes)))
    }

    pub(crate) fn as_bytes(self) -> &'a [u8] {
        match self {
            Self::Str(s) => s.as_bytes(),
            Self::Bytes(b) => b,
        }
    }

    pub(crate) fn len(self) -> usize {
        self.as_bytes().len()
    }

    pub(crate) fn is_bytes(self) -> bool {
        matches!(self, Self::Bytes(_))
    }

    /// Whether byte offsets are also Python positions in this subject.
    pub(crate) fn byte_offsets(self) -> bool {
        match self {
            Self::Str(s) => s.is_ascii(),
            Self::Bytes(_) => true,
        }
    }

    /// Borrows a slice using the engine's byte offsets into the subject.
    pub(crate) fn slice(self, start: usize, end: usize) -> Self {
        match self {
            Self::Str(s) => Self::Str(&s[start..end]),
            Self::Bytes(b) => Self::Bytes(&b[start..end]),
        }
    }

    /// A result spanning the original subject can reuse immutable storage.
    /// A bytearray must produce an independent bytes object.
    pub(crate) fn unchanged_result(self, subject: &Value, heap: &HeapReader<'_>) -> RunResult<Value> {
        if subject.get_as::<ByteArray>(heap).is_some() || subject.get_as::<MemoryView>(heap).is_some() {
            self.to_value(heap)
        } else {
            Ok(subject.clone_with_heap(heap))
        }
    }

    /// Copies this slice into a Python value, preflighting any heap buffer.
    pub(crate) fn to_value(self, heap: &HeapReader<'_>) -> RunResult<Value> {
        if self.is_bytes() || self.len() > InlineStr::CAPACITY {
            heap.tracker().check_allocation(self.len())?;
        }
        Ok(self.copy_value(heap))
    }

    pub(crate) fn repr_fmt(self, f: &mut impl Write) -> fmt::Result {
        match self {
            Self::Str(s) => string_repr_fmt(s, f),
            Self::Bytes(b) => bytes_repr_fmt(b, f),
        }
    }

    /// Copies a slice into a Python value after the caller has preflighted the result.
    pub(crate) fn copy_value(self, heap: &Heap) -> Value {
        match self {
            Self::Str(s) => Value::from_str(s, heap),
            Self::Bytes(b) => Bytes::allocate(b.to_vec(), heap),
        }
    }

    /// Gives an output buffer the input's Python type. Text output must be valid UTF-8.
    pub(crate) fn output_value(self, output: Vec<u8>, heap: &Heap) -> Value {
        if self.is_bytes() {
            Bytes::allocate(output, heap)
        } else {
            Value::from_str(String::from_utf8(output).expect("text regex output is UTF-8"), heap)
        }
    }
}

/// Asks the engine for spans regardless of the subject's Python type.
impl Input for ReInput<'_> {
    type Match<'t>
        = (usize, usize)
    where
        Self: 't;

    fn len(&self) -> usize {
        (*self).len()
    }

    fn as_bytes(&self) -> &[u8] {
        (*self).as_bytes()
    }

    fn is_char_boundary(&self, ix: usize) -> bool {
        match self {
            Self::Str(s) => s.is_char_boundary(ix),
            Self::Bytes(b) => Input::is_char_boundary(*b, ix),
        }
    }

    fn is_ascii(&self) -> bool {
        self.as_bytes().is_ascii()
    }

    fn prev_codepoint_ix(&self, i: usize) -> usize {
        match self {
            Self::Str(s) => Input::prev_codepoint_ix(*s, i),
            Self::Bytes(b) => Input::prev_codepoint_ix(*b, i),
        }
    }

    fn make_match(&self, start: usize, end: usize) -> (usize, usize) {
        (start, end)
    }

    fn advance_position(&self, i: usize) -> usize {
        match self {
            Self::Str(s) => Input::advance_position(*s, i),
            Self::Bytes(b) => Input::advance_position(*b, i),
        }
    }
}

impl Serialize for ReText {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Str(s) => serializer.serialize_str(s),
            Self::Bytes(b) => serializer.serialize_bytes(b),
        }
    }
}

impl<'de> Deserialize<'de> for ReText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // CBOR distinguishes text strings from byte strings even when the bytes are valid UTF-8.
        // Text strings keep the representation used by dumps before bytes regexes.
        struct ReTextVisitor;

        impl Visitor<'_> for ReTextVisitor {
            type Value = ReText;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a text string or byte string")
            }

            fn visit_str<E>(self, value: &str) -> Result<ReText, E> {
                Ok(ReText::Str(value.to_owned()))
            }

            fn visit_bytes<E>(self, value: &[u8]) -> Result<ReText, E> {
                Ok(ReText::Bytes(value.to_vec()))
            }
        }

        deserializer.deserialize_any(ReTextVisitor)
    }
}
