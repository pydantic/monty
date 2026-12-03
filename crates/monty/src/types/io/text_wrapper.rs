//! `io.TextIOWrapper(buffer)`: a text stream over a binary one.
//!
//! The first read pulls everything left in the buffer with one `buffer.read()`
//! and decodes it at once; reads then slice that text, translating newlines as
//! they go, and the next read past its end asks the buffer again. Positions are
//! byte offsets in the buffer, which is CPython's `tell()` cookie whenever the
//! decoder holds no state. Writes encode and go straight to `buffer.write()`.
//! Only the UTF-8 and ASCII codecs are supported (see `limitations/io.md`).

use std::{fmt::Write, mem};

use serde::{Deserialize, Serialize};

use super::{
    buffer_growth, call_bool, call_method, get_attr,
    newline::{Newline, SeenNewlines},
    optional_size, position_value, reject_open_file, seek_args, write_name_repr,
};
use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    codecs::{Codec, max_decoded_len},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult, SimpleException},
    hash::{HashValue, identity_hash},
    heap::{DropGuard, DropWithContext, HeapData, HeapId, HeapItem, HeapObjectRead},
    intern::StaticStrings,
    py_value::PyValue,
    types::{
        LazyHeapSet, List, PyTrait, Type, TypeRef,
        bytes::allocate_bytes,
        str::{PyStr, StringRepr},
    },
    value::{EitherStr, VALUE_SIZE, Value},
};

/// The codecs a `TextIOWrapper` can stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum TextCodec {
    Utf8,
    Ascii,
}

impl TextCodec {
    fn codec(self) -> Codec {
        match self {
            Self::Utf8 => Codec::Utf8,
            Self::Ascii => Codec::Ascii,
        }
    }
}

/// Decoded text read ahead from the buffer, kept untranslated so its length in
/// bytes is still known for `tell()`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ReadAhead {
    text: String,
    /// Byte offset in `text` of the next char to return.
    pos: usize,
}

/// `buffer.readable()` / `writable()` / `seekable()`, asked once at construction as CPython does.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Capabilities {
    readable: bool,
    writable: bool,
    seekable: bool,
}

/// A text stream over `buffer`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TextWrapper {
    /// The binary stream. Owned; `None` once detached.
    buffer: Value,
    /// The `encoding` attribute: the name given, or `'UTF-8'` for the locale.
    encoding: String,
    codec: TextCodec,
    errors: String,
    newline: Newline,
    line_buffering: bool,
    write_through: bool,
    /// What the buffer said it can do.
    can: Capabilities,
    ahead: Option<ReadAhead>,
    /// Line endings decoded so far, for `newlines` in the universal modes.
    seen: SeenNewlines,
    /// Set by `detach()`.
    detached: bool,
}

/// `TextIOWrapper(buffer, encoding=None, errors=None, newline=None, line_buffering=False, write_through=False)`.
#[derive(FromArgs)]
#[from_args(name = "TextIOWrapper", style = c_named, at_most_total)]
struct TextWrapperArgs {
    buffer: Value,
    #[from_args(default = Value::None)]
    encoding: Value,
    #[from_args(default = Value::None)]
    errors: Value,
    #[from_args(default = Value::None)]
    newline: Value,
    #[from_args(default = Value::Bool(false))]
    line_buffering: Value,
    #[from_args(default = Value::Bool(false))]
    write_through: Value,
}

