//! A JSON writer matching pydantic-core's output byte for byte, and the text
//! forms and errors pydantic's JSON mode shares between `dump_json`,
//! `dump_python(mode='json')` and `ValidationError.json()`.
//!
//! pydantic-core serialises through `serde_json`, and jiter's writer follows
//! the same rules rather than the `json` module's: compact separators (`,` and
//! `:`), `serde_json`'s pretty layout under `indent`, non-ASCII text left as
//! UTF-8, control characters escaped as `\uXXXX` save the short forms
//! `\b \f \n \r \t`, floats in their shortest form and `null` for an infinite
//! or NaN float. Output grows through a [`TrackedJson`], so an oversized
//! document fails softly at the resource limit.

use std::{fmt, str};

use jiter::{AsciiFormat, CompactFormat, JsonWriter as Writer, PrettyFormat};
use monty_types::{
    FormatFloat, MontyObject, ObjectRef, ResourceTracker,
    unstable::{self, MontyNode, NodeId},
};
use num_bigint::BigInt;

use crate::{
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    json_buffer::TrackedJson,
    modules::pydantic::iso,
    string_builder::StringBuilder,
    types::long_int::check_bigint_str_digits_limit,
};

/// How a non-finite float is written: `ValidationError.json()` uses the
/// `NaN` / `Infinity` constants, `dump_json` writes `null`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InfNan {
    Null,
    Constants,
}

/// Nesting of inferred values pydantic's recursion guard allows; the next
/// level is `Maximum serialization depth exceeded`, or `"..."` in
/// `ValidationError.json()`.
pub(crate) const RECURSION_LIMIT: usize = 255;

/// Bounds the uninterruptible decimal conversion while accepting more digits than `str(int)`.
const MAX_JSON_INTEGER_BITS: u64 = 128 * 1024;

/// What `ValidationError.json()` writes for a value its recursion guard stops.
const RECURSION_PLACEHOLDER: &str = "...";

/// The buffer and layout of one JSON document, which [`write`](Self::write) fills.
pub(crate) struct JsonDocument<'t> {
    out: TrackedJson<'t>,
    tracker: &'t ResourceTracker,
    /// Spaces per nesting level, `None` for compact output.
    indent: Option<usize>,
    /// Escape every non-ASCII character as `\uXXXX` (`ensure_ascii=True`).
    ensure_ascii: bool,
}

impl<'t> JsonDocument<'t> {
    pub(crate) fn new(indent: Option<usize>, tracker: &'t ResourceTracker) -> Self {
        Self {
            out: TrackedJson::new(tracker),
            tracker,
            indent,
            ensure_ascii: false,
        }
    }

    /// Escapes non-ASCII text when `ensure_ascii` is set.
    pub(crate) fn with_ensure_ascii(mut self, ensure_ascii: bool) -> Self {
        self.ensure_ascii = ensure_ascii;
        self
    }

    /// Returns the document that `fill` writes.
    pub(crate) fn write(
        mut self,
        inf_nan: InfNan,
        fill: impl FnOnce(&mut JsonWriter<'_, 't>) -> RunResult<()>,
    ) -> RunResult<String> {
        let out = &mut self.out;
        let layout = match (self.ensure_ascii, self.indent) {
            (false, None) => Layout::Compact(Writer::new(out)),
            (false, Some(indent)) => Layout::Pretty(Writer::pretty(out, indent)),
            (true, None) => Layout::AsciiCompact(Writer::with_format(out, AsciiFormat::new(CompactFormat))),
            (true, Some(indent)) => {
                Layout::AsciiPretty(Writer::with_format(out, AsciiFormat::new(PrettyFormat::new(indent))))
            }
        };
        let mut writer = JsonWriter {
            layout,
            tracker: self.tracker,
            key_steps: 0,
            inf_nan,
            unopened: None,
        };
        let result = fill(&mut writer);
        each_layout!(writer.layout, writer => writer.finish());
        result?;
        Ok(self.out.into_string())
    }
}

/// jiter's writer in the layout and escaping a document asked for, each a type of its own.
enum Layout<'a, 't> {
    Compact(Writer<'a, CompactFormat, TrackedJson<'t>>),
    Pretty(Writer<'a, PrettyFormat, TrackedJson<'t>>),
    AsciiCompact(Writer<'a, AsciiFormat<CompactFormat>, TrackedJson<'t>>),
    AsciiPretty(Writer<'a, AsciiFormat<PrettyFormat>, TrackedJson<'t>>),
}

