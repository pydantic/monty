//! Printf-style `%` formatting for `str` and `bytes` (`'%5.2f' % x`, `b'%s' % data`).
//!
//! Directive parsing, argument consumption and error precedence follow
//! CPython's `PyUnicode_Format` and `_PyBytes_FormatEx`, which share a
//! grammar. Directives are ASCII, so scanning works on the template's bytes
//! for both types; the output stays typed as `String` or `Vec<u8>` through the
//! [`Target`] trait. Float digit text comes from the f-string formatters in
//! [`crate::fstring`]; padding happens here because printf pads differently
//! from the format mini-language (zero fill also covers `nan` and `inf`, text
//! right-aligns, integer precision zero-extends).

use std::{
    borrow::Cow,
    fmt::{self, Write},
    ops::Range,
};

use memchr::memchr;
use monty_types::ResourceTracker;
use num_bigint::BigInt;
use num_traits::Signed;
use smallvec::{SmallVec, smallvec};

use crate::{
    bytecode::VM,
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    fstring::{MAX_FLOAT_PRECISION, ParsedFormatSpec, Sign, TypeChar, format_float_e, format_float_f, format_float_g},
    heap::{ContainsHeap, DropWithContext, Heap, HeapData, HeapView},
    py_value::PyValue,
    resource_checks::{check_estimated_size, check_repeat_size},
    string_builder::{BytesBuilder, StringBuilder},
    types::{
        Bytes, LongInt, MemoryView, PyTrait, Type, bytes::bytes_repr_fmt, long_int::check_bits_str_digits_limit,
        str::StringRepr,
    },
    value::{VALUE_SIZE, Value},
};

/// Renders `template % args` for a `str` template.
pub(crate) fn percent_format(template: &str, args: &Value, vm: &mut VM<'_>) -> RunResult<Value> {
    let output = format_template::<StrTarget>(&*vm.heap.protect(template), args, vm)?;
    Ok(Value::from_str(output, vm.heap))
}

/// Renders `template % args` for a bytes or bytearray template.
pub(crate) fn percent_format_bytes<'h>(
    template: &impl HeapView<'h, [u8]>,
    args: &Value,
    vm: &mut VM<'h>,
) -> RunResult<Vec<u8>> {
    format_template::<BytesTarget>(template, args, vm)
}

/// Bytes scanned between tracker clock polls while looking for the next `%`.
const SCAN_CHUNK: usize = 4096;

/// The largest precision CPython's integer formatter accepts (`INT_MAX - 3`);
/// above it `%d` and friends raise `OverflowError` rather than zero-extending.
const MAX_INTEGER_PRECISION: usize = i32::MAX as usize - 3;

/// A `%` formatting target: the template type, its output buffer, and the
/// behaviour that differs between `str` and `bytes` templates. Keeping the
/// output typed per target means the `str` path never re-validates UTF-8.
trait Target: Sized {
    /// `str` or `[u8]`.
    type Template: ?Sized;
    /// `String` or `Vec<u8>`.
    type Output: Default;
    /// The tracked builder for [`Self::Output`].
    type Builder<'t>: OutputBuilder<'t, Output = Self::Output>;

    /// Selects the `bytes` rules: `%b`, `ascii()` for `%r`, the error wording.
    const IS_BYTES: bool;