impl TextWrapper {
    /// The `TextIOWrapper(buffer, ...)` constructor: the arguments are checked
    /// in CPython's order (types, `newline`, the codec), then the buffer is asked
    /// what it can do.
    pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let TextWrapperArgs {
            buffer,
            encoding,
            errors,
            newline,
            line_buffering,
            write_through,
        } = TextWrapperArgs::from_args(args, vm)?;
        let mut buffer = DropGuard::new(buffer, vm);
        let (buffer_ref, vm) = buffer.as_parts_mut();
        let options = [encoding, errors, newline, line_buffering, write_through];
        let mut wrapper = Self::configure(buffer_ref, options, vm)?;
        let (buffer, vm) = buffer.into_parts();
        wrapper.buffer = buffer;
        Ok(Value::Ref(vm.heap.allocate(HeapData::TextWrapper(Box::new(wrapper)))))
    }

    /// Validates the constructor's options and asks `buffer` what it can do,
    /// returning the wrapper with its buffer still to be installed.
    fn configure(buffer: &Value, options: [Value; 5], vm: &mut VM<'_>) -> RunResult<Self> {
        defer_drop!(options, vm);
        let [encoding, errors, newline, line_buffering, write_through] = options;
        let encoding = str_or_none("encoding", encoding, vm)?;
        let errors = str_or_none("errors", errors, vm)?.unwrap_or_else(|| "strict".to_owned());
        let newline = match str_or_none("newline", newline, vm)? {
            None => Newline::Universal,
            Some(text) => {
                Newline::parse(&text).ok_or_else(|| ExcType::value_error(format!("illegal newline value: {text}")))?
            }
        };
        let (encoding, codec) = resolve_encoding(encoding)?;
        let line_buffering = line_buffering.py_bool(vm)?;
        let write_through = write_through.py_bool(vm)?;
        reject_open_file(buffer, "TextIOWrapper", vm.heap)?;
        Ok(Self {
            buffer: Value::None,
            encoding,
            codec,
            errors,
            newline,
            line_buffering,
            write_through,
            can: Capabilities {
                readable: call_bool(buffer, StaticStrings::Readable, vm)?,
                writable: call_bool(buffer, StaticStrings::Writable, vm)?,
                seekable: call_bool(buffer, StaticStrings::Seekable, vm)?,
            },
            ahead: None,
            seen: SeenNewlines::default(),
            detached: false,
        })
    }

    /// Invokes `on_child` for the buffer, the one heap id this stream owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        if let Value::Ref(id) = &self.buffer {
            on_child(*id);
        }
    }

    /// The unread part of the read-ahead text.
    fn remaining(&self) -> &str {
        self.ahead.as_ref().map_or("", |ahead| &ahead.text[ahead.pos..])
    }

    /// The most bytes [`take`](Self::take) can return for these arguments: the
    /// rest of the line or the read-ahead, and at most four bytes per char wanted.
    fn take_bound(&self, limit: Option<usize>, line: bool) -> usize {
        let end = self.piece_end(self.remaining(), line);
        limit.map_or(end, |limit| end.min(limit.saturating_mul(4)))
    }

    /// The bytes of `tail` a read can return: the first line when `line` is set, else all of it.
    fn piece_end(&self, tail: &str, line: bool) -> usize {
        // The read-ahead is untranslated, so a universal stream splits on every ending.
        let splitter = if self.newline == Newline::Universal {
            Newline::Passthrough
        } else {
            self.newline
        };
        if line { splitter.line_len(tail) } else { tail.len() }
    }

    /// Up to `limit` chars of the read-ahead (all of it for `None`), stopping
    /// after the first line ending when `line` is set, with newlines translated.
    /// `capacity` is [`take_bound`](Self::take_bound)'s result for the same arguments.
    fn take(&mut self, limit: Option<usize>, line: bool, capacity: usize) -> String {
        let newline = self.newline;
        let end = self.piece_end(self.remaining(), line);
        let Some(ahead) = self.ahead.as_mut() else {
            return String::new();
        };
        let tail = &ahead.text[ahead.pos..];
        let mut out = String::with_capacity(capacity);
        let mut chars = 0;
        let mut consumed = 0;
        let mut iter = tail[..end].char_indices().peekable();
        while let Some((i, c)) = iter.next() {
            if limit.is_some_and(|limit| chars >= limit) {
                break;
            }
            consumed = i + c.len_utf8();
            if newline.translates_on_read() && c == '\r' {
                if let Some(&(j, '\n')) = iter.peek() {
                    iter.next();
                    consumed = j + 1;
                }
                out.push('\n');
            } else {
                out.push(c);
            }
            chars += 1;
        }
        ahead.pos += consumed;
        out
    }
}