/// Evaluates `$call` with `$writer` bound to the jiter writer of `$layout`.
macro_rules! each_layout {
    ($layout:expr, $writer:ident => $call:expr) => {
        match $layout {
            Layout::Compact($writer) => $call,
            Layout::Pretty($writer) => $call,
            Layout::AsciiCompact($writer) => $call,
            Layout::AsciiPretty($writer) => $call,
        }
    };
}
use each_layout;

/// Writes the values of one JSON document, in document order.
pub(crate) struct JsonWriter<'a, 't> {
    layout: Layout<'a, 't>,
    tracker: &'t ResourceTracker,
    key_steps: usize,
    inf_nan: InfNan,
    /// The container begun last, while nothing has been written inside it.
    unopened: Option<Container>,
}

/// Which bracket a container that has been begun is waiting to write.
#[derive(Clone, Copy)]
enum Container {
    Array,
    Object,
}

impl JsonWriter<'_, '_> {
    pub(crate) fn null(&mut self) -> RunResult<()> {
        self.open()?;
        each_layout!(&mut self.layout, writer => writer.write_null())
    }

    pub(crate) fn bool(&mut self, value: bool) -> RunResult<()> {
        self.open()?;
        each_layout!(&mut self.layout, writer => writer.write_bool(value))
    }

    pub(crate) fn int(&mut self, value: i64) -> RunResult<()> {
        self.open()?;
        each_layout!(&mut self.layout, writer => writer.write_i64(value))
    }

    pub(crate) fn bigint(&mut self, value: &BigInt) -> RunResult<()> {
        if value.bits() > MAX_JSON_INTEGER_BITS {
            let surface = if self.inf_nan == InfNan::Constants {
                Surface::ErrorJson
            } else {
                Surface::DumpJson
            };
            return Err(surface.serde_error(format_args!("integer exceeds {MAX_JSON_INTEGER_BITS}-bit limit")));
        }
        self.raw(&value.to_string())
    }

    /// A float in `serde_json`'s form; a non-finite one follows [`InfNan`].
    pub(crate) fn float(&mut self, value: f64) -> RunResult<()> {
        if value.is_finite() {
            self.open()?;
            each_layout!(&mut self.layout, writer => writer.write_f64(value))
        } else if self.inf_nan == InfNan::Null {
            self.null()
        } else if value.is_nan() {
            self.raw("NaN")
        } else if value.is_sign_negative() {
            self.raw("-Infinity")
        } else {
            self.raw("Infinity")
        }
    }

    pub(crate) fn string(&mut self, value: &str) -> RunResult<()> {
        self.open()?;
        each_layout!(&mut self.layout, writer => writer.write_str(value))
    }

    pub(crate) fn begin_array(&mut self) -> RunResult<()> {
        self.open()?;
        self.unopened = Some(Container::Array);
        Ok(())
    }

    pub(crate) fn end_array(&mut self) -> RunResult<()> {
        if self.unopened.take().is_some() {
            self.raw("[]")
        } else {
            each_layout!(&mut self.layout, writer => writer.end_array())
        }
    }

    pub(crate) fn begin_object(&mut self) -> RunResult<()> {
        self.open()?;
        self.unopened = Some(Container::Object);
        Ok(())
    }

    pub(crate) fn end_object(&mut self) -> RunResult<()> {
        if self.unopened.take().is_some() {
            self.raw("{}")
        } else {
            each_layout!(&mut self.layout, writer => writer.end_object())
        }
    }

    /// Writes the bracket of a container that has just been begun, now that
    /// it has a first member. jiter follows an opening bracket with the first
    /// member's indentation, which an empty container must not pay for.
    fn open(&mut self) -> RunResult<()> {
        match self.unopened.take() {
            Some(Container::Array) => each_layout!(&mut self.layout, writer => writer.start_array()),
            Some(Container::Object) => each_layout!(&mut self.layout, writer => writer.start_object()),
            None => Ok(()),
        }
    }

    /// Writes an object key and its separator, leaving the value to the caller.
    pub(crate) fn key(&mut self, key: &str) -> RunResult<()> {
        self.open()?;
        each_layout!(&mut self.layout, writer => writer.write_key(key))
    }

    /// Writes a `ValidationError` payload value as pydantic's `json()` does:
    /// inferred as `dump_json` infers, but a value of no JSON type writes its
    /// text, and a reference back to an enclosing container, or nesting past
    /// [`RECURSION_LIMIT`], writes `"..."`.
    pub(crate) fn object(&mut self, value: &MontyObject) -> RunResult<()> {
        self.node(value.as_ref(), 1)
    }

    /// Writes ASCII text that is already a JSON value.
    fn raw(&mut self, json: &str) -> RunResult<()> {
        self.open()?;
        each_layout!(&mut self.layout, writer => writer.write_raw_ascii(json.as_bytes()))
    }