    /// The template's bytes; every offset the formatter slices at is an ASCII byte.
    fn as_bytes(template: &Self::Template) -> &[u8];
    /// Appends `template[range]` to the output.
    fn push_literal(builder: &mut Self::Builder<'_>, template: &Self::Template, range: Range<usize>) -> RunResult<()>;
    /// A `%(key)` as a value of the template's type.
    fn key_value(template: &Self::Template, range: Range<usize>, heap: &Heap) -> Value;
    /// An ASCII fragment (digits, signs, exponents) as an output value.
    fn from_ascii(text: String) -> Self::Output;
    /// The size of an output fragment in bytes.
    fn byte_len(output: &Self::Output) -> usize;
    /// A `str` fragment cut to the directive's precision: `%r`, `%a`, and the `str` `%s` / `%c`.
    fn text_from_string(text: String, spec: &Directive) -> Text<Self>;
    /// The `%s` operand (also `%b` for `bytes`).
    fn text_operand(
        value: &Value,
        spec: &Directive,
        argument: &FormatArgument,
        vm: &mut VM<'_>,
    ) -> RunResult<Text<Self>>;
    /// The `%c` operand, always one character or byte; the precision is ignored.
    fn char_operand(value: &Value, argument: &FormatArgument, vm: &mut VM<'_>) -> RunResult<Text<Self>>;
    /// Converts a byte position in the template into its Python index.
    fn position(template: &Self::Template, index: usize) -> usize;
    /// The error for an unknown conversion at byte `index`.
    fn unsupported(template: &Self::Template, start: usize, index: usize) -> RunError;
}

/// The tracked builder a [`Target`] assembles its output with.
trait OutputBuilder<'t>: Sized {
    type Output;

    /// Wraps an existing output whose capacity is already tracker-accounted.
    fn from_existing(output: Self::Output, tracker: &'t ResourceTracker) -> Self;
    /// Reserves `capacity` bytes up front after one tracker check.
    fn with_capacity(capacity: usize, tracker: &'t ResourceTracker) -> RunResult<Self>;
    /// Appends text: template literals, signs, prefixes and digits.
    fn push_text(&mut self, text: &str) -> RunResult<()>;
    /// Appends `count` copies of an ASCII fill byte.
    fn push_fill(&mut self, fill: u8, count: usize) -> RunResult<()>;
    /// Appends a rendered fragment.
    fn push_output(&mut self, fragment: &Self::Output) -> RunResult<()>;
    fn is_empty(&self) -> bool;
    /// Consumes the builder.
    fn finish(self) -> RunResult<Self::Output>;
}

/// A rendered text fragment with its length in the target's units:
/// characters for `str`, bytes for `bytes`.
struct Text<T: Target> {
    body: T::Output,
    /// Only padding reads this, so a `str` directive with neither width nor
    /// precision skips the count and reports `0` rather than walking the text.
    len: usize,
}

/// `str % args`.
struct StrTarget;

impl Target for StrTarget {
    type Template = str;
    type Output = String;
    type Builder<'t> = StringBuilder<'t>;

    const IS_BYTES: bool = false;

    fn as_bytes(template: &str) -> &[u8] {
        template.as_bytes()
    }

    fn push_literal(builder: &mut StringBuilder<'_>, template: &str, range: Range<usize>) -> RunResult<()> {
        builder.push_text(&template[range])
    }

    fn key_value(template: &str, range: Range<usize>, heap: &Heap) -> Value {
        Value::from_str(&template[range], heap)
    }

    fn from_ascii(text: String) -> String {
        text
    }

    fn byte_len(output: &String) -> usize {
        output.len()
    }

    fn text_from_string(mut text: String, spec: &Directive) -> Text<Self> {
        let (prefix, len) = str_text_prefix(&text, spec);
        text.truncate(prefix.len());
        Text { body: text, len }
    }

    /// `str()` of any value.
    fn text_operand(
        value: &Value,
        spec: &Directive,
        _argument: &FormatArgument,
        vm: &mut VM<'_>,
    ) -> RunResult<Text<Self>> {
        let text = value.py_str(vm)?;
        defer_drop!(text, vm);
        let text = text.as_str(vm).expect("py_str returns str");
        let (prefix, len) = str_text_prefix(text, spec);
        check_estimated_size(prefix.len(), vm.heap.tracker())?;
        Ok(Text {
            body: prefix.to_owned(),
            len,
        })
    }

    fn char_operand(value: &Value, argument: &FormatArgument, vm: &mut VM<'_>) -> RunResult<Text<Self>> {
        Ok(Text {
            body: char_text(value, argument, vm)?,
            len: 1,
        })
    }

    fn position(template: &str, index: usize) -> usize {
        template[..index].chars().count()
    }

    fn unsupported(template: &str, start: usize, index: usize) -> RunError {
        let conversion = template[index..].chars().next().unwrap_or('%');
        let start = Self::position(template, start);
        let index = Self::position(template, index);
        if conversion.is_ascii_alphabetic() {
            return ExcType::value_error(format!("unsupported format %{conversion} at position {start}"));
        }
        let description = match conversion {
            '\'' => "\"'\"".to_owned(),
            ' '..='~' => format!("'{conversion}'"),
            c if !c.is_control() => format!("'{c}' (U+{:04X})", u32::from(c)),
            c => format!("U+{:04X}", u32::from(c)),
        };
        unexpected_conversion(start, index, &description)
    }
}

/// Cuts text to the directive's precision and counts characters for padding.
fn str_text_prefix<'s>(text: &'s str, spec: &Directive) -> (&'s str, usize) {
    if spec.precision.is_none() && spec.width == 0 {
        return (text, 0);
    }
    let mut len = 0;
    for (offset, _) in text.char_indices() {
        if spec.precision == Some(len) {
            return (&text[..offset], len);
        }
        len += 1;
    }
    (text, len)
}

/// `bytes % args`.
struct BytesTarget;

impl Target for BytesTarget {
    type Template = [u8];
    type Output = Vec<u8>;
    type Builder<'t> = BytesBuilder<'t>;

    const IS_BYTES: bool = true;

    fn as_bytes(template: &[u8]) -> &[u8] {
        template
    }

    fn push_literal(builder: &mut BytesBuilder<'_>, template: &[u8], range: Range<usize>) -> RunResult<()> {
        builder.push_slice(&template[range])
    }

    fn key_value(template: &[u8], range: Range<usize>, heap: &Heap) -> Value {
        Bytes::allocate(template[range].to_vec(), heap)
    }

    fn from_ascii(text: String) -> Vec<u8> {
        text.into_bytes()
    }

    fn byte_len(output: &Vec<u8>) -> usize {
        output.len()
    }

    /// Only ASCII text reaches a `bytes` template (`ascii()` output), so
    /// bytes and characters coincide.
    fn text_from_string(text: String, spec: &Directive) -> Text<Self> {
        let body = match spec.precision {
            Some(precision) if precision < text.len() => text.as_bytes()[..precision].to_vec(),
            _ => text.into_bytes(),
        };
        Text { len: body.len(), body }
    }

    /// Accept both immutable and mutable buffers.
    fn text_operand(
        value: &Value,
        spec: &Directive,
        argument: &FormatArgument,
        vm: &mut VM<'_>,
    ) -> RunResult<Text<Self>> {
        if let Some(view) = value.get_as::<MemoryView>(vm.heap) {
            let mut body = view.to_vec(vm)?;
            if let Some(precision) = spec.precision {
                body.truncate(precision);
            }
            return Ok(Text { len: body.len(), body });
        }
        let bytes = value.as_buffer(vm).ok_or_else(|| {
            argument.error(
                ExcType::TypeError,
                format_args!(
                    "%b requires a bytes-like object, or an object that implements __bytes__, not {}",
                    value.py_type_name(vm)
                ),
                vm,
            )
        })?;
        let len = spec
            .precision
            .map_or(bytes.len(), |precision| precision.min(bytes.len()));
        check_estimated_size(len, vm.heap.tracker())?;
        Ok(Text {
            body: bytes[..len].to_vec(),
            len,
        })
    }

    fn char_operand(value: &Value, argument: &FormatArgument, vm: &mut VM<'_>) -> RunResult<Text<Self>> {
        Ok(Text {
            body: vec![byte_char(value, argument, vm)?],
            len: 1,
        })
    }

    fn position(_template: &[u8], index: usize) -> usize {
        index
    }

    fn unsupported(template: &[u8], start: usize, index: usize) -> RunError {
        let conversion = template[index];
        if conversion.is_ascii_alphabetic() {
            return ExcType::value_error(format!(
                "unsupported format %{} at position {start}",
                char::from(conversion)
            ));
        }
        let description = if (b' '..=b'~').contains(&conversion) {
            format!("'{}'", char::from(conversion))
        } else {
            format!("with code 0x{conversion:02x}")
        };
        unexpected_conversion(start, index, &description)
    }
}

impl<'t> OutputBuilder<'t> for StringBuilder<'t> {
    type Output = String;

    fn from_existing(output: String, tracker: &'t ResourceTracker) -> Self {
        StringBuilder::from_existing(output, tracker)
    }

    fn with_capacity(capacity: usize, tracker: &'t ResourceTracker) -> RunResult<Self> {
        Ok(StringBuilder::with_capacity(capacity, tracker)?)
    }

    fn push_text(&mut self, text: &str) -> RunResult<()> {
        Ok(self.push_str(text)?)
    }

    fn push_fill(&mut self, fill: u8, count: usize) -> RunResult<()> {
        Ok(self.push_repeated(char::from(fill), count)?)
    }

    fn push_output(&mut self, fragment: &String) -> RunResult<()> {
        Ok(self.push_str(fragment)?)
    }

    fn is_empty(&self) -> bool {
        StringBuilder::is_empty(self)
    }

    fn finish(self) -> RunResult<String> {
        self.finish_raw()
    }
}

impl<'t> OutputBuilder<'t> for BytesBuilder<'t> {
    type Output = Vec<u8>;