/// `TextIOWrapper()`'s `str`-or-`None` arguments, refusing other types in
/// CPython's `argument 'X' must be str or None` wording.
fn str_or_none(name: &str, value: &Value, vm: &VM<'_>) -> RunResult<Option<String>> {
    match value {
        Value::None => Ok(None),
        value => match PyStr::from_value(value, vm) {
            Some(text) => {
                let text = text.as_str(vm);
                vm.heap.tracker.check_allocation(text.len())?;
                Ok(Some(text.to_owned()))
            }
            None => Err(ExcType::type_error_bad_arg_named(
                "TextIOWrapper",
                name,
                "str or None",
                value.py_type_name(vm),
            )),
        },
    }
}

/// The reported encoding name and the codec for an `encoding` argument; `None`
/// and `'locale'` are the sandbox's locale, UTF-8.
fn resolve_encoding(encoding: Option<String>) -> RunResult<(String, TextCodec)> {
    let encoding = match encoding {
        Some(encoding) if encoding != "locale" => encoding,
        _ => return Ok(("UTF-8".to_owned(), TextCodec::Utf8)),
    };
    match Codec::find(&encoding) {
        Some(Codec::Utf8) => Ok((encoding, TextCodec::Utf8)),
        Some(Codec::Ascii) => Ok((encoding, TextCodec::Ascii)),
        Some(_) => Err(ExcType::not_implemented(format!(
            "TextIOWrapper does not support the {encoding} encoding; only UTF-8 and ASCII"
        ))
        .into()),
        None => Err(ExcType::lookup_error_unknown_encoding(&encoding)),
    }
}