    /// One payload node, `depth` inferred values down.
    fn node(&mut self, value: ObjectRef<'_>, depth: usize) -> RunResult<()> {
        if depth > RECURSION_LIMIT {
            return self.string(RECURSION_PLACEHOLDER);
        }
        match unstable::node(value) {
            MontyNode::None => self.null(),
            MontyNode::Bool(b) => self.bool(*b),
            MontyNode::Int(i) => self.int(*i),
            MontyNode::BigInt(b) => self.bigint(b),
            MontyNode::Float(f) => self.float(*f),
            MontyNode::String(s) | MontyNode::Repr(s) | MontyNode::Path(s) | MontyNode::Decimal(s) => self.string(s),
            MontyNode::Cycle(_) => self.string(RECURSION_PLACEHOLDER),
            MontyNode::Bytes(b) => self.string(Surface::ErrorJson.utf8_value(b)?),
            MontyNode::List(items) | MontyNode::Tuple(items) | MontyNode::Set(items) | MontyNode::FrozenSet(items) => {
                self.array(value, items, depth)
            }
            MontyNode::NamedTuple { values, .. } => self.array(value, values, depth),
            MontyNode::Dict(pairs) => {
                self.begin_object()?;
                for (key, item) in pairs {
                    let mut text = StringBuilder::new(self.tracker);
                    self.node_key(unstable::child(value, *key), depth + 1, &mut text)?;
                    self.key(&text.finish_raw()?)?;
                    self.node(unstable::child(value, *item), depth + 1)?;
                }
                self.end_object()
            }
            other => self.string(&node_text(value, other)),
        }
    }

    fn array(&mut self, holder: ObjectRef<'_>, items: &[NodeId], depth: usize) -> RunResult<()> {
        self.begin_array()?;
        for item in items {
            self.node(unstable::child(holder, *item), depth + 1)?;
        }
        self.end_array()
    }

    /// Writes a payload dict key, joining tuple items with commas.
    fn node_key(&mut self, key: ObjectRef<'_>, depth: usize, out: &mut StringBuilder<'_>) -> RunResult<()> {
        self.key_steps += 1;
        self.tracker.check_memory_time_every(self.key_steps)?;
        if depth > RECURSION_LIMIT {
            return Ok(out.push_str(RECURSION_PLACEHOLDER)?);
        }
        let surface = Surface::ErrorJson;
        match unstable::node(key) {
            MontyNode::None => out.push_str("None")?,
            MontyNode::Bool(b) => out.push_str(bool_text(*b))?,
            MontyNode::Int(i) => out.push_str(itoa::Buffer::new().format(*i))?,
            MontyNode::BigInt(b) => out.push_str(&surface.bigint_key(b)?)?,
            MontyNode::Float(f) => out.push_str(&float_key(*f, self.inf_nan))?,
            MontyNode::Cycle(_) => out.push_str(RECURSION_PLACEHOLDER)?,
            MontyNode::Bytes(b) => out.push_str(surface.utf8_key(b)?)?,
            MontyNode::String(s) | MontyNode::Repr(s) | MontyNode::Path(s) | MontyNode::Decimal(s) => {
                out.push_str(s)?;
            }
            MontyNode::Tuple(items) | MontyNode::NamedTuple { values: items, .. } => {
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        out.push(',')?;
                    }
                    self.node_key(unstable::child(key, *item), depth + 1, out)?;
                }
            }
            MontyNode::List(_) => return Err(surface.invalid_key("list")),
            MontyNode::Set(_) => return Err(surface.invalid_key("set")),
            MontyNode::FrozenSet(_) => return Err(surface.invalid_key("frozenset")),
            MontyNode::Dict(_) => return Err(surface.invalid_key("dict")),
            other => out.push_str(&node_text(key, other))?,
        }
        Ok(())
    }
}

/// The text pydantic writes for a scalar node with no JSON type of its own:
/// ISO text, a complex's parts, an exception's message, `str()` of the rest.
/// Snapshots keep the repr of a value they cannot hold, and Monty writes that.
fn node_text(value: ObjectRef<'_>, node: &MontyNode) -> String {
    match node {
        MontyNode::String(s) | MontyNode::Repr(s) | MontyNode::Path(s) | MontyNode::Decimal(s) => s.clone(),
        MontyNode::Complex(c) => complex_text(c.real, c.imag),
        MontyNode::Date(d) => iso::date(d),
        MontyNode::DateTime(dt) => iso::datetime(dt),
        MontyNode::Time(t) => iso::time(t),
        MontyNode::TimeDelta(td) => iso::timedelta(td),
        MontyNode::Exception { exc_type, arg } => match arg {
            Some(arg) => SimpleException::new_msg(*exc_type, arg),
            None => SimpleException::new_none(*exc_type),
        }
        // drop-lint: ignore drop exception_private::SimpleException --
        // The exception was constructed for display and has no chain.
        .py_str(),
        MontyNode::Ellipsis => "Ellipsis".to_owned(),
        MontyNode::NotImplemented => "NotImplemented".to_owned(),
        _ => value.py_repr(),
    }
}