    fn from_existing(output: Vec<u8>, tracker: &'t ResourceTracker) -> Self {
        BytesBuilder::from_existing(output, tracker)
    }

    fn with_capacity(capacity: usize, tracker: &'t ResourceTracker) -> RunResult<Self> {
        BytesBuilder::with_capacity(capacity, tracker)
    }

    fn push_text(&mut self, text: &str) -> RunResult<()> {
        self.push_slice(text.as_bytes())
    }

    fn push_fill(&mut self, fill: u8, count: usize) -> RunResult<()> {
        self.push_repeated(fill, count)
    }

    fn push_output(&mut self, fragment: &Vec<u8>) -> RunResult<()> {
        self.push_slice(fragment)
    }

    fn is_empty(&self) -> bool {
        BytesBuilder::is_empty(self)
    }

    fn finish(self) -> RunResult<Vec<u8>> {
        Ok(BytesBuilder::finish(self))
    }
}

/// Walks the template, copying literal runs and rendering each `%` directive.
fn format_template<'h, T: Target>(
    template: &impl HeapView<'h, T::Template>,
    args: &Value,
    vm: &mut VM<'h>,
) -> RunResult<T::Output> {
    let arguments = Arguments::new(args, T::IS_BYTES, vm)?;
    defer_drop!(arguments, vm);
    let cursor = Cursor::default();
    defer_drop_mut!(cursor, vm);

    let tracker = vm.heap.tracker();
    let mut output = T::Builder::from_existing(T::Output::default(), tracker);
    let mut index = 0;
    let mut steps = 0;
    while index < T::as_bytes(template.get(vm.heap)).len() {
        let current = template.get(vm.heap);
        let bytes = T::as_bytes(current);
        tracker.check_time_every(steps)?;
        steps += 1;
        let literal_end = find_percent(bytes, index, tracker)?;
        if literal_end > index {
            T::push_literal(&mut output, current, index..literal_end)?;
        }
        if literal_end == bytes.len() {
            break;
        }
        index = literal_end + 1;
        // Only an immediate `%%` is an escape: `%5%` is a directive whose conversion is `%`.
        if bytes.get(index) == Some(&b'%') {
            output.push_text("%")?;
            index += 1;
        } else {
            let (rendered, next) = render_directive::<T>(template, index, arguments, cursor, vm)?;
            if output.is_empty() {
                output = T::Builder::from_existing(rendered, tracker);
            } else {
                output.push_output(&rendered)?;
            }
            index = next;
        }
    }

    // A mapping operand never reports leftovers, so `'abc' % {}` is fine.
    if arguments.mapping.is_none() && cursor.next < arguments.positional.len() {
        let noun = if T::IS_BYTES { "bytes" } else { "string" };
        Err(ExcType::type_error(format!(
            "not all arguments converted during {noun} formatting (required {}, got {})",
            cursor.next,
            arguments.positional.len()
        )))
    } else {
        output.finish()
    }
}

/// Finds the next `%` at or after `start` (or the template's end), polling
/// the tracker's clock per chunk so a long literal run stays interruptible.
fn find_percent(bytes: &[u8], start: usize, tracker: &ResourceTracker) -> RunResult<usize> {
    for (chunk_index, chunk) in bytes[start..].chunks(SCAN_CHUNK).enumerate() {
        tracker.check_time_every(chunk_index)?;
        if let Some(offset) = memchr(b'%', chunk) {
            return Ok(start + chunk_index * SCAN_CHUNK + offset);
        }
    }
    Ok(bytes.len())
}