impl HeapItem for TextWrapper {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.buffer.py_dec_ref_ids(stack);
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, TextWrapper> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::TextIOWrapper.into()
    }

    fn py_len(&self, _vm: &VM<'h>) -> Option<usize> {
        None
    }

    fn py_eq_impl(&self, _other: &Value, _vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_hash(&self, _vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(identity_hash(self.id())))
    }

    fn py_bool(&self, _vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(true)
    }

    /// `<_io.TextIOWrapper name='x' encoding='utf-8'>`, the name being the buffer's when it has one.
    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let wrapper = self.get(vm.heap);
        let (buffer, detached) = (wrapper.buffer.clone_with_heap(vm.heap), wrapper.detached);
        defer_drop!(buffer, vm);
        f.write_str("<_io.TextIOWrapper")?;
        if !detached {
            write_name_repr(f, self.id(), buffer, "_io.TextIOWrapper", vm, heap_ids)?;
        }
        let encoding = &self.get(vm.heap).encoding;
        Ok(write!(f, " encoding={}>", StringRepr(encoding))?)
    }

    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_is_iterator(&self, _vm: &VM<'h>) -> bool {
        true
    }

    /// `iter(f) is f`; `IOBase.__iter__` refuses a closed stream.
    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        self.ensure_open(vm)?;
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let line = self.read_text(None, true, vm)?;
        Ok((!line.is_empty()).then(|| CallResult::Value(Value::from_str(line, vm.heap))))
    }

    fn py_is_context_manager(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_enter(&mut self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        self.py_iter(vm)
    }

    fn py_exit(&mut self, vm: &mut VM<'h>, _exc: Option<HeapId>) -> RunResult<CallResult> {
        self.close(vm)?;
        Ok(CallResult::Value(Value::None))
    }

    fn py_getattr(&self, attr: &EitherStr, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let value = match attr.static_string(vm.interns) {
            Some(attr @ (StaticStrings::Encoding | StaticStrings::Errors)) => {
                let wrapper = self.get(vm.heap);
                let text = if attr == StaticStrings::Encoding {
                    &wrapper.encoding
                } else {
                    &wrapper.errors
                };
                vm.heap.tracker.check_allocation(text.len())?;
                Value::from_str(text.clone(), vm.heap)
            }
            Some(StaticStrings::LineBuffering) => Value::Bool(self.get(vm.heap).line_buffering),
            Some(StaticStrings::WriteThrough) => Value::Bool(self.get(vm.heap).write_through),
            Some(StaticStrings::Newlines) => {
                let wrapper = self.get(vm.heap);
                if wrapper.newline.is_universal() {
                    wrapper.seen.to_value(vm.heap)
                } else {
                    Value::None
                }
            }
            Some(StaticStrings::Buffer) => {
                self.ensure_attached(vm)?;
                self.get(vm.heap).buffer.clone_with_heap(vm.heap)
            }
            Some(StaticStrings::Closed) => Value::Bool(self.is_closed(vm)?),
            Some(StaticStrings::Name) => {
                self.ensure_attached(vm)?;
                let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
                defer_drop!(buffer, vm);
                get_attr(buffer, StaticStrings::Name, vm)?
            }
            _ => return Ok(None),
        };
        Ok(Some(CallResult::Value(value)))
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &EitherStr, args: ArgValues) -> RunResult<CallResult> {
        let value = match attr.static_string(vm.interns) {
            Some(StaticStrings::Read) => {
                let size = args.reject_kwargs("TextIOWrapper.read", vm.heap)?;
                let size = optional_size(size.get_zero_one_arg("read", vm.heap)?, vm)?;
                let limit = size.and_then(|size| usize::try_from(size).ok());
                let text = self.read_text(limit, false, vm)?;
                Value::from_str(text, vm.heap)
            }
            Some(StaticStrings::Readline) => {
                let size = args.reject_kwargs("TextIOWrapper.readline", vm.heap)?;
                let size = size.get_zero_one_arg("readline", vm.heap)?;
                let limit = match size {
                    Some(size) => {
                        defer_drop!(size, vm);
                        usize::try_from(size.as_int(vm)?).ok()
                    }
                    None => None,
                };
                let line = self.read_text(limit, true, vm)?;
                Value::from_str(line, vm.heap)
            }
            Some(StaticStrings::Readlines) => self.readlines(args, vm)?,
            Some(StaticStrings::Write) => {
                let text = args
                    .reject_kwargs("TextIOWrapper.write", vm.heap)?
                    .get_one_arg("TextIOWrapper.write", vm.heap)?;
                defer_drop!(text, vm);
                self.write_value(text, vm)?
            }
            Some(StaticStrings::Writelines) => {
                let lines = args
                    .reject_kwargs("_IOBase.writelines", vm.heap)?
                    .get_one_arg("_IOBase.writelines", vm.heap)?;
                defer_drop!(lines, vm);
                self.ensure_open(vm)?;
                let iter = lines
                    .clone_with_heap(vm.heap)
                    .into_py_iter(vm)?
                    .require_synchronous(vm)?;
                defer_drop!(iter, vm);
                let mut iter = iter.read(vm);
                while let Some(line) = iter.py_next(vm)? {
                    defer_drop!(line, vm);
                    let written = self.write_value(line, vm)?;
                    written.drop_with(vm);
                }
                Value::None
            }
            Some(StaticStrings::Flush) => {
                args.check_zero_args("TextIOWrapper.flush", vm.heap)?;
                self.ensure_open(vm)?;
                self.flush_buffer(vm)?;
                Value::None
            }
            Some(StaticStrings::Close) => {
                args.check_zero_args("TextIOWrapper.close", vm.heap)?;
                self.close(vm)?;
                Value::None
            }
            Some(StaticStrings::Tell) => {
                args.check_zero_args("TextIOWrapper.tell", vm.heap)?;
                Value::Int(self.tell(vm)?)
            }
            Some(StaticStrings::Seek) => self.seek(args, vm)?,
            Some(StaticStrings::Truncate) => {
                let pos = args.reject_kwargs("TextIOWrapper.truncate", vm.heap)?;
                let pos = pos.get_zero_one_arg("truncate", vm.heap)?.unwrap_or(Value::None);
                let mut pos = DropGuard::new(pos, vm);
                let (_, vm) = pos.as_parts_mut();
                self.ensure_open(vm)?;
                self.flush_buffer(vm)?;
                // CPython keeps the decoded text it holds, whether or not the truncate succeeds.
                let (pos, vm) = pos.into_parts();
                let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
                defer_drop!(buffer, vm);
                call_method(buffer, StaticStrings::Truncate, ArgValues::One(pos), vm)?
            }
            Some(StaticStrings::Detach) => {
                args.check_zero_args("TextIOWrapper.detach", vm.heap)?;
                self.ensure_open(vm)?;
                self.flush_buffer(vm)?;
                let wrapper = self.get_mut(vm.heap);
                wrapper.detached = true;
                wrapper.ahead = None;
                mem::replace(&mut wrapper.buffer, Value::None)
            }
            Some(
                method @ (StaticStrings::Readable
                | StaticStrings::Writable
                | StaticStrings::Seekable
                | StaticStrings::Isatty
                | StaticStrings::Fileno),
            ) => {
                args.check_zero_args(&format!("TextIOWrapper.{}", <&str>::from(method)), vm.heap)?;
                self.ensure_attached(vm)?;
                let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
                defer_drop!(buffer, vm);
                call_method(buffer, method, ArgValues::Empty, vm)?
            }
            _ => {
                args.drop_with(vm);
                return Err(ExcType::attribute_error(Type::TextIOWrapper, attr.as_str(vm.interns)));
            }
        };
        Ok(CallResult::Value(value))
    }
}