/// Which pydantic entry point is rendering JSON-mode output, which decides
/// how an error met on the way is raised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    /// `dump_python(mode='json')`: the error as it is.
    Python,
    /// `dump_json`: a `PydanticSerializationError`.
    DumpJson,
    /// `ValidationError.json()`: a `ValueError`.
    ErrorJson,
}

impl Surface {
    /// `err` as raised here: past `mode='json'` an exception becomes
    /// `{prefix}{Type}: {message}`. Resource errors and pydantic's own
    /// serialization errors pass through.
    pub(crate) fn wrap(self, err: RunError) -> RunError {
        match err {
            RunError::Exc(raise)
                if self != Self::Python && raise.exc.exc_type() != ExcType::PydanticSerializationError =>
            {
                self.serde_error(format_args!("{}: {}", raise.exc.exc_type(), raise.exc.py_str()))
                // drop-lint: ignore drop exception_private::ExceptionRaise -- TODO: triage
            }
            err => err,
        }
    }

    /// A failure inside `serde_json`, which has no Python exception, after the surface's prefix.
    pub(crate) fn serde_error(self, message: impl fmt::Display) -> RunError {
        let (exc_type, prefix) = match self {
            Self::Python | Self::DumpJson => (ExcType::PydanticSerializationError, "Error serializing to JSON"),
            Self::ErrorJson => (ExcType::ValueError, "Error serializing ValidationError to JSON"),
        };
        SimpleException::new_msg(exc_type, format_args!("{prefix}: {message}")).into()
    }

    /// Bytes as UTF-8 text for a value: a document reports `serde_json`'s
    /// error, `mode='json'` Python's `UnicodeDecodeError`.
    pub(crate) fn utf8_value(self, bytes: &[u8]) -> RunResult<&str> {
        str::from_utf8(bytes).map_err(|err| match self {
            Self::Python => utf8_decode_error(bytes, err),
            Self::DumpJson | Self::ErrorJson => self.serde_error(err),
        })
    }

    /// Bytes as UTF-8 text for a key, which pydantic decodes through Python.
    pub(crate) fn utf8_key(self, bytes: &[u8]) -> RunResult<&str> {
        str::from_utf8(bytes).map_err(|err| self.wrap(utf8_decode_error(bytes, err)))
    }

    /// A big-int key's digits, under the `int` string limit that pydantic's
    /// `str()` of the key meets.
    pub(crate) fn bigint_key(self, big: &BigInt) -> RunResult<String> {
        check_bigint_str_digits_limit(big).map_err(|err| self.wrap(err))?;
        Ok(big.to_string())
    }

    /// pydantic's error for a container used as a key.
    pub(crate) fn invalid_key(self, type_name: &str) -> RunError {
        self.wrap(ExcType::type_error(format!("`{type_name}` not valid as object key")))
    }
}

/// The `UnicodeDecodeError` pydantic raises for bytes that are not UTF-8.
fn utf8_decode_error(bytes: &[u8], err: str::Utf8Error) -> RunError {
    let start = err.valid_up_to();
    let end = err.error_len().map_or(bytes.len(), |len| start + len);
    ExcType::unicode_decode_error("utf-8", bytes, start, end, "invalid utf-8")
}

/// `true` / `false`, a bool's text as a value and as a key.
pub(crate) fn bool_text(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// A float key: Python's `str()` of it, or `None` for a non-finite one when
/// such floats are written as `null`.
pub(crate) fn float_key(value: f64, inf_nan: InfNan) -> String {
    if value.is_finite() || inf_nan == InfNan::Constants {
        FormatFloat(value).to_string()
    } else {
        "None".to_owned()
    }
}

/// pydantic's text for a complex, its parts in Rust's float formatting:
/// `1+2j`, `-0j`, `NaN+infj`; a zero real part is left out.
pub(crate) fn complex_text(real: f64, imag: f64) -> String {
    if real == 0.0 {
        format!("{imag}j")
    } else if imag.is_nan() || imag.is_sign_positive() {
        format!("{real}+{imag}j")
    } else {
        format!("{real}{imag}j")
    }
}