/// The right-hand operand, split the way CPython's `PyUnicode_Format` sees it.
struct Arguments {
    /// The tuple's items, or the lone operand itself; inline for the usual few.
    positional: SmallVec<[Value; 4]>,
    /// Only tuples can supply `*` widths and precisions.
    tuple: bool,
    /// The operand again when `%(key)` may index it: the types CPython's
    /// mapping check accepts (see `limitations/format.md`), minus `bytes`
    /// for a bytes or bytearray template.
    mapping: Option<Value>,
}

impl Arguments {
    fn new(args: &Value, bytes_template: bool, vm: &VM<'_>) -> RunResult<Self> {
        let positional = match args {
            Value::Ref(id) if let HeapData::Tuple(tuple) = vm.heap.get(*id) => clone_items(tuple.as_slice(), vm)?,
            Value::Ref(id) if let HeapData::NamedTuple(tuple) = vm.heap.get(*id) => clone_items(tuple.as_vec(), vm)?,
            _ => smallvec![args.clone_with_heap(vm.heap)],
        };
        let mapping = match args.py_type(vm).native() {
            Some(Type::Dict | Type::DefaultDict | Type::Counter | Type::List | Type::Range) => true,
            Some(Type::Bytes) => !bytes_template,
            _ => false,
        }
        .then(|| args.clone_with_heap(vm.heap));
        Ok(Self {
            positional,
            mapping,
            tuple: matches!(args.py_type(vm).native(), Some(Type::Tuple | Type::NamedTuple)),
        })
    }
}

impl Arguments {
    fn positional_type<'h>(&self, vm: &VM<'h>) -> Cow<'h, str> {
        if self.tuple {
            Cow::Borrowed("tuple")
        } else {
            self.positional[0].py_type_name(vm)
        }
    }
}

/// The source of the value being formatted, for conversion diagnostics.
struct FormatArgument<'a> {
    key: Option<&'a Value>,
    position: Option<usize>,
}