impl<'h> HeapObjectRead<'h, TextWrapper> {
    /// `ValueError: underlying buffer has been detached` once `detach()` has run.
    fn ensure_attached(&self, vm: &VM<'h>) -> RunResult<()> {
        if self.get(vm.heap).detached {
            Err(ExcType::value_error("underlying buffer has been detached"))
        } else {
            Ok(())
        }
    }

    /// `buffer.closed`.
    fn is_closed(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        self.ensure_attached(vm)?;
        let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
        defer_drop!(buffer, vm);
        let closed = get_attr(buffer, StaticStrings::Closed, vm)?;
        defer_drop!(closed, vm);
        closed.py_bool(vm)
    }

    /// Checks the stream is attached and its buffer open.
    fn ensure_open(&self, vm: &mut VM<'h>) -> RunResult<()> {
        if self.is_closed(vm)? {
            Err(ExcType::value_error_closed_file())
        } else {
            Ok(())
        }
    }

    /// `buffer.flush()`.
    fn flush_buffer(&self, vm: &mut VM<'h>) -> RunResult<()> {
        let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
        defer_drop!(buffer, vm);
        let result = call_method(buffer, StaticStrings::Flush, ArgValues::Empty, vm)?;
        result.drop_with(vm);
        Ok(())
    }

    /// Up to `limit` chars (to the end for `None`), or one line when `line` is
    /// set. The buffer is read again whenever the read-ahead runs out.
    fn read_text(&self, limit: Option<usize>, line: bool, vm: &mut VM<'h>) -> RunResult<String> {
        self.ensure_open(vm)?;
        if !self.get(vm.heap).can.readable {
            return Err(ExcType::unsupported_operation("not readable"));
        }
        if limit == Some(0) {
            return Ok(String::new());
        }
        let mut out = String::new();
        // A buffer whose reads decode to nothing never ends this loop by itself.
        let mut loads = 0;
        loop {
            vm.heap.tracker.check_memory_time_every(loads)?;
            loads += 1;
            if self.get(vm.heap).remaining().is_empty() && !self.load(limit.is_none() && !line, vm)? {
                return Ok(out);
            }
            let wanted = limit.map(|limit| limit - out.chars().count());
            // Checked before `take` moves the read position, so a refusal loses nothing.
            let bound = self.get(vm.heap).take_bound(wanted, line);
            let growth = buffer_growth(out.len() + bound, out.capacity());
            vm.heap.tracker.check_allocation(bound.saturating_add(growth))?;
            let piece = self.get_mut(vm.heap).take(wanted, line, bound);
            out.push_str(&piece);
            let done = limit.is_some_and(|limit| out.chars().count() >= limit)
                || (line && !self.get(vm.heap).remaining().is_empty());
            if done {
                return Ok(out);
            }
        }
    }

    /// Reads and decodes the rest of the buffer into the read-ahead; `false` at
    /// the end of the stream.
    ///
    /// A `None` from the buffer is CPython's `BlockingIOError` for a `read()` to
    /// the end (`read_all`), and its `TypeError` on the chunked paths.
    fn load(&self, read_all: bool, vm: &mut VM<'h>) -> RunResult<bool> {
        let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
        defer_drop!(buffer, vm);
        let data = call_method(buffer, StaticStrings::Read, ArgValues::Empty, vm)?;
        defer_drop!(data, vm);
        let bytes = match data.py_value(vm) {
            PyValue::Bytes(bytes) => {
                // The copy and its decoded text are live together; preflight both.
                let len = bytes.as_slice(vm).len();
                let decoded = max_decoded_len(len, &self.get(vm.heap).errors);
                vm.heap.tracker.check_allocation(len.saturating_add(decoded))?;
                bytes.as_slice(vm).to_vec()
            }
            PyValue::None if read_all => {
                return Err(SimpleException::new_msg(ExcType::BlockingIOError, "Read returned None.").into());
            }
            _ => {
                return Err(ExcType::type_error(format!(
                    "underlying read() should have returned a bytes-like object, not '{}'",
                    data.py_type_name(vm)
                )));
            }
        };
        if bytes.is_empty() {
            return Ok(false);
        }
        let wrapper = self.get(vm.heap);
        let text = wrapper.codec.codec().decode(&bytes, &wrapper.errors)?;
        let wrapper = self.get_mut(vm.heap);
        if wrapper.newline.is_universal() {
            wrapper.seen.record(&text);
        }
        wrapper.ahead = Some(ReadAhead { text, pos: 0 });
        Ok(true)
    }

    /// `readlines(hint=-1, /)`, `IOBase`'s, over `readline()`.
    fn readlines(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let hint = args.reject_kwargs("_IOBase.readlines", vm.heap)?;
        let hint = optional_size(hint.get_zero_one_arg("readlines", vm.heap)?, vm)?.unwrap_or(-1);
        self.ensure_open(vm)?;
        // Guarded so a limit error mid-loop releases the lines built so far.
        let mut lines_guard = DropGuard::new(Vec::new(), vm);
        let (lines, vm) = lines_guard.as_parts_mut();
        let mut total: i64 = 0;
        loop {
            // A native buffer runs no bytecode between lines, so poll the limits here.
            vm.heap.tracker.check_memory_time_every(lines.len())?;
            let line = self.read_text(None, true, vm)?;
            if line.is_empty() {
                break;
            }
            let length = i64::try_from(line.chars().count()).unwrap_or(i64::MAX);
            vm.heap
                .tracker
                .check_growth(lines.len(), lines.capacity(), VALUE_SIZE)?;
            lines.push(Value::from_str(line, vm.heap));
            if hint > 0 {
                if length > hint - total {
                    break;
                }
                total += length;
            }
        }
        let (lines, vm) = lines_guard.into_parts();
        Ok(Value::Ref(vm.heap.allocate(HeapData::List(List::new(lines)))))
    }