impl FormatArgument<'_> {
    fn error(&self, exception: ExcType, message: impl fmt::Display, vm: &VM<'_>) -> RunError {
        let mut text = StringBuilder::new(vm.heap.tracker());
        let _ = write!(text, "format argument");
        if let Some(key) = self.key {
            let _ = write!(text, " ");
            if let Some(key) = key.as_str_heap(vm.heap, vm.interns) {
                let _ = write!(text, "{}", StringRepr(key));
            } else if let Some(key) = key.as_bytes(vm) {
                let _ = bytes_repr_fmt(key, &mut text);
            }
        } else if let Some(position) = self.position {
            let _ = write!(text, " {position}");
        }
        let _ = write!(text, ": {message}");
        match text.finish_raw() {
            Ok(message) => SimpleException::new_msg(exception, message).into(),
            Err(error) => error,
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for Arguments {
    fn drop_with(self, ctx: &mut C) {
        self.positional.drop_with(ctx);
        self.mapping.drop_with(ctx);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for Cursor {
    fn drop_with(self, ctx: &mut C) {
        self.pending.drop_with(ctx);
    }
}

/// Clones tuple items so the operand can be released before rendering ends,
/// preflighting the copy like other bulk container clones.
fn clone_items(items: &[Value], vm: &VM<'_>) -> RunResult<SmallVec<[Value; 4]>> {
    vm.heap
        .tracker()
        .check_allocation(items.len().saturating_mul(VALUE_SIZE))?;
    Ok(items.iter().map(|item| item.clone_with_heap(vm.heap)).collect())
}

/// Argument consumption state; lives inside a `DropGuard` in the render loop
/// so a pending keyed value is released on every error path.
#[derive(Default)]
struct Cursor {
    /// Index of the next unconsumed positional argument.
    next: usize,
    /// Set once a `%(key)` directive has run: from then on the only argument
    /// left is the looked-up value itself, which `pending` carries until a `*`
    /// or the conversion takes it.
    keyed: bool,
    /// The value a `%(key)` lookup produced, not yet consumed.
    pending: Option<Value>,
}

/// The flags, width and precision of one `%` directive.
#[derive(Default)]
struct Directive {
    /// `-`: left-justify within the width.
    left: bool,
    /// `+` always signs numbers; ` ` puts a space where their sign would go.
    /// `+` wins when both are given.
    sign: Option<Sign>,
    /// `#`: `0x`/`0o` prefixes and a forced decimal point.
    alternate: bool,
    /// `0`: pad numbers with zeros after the sign; ignored for text and under `-`.
    zero: bool,
    /// Minimum field width in characters.
    width: usize,
    /// Digits after the point for floats, minimum digits for integers,
    /// maximum characters for text.
    precision: Option<usize>,
}

/// A directive read up to its conversion byte.
struct ParsedDirective {
    spec: Directive,
    conversion: u8,
    /// Index just past the conversion byte.
    end: usize,
}

/// Parses and renders the directive starting just after its `%`.
fn render_directive<'h, T: Target>(
    template: &impl HeapView<'h, T::Template>,
    start: usize,
    arguments: &Arguments,
    cursor: &mut Cursor,
    vm: &mut VM<'h>,
) -> RunResult<(T::Output, usize)> {
    let current = template.get(vm.heap);
    let bytes = T::as_bytes(current);
    let mut index = start;
    let position = || T::position(current, start - 1);
    let key = if bytes.get(index) == Some(&b'(') {
        if arguments.mapping.is_none() {
            return Err(ExcType::type_error(format!(
                "format requires a mapping, not {}",
                arguments.positional_type(vm)
            )));
        }
        let key_end = find_key_end(bytes, index + 1).ok_or_else(|| {
            ExcType::value_error(format!("stray % or incomplete format key at position {}", position()))
        })?;
        let key = T::key_value(current, index + 1..key_end, vm.heap);
        index = key_end + 1;
        Some(key)
    } else if cursor.keyed {
        return Err(ExcType::value_error(format!(
            "format requires a parenthesised mapping key at position {}",
            position()
        )));
    } else {
        None
    };
    defer_drop!(key, vm);
    if let Some(key) = key {
        lookup_key(key, arguments, cursor, vm)?;
    }
    let parsed = parse_directive::<T>(template, index, arguments, cursor, vm, start - 1)?;
    let value = next_argument(arguments, cursor, true, vm)?;
    let argument = FormatArgument {
        key: key.as_ref(),
        position: arguments.tuple.then_some(cursor.next),
    };
    defer_drop!(value, vm);
    let spec = &parsed.spec;
    let rendered = match parsed.conversion {
        // drop-lint: ignore call std::result::Result<percent_format::Text<T>, exception_private::RunError> --
        // TODO: triage
        b's' => T::text_operand(value, spec, &argument, vm).and_then(|text| pad_text(text, spec, vm.heap.tracker())),
        b'b' if T::IS_BYTES => {
            // drop-lint: ignore call std::result::Result<percent_format::Text<T>, exception_private::RunError> --
            // TODO: triage
            T::text_operand(value, spec, &argument, vm).and_then(|text| pad_text(text, spec, vm.heap.tracker()))
        }
        // drop-lint: ignore call std::result::Result<percent_format::Text<T>, exception_private::RunError> --
        // TODO: triage
        b'r' | b'a' => repr_operand::<T>(value, parsed.conversion, spec, vm)
            .and_then(|text| pad_text(text, spec, vm.heap.tracker())),
        // drop-lint: ignore call std::result::Result<percent_format::Text<T>, exception_private::RunError> --
        // TODO: triage
        b'c' => T::char_operand(value, &argument, vm).and_then(|text| pad_text(text, spec, vm.heap.tracker())),
        b'd' | b'i' | b'u' => format_integer::<T>(value, 10, parsed.conversion, spec, &argument, vm),
        b'o' => format_integer::<T>(value, 8, b'o', spec, &argument, vm),
        b'x' => format_integer::<T>(value, 16, b'x', spec, &argument, vm),
        b'X' => format_integer::<T>(value, 16, b'X', spec, &argument, vm),
        b'e' => format_float::<T>(value, TypeChar::E, parsed.conversion, spec, &argument, vm),
        b'E' => format_float::<T>(value, TypeChar::EUpper, parsed.conversion, spec, &argument, vm),
        b'f' => format_float::<T>(value, TypeChar::F, parsed.conversion, spec, &argument, vm),
        b'F' => format_float::<T>(value, TypeChar::FUpper, parsed.conversion, spec, &argument, vm),
        b'g' => format_float::<T>(value, TypeChar::G, parsed.conversion, spec, &argument, vm),
        b'G' => format_float::<T>(value, TypeChar::GUpper, parsed.conversion, spec, &argument, vm),
        _ => Err(T::unsupported(template.get(vm.heap), start - 1, parsed.end - 1)),
    }?;
    Ok((rendered, parsed.end))
}

/// Reads the flags, width, precision, optional C length modifier and
/// conversion byte, consuming the arguments a `*` width or precision names.
fn parse_directive<'h, T: Target>(
    view: &impl HeapView<'h, T::Template>,
    start: usize,
    arguments: &Arguments,
    cursor: &mut Cursor,
    vm: &mut VM<'h>,
    offset: usize,
) -> RunResult<ParsedDirective> {
    let mut spec = Directive::default();
    let template = T::as_bytes(view.get(vm.heap));
    let position = |vm: &VM<'h>| T::position(view.get(vm.heap), offset);
    let mut index = start;
    while let Some(flag) = template.get(index) {
        match flag {
            b'-' => spec.left = true,
            b'+' => spec.sign = Some(Sign::Plus),
            b' ' => spec.sign = spec.sign.or(Some(Sign::Space)),
            b'#' => spec.alternate = true,
            b'0' => spec.zero = true,
            _ => break,
        }
        index += 1;
    }

    if template.get(index) == Some(&b'*') {
        let width = star_operand(arguments, cursor, vm, position, "width", isize::MAX as u64)?;
        // A negative `*` width left-justifies, like the `-` flag.
        spec.left |= width < 0;
        spec.width = usize::try_from(width.unsigned_abs()).expect("width bounded by isize::MAX");
        index += 1;
    } else {
        (spec.width, index) = parse_number(template, index, isize::MAX, "width", || position(vm))?;
    }

    let template = T::as_bytes(view.get(vm.heap));
    if template.get(index) == Some(&b'.') {
        index += 1;
        if template.get(index) == Some(&b'*') {
            let precision = star_operand(arguments, cursor, vm, position, "precision", i32::MAX as u64)?;
            spec.precision = Some(usize::try_from(precision).unwrap_or(0));
            index += 1;
        } else {
            let (precision, next) = parse_number(template, index, i32::MAX as isize, "precision", || position(vm))?;
            spec.precision = Some(precision);
            index = next;
        }
    }

    // C length modifiers are accepted and ignored.
    let template = T::as_bytes(view.get(vm.heap));
    if matches!(template.get(index), Some(b'h' | b'l' | b'L')) {
        index += 1;
    }

    match template.get(index) {
        Some(conversion) => Ok(ParsedDirective {
            spec,
            conversion: *conversion,
            end: index + 1,
        }),
        None => Err(ExcType::value_error(format!("stray % at position {}", position(vm)))),
    }
}

/// Finds the `)` closing a `%(key)`, allowing nested parentheses in the key.
fn find_key_end(template: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, byte) in template[start..].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' if depth == 0 => return Some(start + offset),
            b')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Parses a run of decimal digits, raising `message` above `max`: CPython
/// bounds a width by `ssize_t` but a precision by C `int`.
fn parse_number(
    template: &[u8],
    start: usize,
    max: isize,
    field: &str,
    position: impl Fn() -> usize,
) -> RunResult<(usize, usize)> {
    let mut index = start;
    let mut number = 0usize;
    while let Some(digit) = template.get(index).filter(|byte| byte.is_ascii_digit()) {
        number = number
            .checked_mul(10)
            .and_then(|number| number.checked_add(usize::from(digit - b'0')))
            .filter(|number| isize::try_from(*number).is_ok_and(|number| number <= max))
            .ok_or_else(|| ExcType::value_error(format!("{field} too big at position {}", position())))?;
        index += 1;
    }
    Ok((number, index))
}

/// Looks `key` up in the mapping operand and makes the result the one
/// remaining argument, as CPython does.
fn lookup_key(key: &Value, arguments: &Arguments, cursor: &mut Cursor, vm: &mut VM<'_>) -> RunResult<()> {
    let mapping = arguments.mapping.as_ref().expect("mapping checked before parsing key");
    let value = mapping.py_getitem(key, vm)?;
    cursor.keyed = true;
    cursor.pending.replace(value).drop_with(vm);
    Ok(())
}

/// Takes the next argument: the pending keyed value if there is one,
/// otherwise the next positional value.
fn next_argument(arguments: &Arguments, cursor: &mut Cursor, allow_single: bool, vm: &VM<'_>) -> RunResult<Value> {
    let positional = if cursor.keyed || !(allow_single || arguments.tuple) {
        None
    } else {
        arguments.positional.get(cursor.next)
    };
    match (cursor.pending.take(), positional) {
        (Some(value), _) => Ok(value),
        (None, Some(value)) => {
            cursor.next += 1;
            Ok(value.clone_with_heap(vm.heap))
        }
        (None, None) => Err(ExcType::type_error(format!(
            "not enough arguments for format string (got {})",
            arguments.positional.len()
        ))),
    }
}

/// Consumes the positional argument a `*` width or precision reads.
fn star_operand<'h>(
    arguments: &Arguments,
    cursor: &mut Cursor,
    vm: &mut VM<'h>,
    position: impl Fn(&VM<'h>) -> usize,
    field: &str,
    max: u64,
) -> RunResult<i64> {
    if cursor.keyed {
        return Err(ExcType::value_error(format!(
            "* cannot be used with a parenthesised mapping key at position {}",
            position(vm)
        )));
    }
    let value = next_argument(arguments, cursor, false, vm)?;
    defer_drop!(value, vm);
    let argument = FormatArgument {
        key: None,
        position: Some(cursor.next),
    };
    let overflow = || argument.error(ExcType::OverflowError, format_args!("too big for {field}"), vm);
    match value.py_value(vm) {
        PyValue::Int(integer) => integer
            .to_i64(vm)
            .filter(|&n| n.unsigned_abs() <= max || (field == "precision" && n == i64::from(i32::MIN)))
            .ok_or_else(overflow),
        PyValue::Bool(value) => Ok(i64::from(value)),
        _ => Err(argument.error(
            ExcType::TypeError,
            format_args!("* requires int, not {}", value.py_type_name(vm)),
            vm,
        )),
    }
}

/// The `%r` / `%a` operand: `repr()` or `ascii()` for a `str` template, and
/// always `ascii()` for a bytes or bytearray template.
fn repr_operand<T: Target>(value: &Value, conversion: u8, spec: &Directive, vm: &mut VM<'_>) -> RunResult<Text<T>> {
    let ascii = T::IS_BYTES || conversion == b'a';
    let text = vm.convert_value(value, if ascii { 3 } else { 2 })?;
    Ok(T::text_from_string(text, spec))
}

/// Pads a text fragment to the width: text right-aligns unless `-` was
/// given, and the `0` flag is ignored.
fn pad_text<T: Target>(text: Text<T>, spec: &Directive, tracker: &ResourceTracker) -> RunResult<T::Output> {
    pad::<T>("", "", text.body, text.len, false, spec, tracker)
}

/// Renders `%d`/`%i`/`%u` (base 10), `%o`, `%x` and `%X`: the magnitude in
/// `base`, zero-extended to the precision, then signed, prefixed and padded.
fn format_integer<T: Target>(
    value: &Value,
    base: u32,
    conversion: u8,
    spec: &Directive,
    argument: &FormatArgument,
    vm: &mut VM<'_>,
) -> RunResult<T::Output> {
    let operand = integer_operand(value, conversion, argument, vm)?;
    defer_drop!(operand, vm);
    // CPython checks this once the operand is an int, before rendering digits.
    if spec
        .precision
        .is_some_and(|precision| precision > MAX_INTEGER_PRECISION)
    {
        return Err(SimpleException::new_msg(ExcType::OverflowError, "precision too large").into());
    }
    let uppercase = conversion == b'X';
    let (negative, digits) = magnitude_digits(operand, base, uppercase, vm)?;
    let digits = zero_extend(digits, spec.precision, vm.heap.tracker())?;
    let prefix = match (spec.alternate, base) {
        (true, 8) => "0o",
        (true, 16) if uppercase => "0X",
        (true, 16) => "0x",
        _ => "",
    };
    let digits_len = digits.len();
    pad::<T>(
        number_sign(negative, spec),
        prefix,
        T::from_ascii(digits),
        digits_len,
        spec.zero,
        spec,
        vm.heap.tracker(),
    )
}

/// Coerces an integer directive's operand: ints and bools as they are, floats
/// truncated for the decimal directives only, other real numbers through `__int__`
/// for those, anything else through `__index__`.
fn integer_operand(value: &Value, conversion: u8, argument: &FormatArgument, vm: &mut VM<'_>) -> RunResult<Value> {
    let decimal = matches!(conversion, b'd' | b'i' | b'u');
    match value.py_value(vm) {
        PyValue::Int(_) | PyValue::Bool(_) => Ok(value.clone_with_heap(vm.heap)),
        PyValue::Float(value) if decimal => LongInt::value_from_f64(value, vm.heap),
        // The decimal directives convert any real number through `__int__` (`Decimal`).
        _ if decimal && let Some(int) = value.py_int_impl(vm)? => Ok(int),
        _ => {
            let requirement = if decimal { "a real number" } else { "an integer" };
            value.py_index_impl_sync(vm)?.ok_or_else(|| {
                argument.error(
                    ExcType::TypeError,
                    format_args!(
                        "%{} requires {requirement}, not {}",
                        char::from(conversion),
                        value.py_type_name(vm)
                    ),
                    vm,
                )
            })
        }
    }
}

/// Renders an integer operand's magnitude in `base`, reporting whether it was negative.
fn magnitude_digits(operand: &Value, base: u32, uppercase: bool, vm: &VM<'_>) -> RunResult<(bool, String)> {
    match operand.py_value(vm) {
        PyValue::Int(integer) => integer.with_value(
            vm,
            |value| Ok((value < 0, small_digits(value.unsigned_abs(), base, uppercase))),
            |value| long_digits(value, base, uppercase, vm.heap.tracker()),
        ),
        PyValue::Bool(value) => Ok((false, u64::from(value).to_string())),
        _ => Err(ExcType::type_error(format!(
            "__index__ returned non-int (type {})",
            operand.py_type_name(vm)
        ))),
    }
}

/// Digits of a machine-word magnitude in base 8, 10 or 16.
fn small_digits(magnitude: u64, base: u32, uppercase: bool) -> String {
    match (base, uppercase) {
        (8, _) => format!("{magnitude:o}"),
        (16, true) => format!("{magnitude:X}"),
        (16, false) => format!("{magnitude:x}"),
        _ => magnitude.to_string(),
    }
}

/// Digits of a big integer's magnitude, budgeted before the render like
/// `format_long_int`; only decimal is bounded by CPython's digit limit.
fn long_digits(li: &BigInt, base: u32, uppercase: bool, tracker: &ResourceTracker) -> RunResult<(bool, String)> {
    if base == 10 {
        check_bits_str_digits_limit(li.bits())?;
    }
    let max_digits = li.bits().div_ceil(u64::from(base.trailing_zeros().max(1)));
    check_repeat_size(
        1,
        usize::try_from(max_digits).unwrap_or(usize::MAX).saturating_add(2),
        tracker,
    )?;
    let mut digits = li.magnitude().to_str_radix(base);
    if uppercase {
        digits.make_ascii_uppercase();
    }
    Ok((li.is_negative(), digits))
}

/// Left-pads digits with zeros up to the precision (`'%.3d' % 5` → `005`).
fn zero_extend(digits: String, precision: Option<usize>, tracker: &ResourceTracker) -> RunResult<String> {
    let target = precision.unwrap_or(0);
    if digits.len() >= target {
        Ok(digits)
    } else {
        let mut output = StringBuilder::with_capacity(target, tracker)?;
        output.push_repeated('0', target - digits.len())?;
        output.push_str(&digits)?;
        output.finish_raw()
    }
}

/// Renders the `%e`/`%f`/`%g` family through the shared f-string formatters,
/// then re-signs and pads the digit text the printf way.
fn format_float<T: Target>(
    value: &Value,
    type_char: TypeChar,
    conversion: u8,
    spec: &Directive,
    argument: &FormatArgument,
    vm: &mut VM<'_>,
) -> RunResult<T::Output> {
    let number = value.py_float(vm)?.ok_or_else(|| {
        argument.error(
            ExcType::TypeError,
            format_args!(
                "%{} requires a real number, not {}",
                char::from(conversion),
                value.py_type_name(vm)
            ),
            vm,
        )
    })?;
    let precision = spec.precision.unwrap_or(6);
    // CPython bounds the precision by `INT_MAX - 1024` before looking at the
    // value, so `inf`/`nan` are rejected too.
    if precision > MAX_FLOAT_PRECISION {
        return Err(ExcType::value_error_precision_too_big());
    }
    // The precision may come from an argument (`%.*f`), and the fixed and
    // exponent formatters synthesise that many digits; `inf`/`nan` print as is.
    let tracker = vm.heap.tracker();
    if number.is_finite() {
        check_repeat_size(1, precision, tracker)?;
    }
    let parsed = ParsedFormatSpec {
        alternate: spec.alternate,
        precision: Some(precision),
        type_char: Some(type_char),
        ..ParsedFormatSpec::default()
    };
    let mut text = match type_char {
        TypeChar::E => format_float_e(number, &parsed, false, tracker),
        TypeChar::EUpper => format_float_e(number, &parsed, true, tracker),
        TypeChar::G | TypeChar::GUpper => format_float_g(number, &parsed, tracker),
        _ => format_float_f(number, &parsed, tracker),
    }?;
    // The formatter signs negatives itself; printf's flags decide the sign here.
    let negative = text.starts_with('-');
    if negative {
        text.remove(0);
    }
    let body_len = text.len();
    pad::<T>(
        number_sign(negative, spec),
        "",
        T::from_ascii(text),
        body_len,
        spec.zero,
        spec,
        tracker,
    )
}

/// Renders a `str` `%c`: a one-character string as itself, otherwise an
/// integer code point.
fn char_text(value: &Value, argument: &FormatArgument, vm: &mut VM<'_>) -> RunResult<String> {
    let range_error = || argument.error(ExcType::OverflowError, "%c argument not in range(0x110000)", vm);
    match value.py_value(vm) {
        PyValue::Int(integer) => integer.to_i64(vm).and_then(char_from_code).ok_or_else(range_error),
        PyValue::Bool(value) => Ok(char::from(u8::from(value)).to_string()),
        PyValue::Str(value) => {
            let text = value.as_str(vm);
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Ok(c.to_string()),
                _ => Err(argument.error(
                    ExcType::TypeError,
                    format_args!(
                        "%c requires an integer or a unicode character, not a string of length {}",
                        text.chars().count()
                    ),
                    vm,
                )),
            }
        }
        _ => match value.py_index_impl_sync(vm)? {
            Some(index) => {
                defer_drop!(index, vm);
                char_text(index, argument, vm)
            }
            None => Err(argument.error(
                ExcType::TypeError,
                format_args!(
                    "%c requires an integer or a unicode character, not {}",
                    value.py_type_name(vm)
                ),
                vm,
            )),
        },
    }
}

/// The character for a `str` `%c` code point; surrogates are rejected with
/// the range error, as `chr()` does.
fn char_from_code(code: i64) -> Option<String> {
    u32::try_from(code)
        .ok()
        .filter(|code| *code <= 0x0010_FFFF)
        .and_then(char::from_u32)
        .map(|c| c.to_string())
}

/// Renders `%c` from a one-byte buffer or an integer in `range(256)`.
fn byte_char(value: &Value, argument: &FormatArgument, vm: &mut VM<'_>) -> RunResult<u8> {
    match value.py_value(vm) {
        PyValue::Int(integer) => integer
            .to_i64(vm)
            .and_then(|i| u8::try_from(i).ok())
            .ok_or_else(|| argument.error(ExcType::OverflowError, "%c argument not in range(256)", vm)),
        PyValue::Bool(value) => Ok(u8::from(value)),
        _ if let Some(bytes) = value.as_buffer(vm) => match bytes {
            [byte] => Ok(*byte),
            bytes => Err(argument.error(
                ExcType::TypeError,
                format_args!(
                    "%c requires an integer in range(256) or a single byte, not a {} object of length {}",
                    value.py_type_name(vm),
                    bytes.len()
                ),
                vm,
            )),
        },
        _ => match value.py_index_impl_sync(vm)? {
            Some(index) => {
                defer_drop!(index, vm);
                byte_char(index, argument, vm)
            }
            None => Err(argument.error(
                ExcType::TypeError,
                format_args!(
                    "%c requires an integer in range(256) or a single byte, not {}",
                    value.py_type_name(vm)
                ),
                vm,
            )),
        },
    }
}

/// The sign printf emits: `-` for negatives, else `+` or a space on request.
fn number_sign(negative: bool, spec: &Directive) -> &'static str {
    match spec.sign {
        _ if negative => "-",
        Some(Sign::Plus) => "+",
        Some(Sign::Space) => " ",
        _ => "",
    }
}