    /// Writes one `str`: `\n` becomes the `newline` terminator, the text is
    /// encoded and passed to `buffer.write()`, and the read-ahead is dropped.
    fn write_value(&self, value: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        if PyStr::from_value(value, vm).is_none() {
            return Err(ExcType::type_error(format!(
                "write() argument must be str, not {}",
                value.py_type_name(vm)
            )));
        }
        self.ensure_open(vm)?;
        if !self.get(vm.heap).can.writable {
            return Err(ExcType::unsupported_operation("not writable"));
        }
        let text = PyStr::from_value(value, vm).expect("checked above");
        let text = text.as_str(vm);
        // `newline='\r\n'` can double the text, so the copy and its translation peak at
        // 3x, then the translation and its encoding at 4x.
        vm.heap.tracker.check_allocation(text.len().saturating_mul(4))?;
        let text = text.to_owned();
        let wrapper = self.get(vm.heap);
        let length = position_value(text.chars().count());
        let flush = wrapper.line_buffering && text.contains(['\n', '\r']);
        let (text, _) = wrapper.newline.translate_write(text);
        let data = wrapper.codec.codec().encode(&text, &wrapper.errors, &vm.heap.tracker)?;
        self.get_mut(vm.heap).ahead = None;
        let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
        defer_drop!(buffer, vm);
        let chunk = allocate_bytes(data, vm.heap);
        let result = call_method(buffer, StaticStrings::Write, ArgValues::One(chunk), vm)?;
        result.drop_with(vm);
        if flush {
            self.flush_buffer(vm)?;
        }
        Ok(length)
    }

    /// `tell()`: the buffer's position less the bytes of the unread read-ahead,
    /// passed through unchecked like CPython's.
    fn tell(&self, vm: &mut VM<'h>) -> RunResult<i64> {
        self.ensure_open(vm)?;
        if !self.get(vm.heap).can.seekable {
            return Err(ExcType::unsupported_operation("underlying stream is not seekable"));
        }
        self.flush_buffer(vm)?;
        let wrapper = self.get(vm.heap);
        let (buffer, unread) = (wrapper.buffer.clone_with_heap(vm.heap), wrapper.remaining().len());
        defer_drop!(buffer, vm);
        let pos = call_method(buffer, StaticStrings::Tell, ArgValues::Empty, vm)?;
        defer_drop!(pos, vm);
        let unread = i64::try_from(unread).unwrap_or(i64::MAX);
        Ok(pos.as_int(vm)?.saturating_sub(unread))
    }

    /// `seek(cookie, whence=0)`: to a position `tell()` gave, the current one,
    /// or the end; the read-ahead is dropped.
    fn seek(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (cookie, whence) = seek_args(args, "TextIOWrapper.seek", vm)?;
        self.ensure_open(vm)?;
        if !self.get(vm.heap).can.seekable {
            return Err(ExcType::unsupported_operation("underlying stream is not seekable"));
        }
        let (cookie, whence) = match whence {
            0 => (cookie, 0),
            1 if cookie != 0 => return Err(ExcType::unsupported_operation("can't do nonzero cur-relative seeks")),
            1 => (self.tell(vm)?, 0),
            2 if cookie != 0 => return Err(ExcType::unsupported_operation("can't do nonzero end-relative seeks")),
            2 => (0, 2),
            _ => return Err(ExcType::value_error_invalid_whence(whence, false)),
        };
        if cookie < 0 {
            return Err(ExcType::value_error(format!("negative seek position {cookie}")));
        }
        self.flush_buffer(vm)?;
        self.get_mut(vm.heap).ahead = None;
        let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
        defer_drop!(buffer, vm);
        let pos = call_method(
            buffer,
            StaticStrings::Seek,
            ArgValues::Two(Value::Int(cookie), Value::Int(whence)),
            vm,
        )?;
        Ok(if whence == 2 {
            pos
        } else {
            pos.drop_with(vm);
            Value::Int(cookie)
        })
    }

    /// `close()`: nothing once closed; otherwise flush, then close the buffer.
    fn close(&self, vm: &mut VM<'h>) -> RunResult<()> {
        if self.is_closed(vm)? {
            return Ok(());
        }
        let flushed = self.flush_buffer(vm);
        let buffer = self.get(vm.heap).buffer.clone_with_heap(vm.heap);
        defer_drop!(buffer, vm);
        let result = call_method(buffer, StaticStrings::Close, ArgValues::Empty, vm)?;
        result.drop_with(vm);
        flushed
    }
}