/// Pads `sign + prefix + body` to the width: `-` left-justifies, otherwise
/// spaces lead, or zeros sit between the prefix and the body under `zero_fill`.
/// A body with nothing to add is returned as it is, so `'%s' % s` copies once.
fn pad<T: Target>(
    sign: &str,
    prefix: &str,
    body: T::Output,
    body_len: usize,
    zero_fill: bool,
    spec: &Directive,
    tracker: &ResourceTracker,
) -> RunResult<T::Output> {
    let padding = spec.width.saturating_sub(sign.len() + prefix.len() + body_len);
    if padding == 0 && sign.is_empty() && prefix.is_empty() {
        Ok(body)
    } else {
        // The width may come from an argument (`%*s`), so the reservation budgets the padding.
        let capacity = sign.len() + prefix.len() + T::byte_len(&body) + padding;
        let mut output = <T::Builder<'_>>::with_capacity(capacity, tracker)?;
        if spec.left {
            output.push_text(sign)?;
            output.push_text(prefix)?;
            output.push_output(&body)?;
            output.push_fill(b' ', padding)?;
        } else if zero_fill {
            output.push_text(sign)?;
            output.push_text(prefix)?;
            output.push_fill(b'0', padding)?;
            output.push_output(&body)?;
        } else {
            output.push_fill(b' ', padding)?;
            output.push_text(sign)?;
            output.push_text(prefix)?;
            output.push_output(&body)?;
        }
        output.finish()
    }
}

/// Reports a stray `%` or unexpected non-letter conversion in a format specifier.
fn unexpected_conversion(start: usize, index: usize, description: &str) -> RunError {
    ExcType::value_error(format!(
        "stray % at position {start} or unexpected format character {description} at position {index}"
    ))
}
