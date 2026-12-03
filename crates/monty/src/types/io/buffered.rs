//! `io.BufferedReader`, `BufferedWriter`, `BufferedRandom` and `BufferedRWPair`
//! built over another binary stream.
//!
//! Monty's versions buffer reads only as far as `peek()` and `readline()`
//! need, and write straight through to the raw stream: there are no
//! finalizers to flush a write buffer when the object is collected, so a held
//! write could be lost. Raw streams are read with `read(n)`, since Monty has
//! no `bytearray` for CPython's `readinto()` (see `limitations/io.md`).

use std::{fmt::Write, mem};

use serde::{Deserialize, Serialize};

use super::{
    DEFAULT_BUFFER_SIZE, buffer_growth, bytes_io::bytes_payload, call_bool, call_method, get_attr, non_negative,
    optional_size, position_value, reject_open_file, seek_args, write_name_repr,
};
use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    hash::{HashValue, identity_hash},
    heap::{DropGuard, DropWithContext, HeapData, HeapId, HeapItem, HeapObjectRead},
    intern::StaticStrings,
    py_value::PyValue,
    types::{LazyHeapSet, List, PyTrait, Type, TypeRef, bytes::allocate_bytes},
    value::{EitherStr, VALUE_SIZE, Value},
};

/// Which buffered class an object is, fixing the methods it offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum BufferedKind {
    Reader,
    Writer,
    Random,
    RwPair,
}

impl BufferedKind {
    /// The kind a constructor call builds.
    fn of(ty: Type) -> Self {
        match ty {
            Type::BufferedReader => Self::Reader,
            Type::BufferedWriter => Self::Writer,
            Type::BufferedRandom => Self::Random,
            _ => Self::RwPair,
        }
    }

    /// The Python type objects of this kind report.
    fn py_type(self) -> Type {
        match self {
            Self::Reader => Type::BufferedReader,
            Self::Writer => Type::BufferedWriter,
            Self::Random => Type::BufferedRandom,
            Self::RwPair => Type::BufferedRwPair,
        }
    }

    fn reads(self) -> bool {
        !matches!(self, Self::Writer)
    }

    fn writes(self) -> bool {
        !matches!(self, Self::Reader)
    }
}

/// A buffered binary stream over `raw`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Buffered {
    kind: BufferedKind,
    /// The raw stream (a pair's reader). Owned; `None` once detached.
    raw: Value,
    /// A pair's writer. Owned; `None` for the other kinds.
    writer: Value,
    /// Bytes read from `raw` but not yet returned, for `peek()` and `readline()`.
    ahead: ReadAhead,
    /// The chunk size for `peek()`, `read1()` and `readline()` reads.
    buffer_size: usize,
    /// Set by `detach()`.
    detached: bool,
}

/// Bytes read from the raw stream but not yet returned.
///
/// The first `pos` bytes of `buf` are consumed, so taking a line copies only that line
/// rather than the bytes after it.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ReadAhead {
    #[serde(with = "serde_bytes")]
    buf: Vec<u8>,
    pos: usize,
}

impl ReadAhead {
    fn bytes(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    fn len(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn clear(&mut self) {
        self.buf.clear();
        self.pos = 0;
    }

    /// Consumes the first `n` held bytes, or all of them for `None`. Only a partial take
    /// copies (see [`Self::copy_len`]); taking everything hands over the buffer.
    fn take(&mut self, n: Option<usize>) -> Vec<u8> {
        match n {
            Some(n) if n < self.len() => {
                let out = self.bytes()[..n].to_vec();
                self.pos += n;
                out
            }
            _ if self.pos == 0 => mem::take(&mut self.buf),
            _ => {
                let out = self.bytes().to_vec();
                self.clear();
                out
            }
        }
    }

    /// The bytes [`Self::take`] copies for `n`, to preflight before taking them.
    fn copy_len(&self, n: Option<usize>) -> usize {
        match n {
            Some(n) if n < self.len() => n,
            _ if self.pos == 0 => 0,
            _ => self.len(),
        }
    }

    /// The allocation `extend` may need for `extra` more bytes.
    fn growth(&self, extra: usize) -> usize {
        buffer_growth(self.len() + extra, self.buf.capacity())
    }

    /// Appends `chunk`, first dropping the consumed bytes.
    fn extend(&mut self, chunk: Vec<u8>) {
        self.buf.drain(..self.pos);
        self.pos = 0;
        if self.buf.is_empty() {
            self.buf = chunk;
        } else {
            self.buf.extend(chunk);
        }
    }
}

/// `BufferedReader(raw, buffer_size=DEFAULT_BUFFER_SIZE)`; one struct per class so arity errors name it.
#[derive(FromArgs)]
#[from_args(name = "BufferedReader", style = c_named, at_most_total)]
struct ReaderArgs {
    raw: Value,
    #[from_args(default = Value::Int(DEFAULT_BUFFER_SIZE))]
    buffer_size: Value,
}

/// `BufferedWriter(raw, buffer_size=DEFAULT_BUFFER_SIZE)`; one struct per class so arity errors name it.
#[derive(FromArgs)]
#[from_args(name = "BufferedWriter", style = c_named, at_most_total)]
struct WriterArgs {
    raw: Value,
    #[from_args(default = Value::Int(DEFAULT_BUFFER_SIZE))]
    buffer_size: Value,
}

/// `BufferedRandom(raw, buffer_size=DEFAULT_BUFFER_SIZE)`; one struct per class so arity errors name it.
#[derive(FromArgs)]
#[from_args(name = "BufferedRandom", style = c_named, at_most_total)]
struct RandomArgs {
    raw: Value,
    #[from_args(default = Value::Int(DEFAULT_BUFFER_SIZE))]
    buffer_size: Value,
}

/// `BufferedRWPair(reader, writer, buffer_size=DEFAULT_BUFFER_SIZE, /)`.
#[derive(FromArgs)]
#[from_args(name = "BufferedRWPair", style = unpack, kwarg_error_name = "BufferedRWPair")]
struct PairArgs {
    #[from_args(pos_only)]
    reader: Value,
    #[from_args(pos_only)]
    writer: Value,
    #[from_args(pos_only, default = Value::Int(DEFAULT_BUFFER_SIZE))]
    buffer_size: Value,
}

impl Buffered {
    /// The shared constructor of the four buffered classes; `ty` says which.
    ///
    /// The raw stream's capabilities are checked as CPython checks them, so an
    /// object without `readable()` raises its `AttributeError` here.
    pub(crate) fn init(ty: Type, vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let kind = BufferedKind::of(ty);
        let (raw, writer, buffer_size) = match kind {
            BufferedKind::Reader => {
                let ReaderArgs { raw, buffer_size } = ReaderArgs::from_args(args, vm)?;
                (raw, Value::None, buffer_size)
            }
            BufferedKind::Writer => {
                let WriterArgs { raw, buffer_size } = WriterArgs::from_args(args, vm)?;
                (raw, Value::None, buffer_size)
            }
            BufferedKind::Random => {
                let RandomArgs { raw, buffer_size } = RandomArgs::from_args(args, vm)?;
                (raw, Value::None, buffer_size)
            }
            BufferedKind::RwPair => {
                let PairArgs {
                    reader,
                    writer,
                    buffer_size,
                } = PairArgs::from_args(args, vm)?;
                (reader, writer, buffer_size)
            }
        };
        let mut guard = DropGuard::new((raw, writer), vm);
        let ((raw, writer), vm) = guard.as_parts_mut();
        let buffer_size = Self::check(kind, raw, writer, buffer_size, vm)?;
        let ((raw, writer), vm) = guard.into_parts();
        let stream = Self {
            kind,
            raw,
            writer,
            ahead: ReadAhead::default(),
            buffer_size,
            detached: false,
        };
        Ok(Value::Ref(vm.heap.allocate(HeapData::Buffered(Box::new(stream)))))
    }

    /// Checks the streams can do what `kind` needs and returns the validated buffer size.
    fn check(kind: BufferedKind, raw: &Value, writer: &Value, buffer_size: Value, vm: &mut VM<'_>) -> RunResult<usize> {
        defer_drop!(buffer_size, vm);
        let class = kind.py_type().dunder_name();
        reject_open_file(raw, class, vm.heap)?;
        reject_open_file(writer, class, vm.heap)?;
        match kind {
            BufferedKind::Reader => require(raw, StaticStrings::Readable, "readable", vm)?,
            BufferedKind::Writer => require(raw, StaticStrings::Writable, "writable", vm)?,
            BufferedKind::Random => {
                require(raw, StaticStrings::Seekable, "seekable", vm)?;
                require(raw, StaticStrings::Readable, "readable", vm)?;
                require(raw, StaticStrings::Writable, "writable", vm)?;
            }
            BufferedKind::RwPair => {
                require(raw, StaticStrings::Readable, "readable", vm)?;
                require(writer, StaticStrings::Writable, "writable", vm)?;
            }
        }
        match buffer_size.as_int(vm)? {
            size if size <= 0 => Err(ExcType::value_error("buffer size must be strictly positive")),
            size => usize::try_from(size).map_err(|_| ExcType::overflow_c_ssize_t()),
        }
    }

    /// The Python type this stream reports.
    pub(crate) fn py_type(&self) -> Type {
        self.kind.py_type()
    }

    /// Invokes `on_child` for each heap id this stream owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        for value in [&self.raw, &self.writer] {
            if let Value::Ref(id) = value {
                on_child(*id);
            }
        }
    }
}

/// Raises CPython's `File or stream is not readable.` (or writable / seekable)
/// when `stream.<method>()` is false.
fn require(stream: &Value, method: StaticStrings, what: &str, vm: &mut VM<'_>) -> RunResult<()> {
    if call_bool(stream, method, vm)? {
        Ok(())
    } else {
        Err(ExcType::unsupported_operation(&format!(
            "File or stream is not {what}."
        )))
    }
}

impl HeapItem for Buffered {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.raw.py_dec_ref_ids(stack);
        self.writer.py_dec_ref_ids(stack);
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Buffered> {
    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).kind.py_type().into()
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

    /// `<_io.BufferedReader>`, with the raw stream's `name` when it has one; a
    /// pair uses the default object repr, as in CPython.
    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let stream = self.get(vm.heap);
        let (kind, raw, detached) = (stream.kind, stream.raw.clone_with_heap(vm.heap), stream.detached);
        defer_drop!(raw, vm);
        if kind == BufferedKind::RwPair {
            return self.py_default_repr_fmt(f, vm);
        }
        write!(f, "<{}", kind.py_type())?;
        if !detached {
            write_name_repr(f, self.id(), raw, &kind.py_type().to_string(), vm, heap_ids)?;
        }
        Ok(f.write_char('>')?)
    }

    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_is_iterator(&self, _vm: &VM<'h>) -> bool {
        true
    }

    /// `iter(b) is b`; `IOBase.__iter__` refuses a closed stream.
    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        self.ensure_attached(vm)?;
        if self.is_closed(vm)? {
            Err(ExcType::value_error_closed_file())
        } else {
            Ok(CallResult::Value(self.clone_value(vm.heap)))
        }
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let line = self.readline(None, vm)?;
        Ok((!line.is_empty()).then(|| CallResult::Value(allocate_bytes(line, vm.heap))))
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
        let kind = self.get(vm.heap).kind;
        let value = match attr.static_string(vm.interns) {
            Some(StaticStrings::Raw) if kind != BufferedKind::RwPair => {
                self.ensure_attached(vm)?;
                self.get(vm.heap).raw.clone_with_heap(vm.heap)
            }
            Some(StaticStrings::Closed) => Value::Bool(self.is_closed(vm)?),
            Some(attr @ (StaticStrings::Name | StaticStrings::Mode)) if kind != BufferedKind::RwPair => {
                self.ensure_attached(vm)?;
                let raw = self.get(vm.heap).raw.clone_with_heap(vm.heap);
                defer_drop!(raw, vm);
                get_attr(raw, attr, vm)?
            }
            _ => return Ok(None),
        };
        Ok(Some(CallResult::Value(value)))
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &EitherStr, args: ArgValues) -> RunResult<CallResult> {
        let kind = self.get(vm.heap).kind;
        let class = kind.py_type().dunder_name();
        let value = match attr.static_string(vm.interns) {
            Some(method @ (StaticStrings::Read | StaticStrings::Read1)) => {
                let name = if method == StaticStrings::Read { "read" } else { "read1" };
                let size = args.reject_kwargs(&format!("{class}.{name}"), vm.heap)?;
                let size = optional_size(size.get_zero_one_arg(name, vm.heap)?, vm)?;
                if !kind.reads() {
                    return Err(ExcType::unsupported_operation(name));
                }
                self.ensure_readable(vm, "read of closed file")?;
                let data = if method == StaticStrings::Read {
                    match size {
                        Some(size) if size < -1 => {
                            return Err(ExcType::value_error("read length must be non-negative or -1"));
                        }
                        size => self.read(non_negative(size), vm)?,
                    }
                } else {
                    self.read1(non_negative(size), vm)?
                };
                allocate_bytes(data, vm.heap)
            }
            Some(StaticStrings::Peek) if kind.reads() => {
                let size = args.reject_kwargs(&format!("{class}.peek"), vm.heap)?;
                let size = size.get_zero_one_arg("peek", vm.heap)?;
                defer_drop!(size, vm);
                if let Some(size) = size {
                    size.as_int(vm)?;
                }
                self.ensure_readable(vm, "peek of closed file")?;
                if self.get(vm.heap).ahead.is_empty() {
                    let chunk = self.read_raw(Some(self.get(vm.heap).buffer_size), vm)?;
                    self.get_mut(vm.heap).ahead.extend(chunk);
                }
                vm.heap.tracker.check_allocation(self.get(vm.heap).ahead.len())?;
                allocate_bytes(self.get(vm.heap).ahead.bytes().to_vec(), vm.heap)
            }
            Some(StaticStrings::Readline) => {
                let size = args.reject_kwargs(&format!("{class}.readline"), vm.heap)?;
                let size = optional_size(size.get_zero_one_arg("readline", vm.heap)?, vm)?;
                let line = self.readline(non_negative(size), vm)?;
                allocate_bytes(line, vm.heap)
            }
            Some(StaticStrings::Readlines) => self.readlines(args, vm)?,
            Some(StaticStrings::Write) => {
                let data = args
                    .reject_kwargs(&format!("{class}.write"), vm.heap)?
                    .get_one_arg(&format!("{class}.write"), vm.heap)?;
                defer_drop!(data, vm);
                if !kind.writes() {
                    return Err(ExcType::unsupported_operation("write"));
                }
                let data = bytes_payload(data, vm)?;
                self.ensure_open(vm, "write to closed file")?;
                self.write(data, vm)?
            }
            Some(StaticStrings::Writelines) => {
                let lines = args
                    .reject_kwargs("_IOBase.writelines", vm.heap)?
                    .get_one_arg("_IOBase.writelines", vm.heap)?;
                defer_drop!(lines, vm);
                self.ensure_attached(vm)?;
                if self.is_closed(vm)? {
                    return Err(ExcType::value_error_closed_file());
                }
                let iter = lines
                    .clone_with_heap(vm.heap)
                    .into_py_iter(vm)?
                    .require_synchronous(vm)?;
                defer_drop!(iter, vm);
                let mut iter = iter.read(vm);
                while let Some(line) = iter.py_next(vm)? {
                    defer_drop!(line, vm);
                    if !kind.writes() {
                        return Err(ExcType::unsupported_operation("write"));
                    }
                    let data = bytes_payload(line, vm)?;
                    let written = self.write(data, vm)?;
                    written.drop_with(vm);
                }
                Value::None
            }
            Some(StaticStrings::Flush) => {
                args.check_zero_args(&format!("{class}.flush"), vm.heap)?;
                self.flush(vm)?;
                Value::None
            }
            Some(StaticStrings::Close) => {
                args.check_zero_args(&format!("{class}.close"), vm.heap)?;
                self.close(vm)?;
                Value::None
            }
            Some(StaticStrings::Tell) => {
                args.check_zero_args(&format!("{class}.tell"), vm.heap)?;
                self.ensure_attached(vm)?;
                if kind == BufferedKind::RwPair {
                    return Err(ExcType::unsupported_operation("seek"));
                }
                position_value(self.tell(vm)?)
            }
            Some(StaticStrings::Seek) => {
                if kind == BufferedKind::RwPair {
                    args.drop_with(vm);
                    return Err(ExcType::unsupported_operation("seek"));
                }
                let (pos, whence) = seek_args(args, &format!("{class}.seek"), vm)?;
                self.ensure_attached(vm)?;
                // 3 and 4 are `SEEK_DATA` / `SEEK_HOLE`, left for the raw stream to accept or refuse.
                if !(0..=4).contains(&whence) {
                    return Err(ExcType::value_error_whence_unsupported(whence));
                }
                self.ensure_open(vm, "seek of closed file")?;
                // The raw stream is ahead of this one by the bytes held for `peek()`.
                let ahead = i64::try_from(self.get(vm.heap).ahead.len()).unwrap_or(i64::MAX);
                let pos = if whence == 1 {
                    pos.checked_sub(ahead)
                        .ok_or_else(|| SimpleException::new_msg(ExcType::OverflowError, "new position too large"))?
                } else {
                    pos
                };
                let raw = self.get(vm.heap).raw.clone_with_heap(vm.heap);
                defer_drop!(raw, vm);
                let moved = call_method(
                    raw,
                    StaticStrings::Seek,
                    ArgValues::Two(Value::Int(pos), Value::Int(whence)),
                    vm,
                )?;
                // Only a seek that succeeded leaves the held bytes behind.
                self.get_mut(vm.heap).ahead.clear();
                moved
            }
            Some(StaticStrings::Truncate) => {
                let pos = args.reject_kwargs(&format!("{class}.truncate"), vm.heap)?;
                let pos = pos.get_zero_one_arg("truncate", vm.heap)?;
                let mut guard = DropGuard::new(pos, vm);
                let (pos, vm) = guard.as_parts_mut();
                self.ensure_open(vm, "truncate of closed file")?;
                if !kind.writes() || kind == BufferedKind::RwPair {
                    return Err(ExcType::unsupported_operation("truncate"));
                }
                self.flush(vm)?;
                self.rewind(vm)?;
                let pos = match pos.take() {
                    Some(pos) if !matches!(pos, Value::None) => pos,
                    other => {
                        other.drop_with(vm);
                        position_value(self.tell(vm)?)
                    }
                };
                let raw = self.get(vm.heap).raw.clone_with_heap(vm.heap);
                defer_drop!(raw, vm);
                call_method(raw, StaticStrings::Truncate, ArgValues::One(pos), vm)?
            }
            Some(StaticStrings::Detach) => {
                args.check_zero_args(&format!("{class}.detach"), vm.heap)?;
                self.ensure_attached(vm)?;
                if kind == BufferedKind::RwPair {
                    return Err(ExcType::unsupported_operation("detach"));
                }
                self.flush(vm)?;
                let stream = self.get_mut(vm.heap);
                stream.detached = true;
                stream.ahead.clear();
                mem::replace(&mut stream.raw, Value::None)
            }
            Some(method @ (StaticStrings::Readable | StaticStrings::Writable | StaticStrings::Seekable)) => {
                args.check_zero_args(&format!("{class}.{}", <&str>::from(method)), vm.heap)?;
                self.ensure_attached(vm)?;
                Value::Bool(self.capability(method, vm)?)
            }
            Some(method @ (StaticStrings::Isatty | StaticStrings::Fileno)) => {
                args.check_zero_args(&format!("{class}.{}", <&str>::from(method)), vm.heap)?;
                self.ensure_attached(vm)?;
                let raw = self.get(vm.heap).raw.clone_with_heap(vm.heap);
                defer_drop!(raw, vm);
                call_method(raw, method, ArgValues::Empty, vm)?
            }
            _ => {
                args.drop_with(vm);
                return Err(ExcType::attribute_error(kind.py_type(), attr.as_str(vm.interns)));
            }
        };
        Ok(CallResult::Value(value))
    }
}

impl<'h> HeapObjectRead<'h, Buffered> {
    /// `ValueError: raw stream has been detached` once `detach()` has run.
    fn ensure_attached(&self, vm: &VM<'h>) -> RunResult<()> {
        if self.get(vm.heap).detached {
            Err(ExcType::value_error("raw stream has been detached"))
        } else {
            Ok(())
        }
    }

    /// Checks the stream is attached and open, raising `message` if it is closed.
    fn ensure_open(&self, vm: &mut VM<'h>, message: &str) -> RunResult<()> {
        self.ensure_attached(vm)?;
        if self.is_closed(vm)? {
            Err(ExcType::value_error(message))
        } else {
            Ok(())
        }
    }

    /// Like [`Self::ensure_open`], but a pair's reads check its reader, which stays usable
    /// after its writer is closed.
    fn ensure_readable(&self, vm: &mut VM<'h>, message: &str) -> RunResult<()> {
        self.ensure_attached(vm)?;
        let raw = self.get(vm.heap).raw.clone_with_heap(vm.heap);
        defer_drop!(raw, vm);
        if stream_closed(raw, vm)? {
            Err(ExcType::value_error(message))
        } else {
            Ok(())
        }
    }

    /// `raw.closed` (a pair's writer's), as CPython reads it.
    fn is_closed(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        self.ensure_attached(vm)?;
        let stream = self.get(vm.heap);
        let target = if stream.kind == BufferedKind::RwPair {
            &stream.writer
        } else {
            &stream.raw
        };
        let target = target.clone_with_heap(vm.heap);
        defer_drop!(target, vm);
        stream_closed(target, vm)
    }

    /// `readable()` / `writable()` / `seekable()`: fixed for a reader's writes and
    /// a writer's reads, otherwise the raw stream's answer.
    fn capability(&self, method: StaticStrings, vm: &mut VM<'h>) -> RunResult<bool> {
        let stream = self.get(vm.heap);
        let (kind, raw, writer) = (
            stream.kind,
            stream.raw.clone_with_heap(vm.heap),
            stream.writer.clone_with_heap(vm.heap),
        );
        defer_drop!(raw, vm);
        defer_drop!(writer, vm);
        match (kind, method) {
            (BufferedKind::Writer, StaticStrings::Readable) | (BufferedKind::Reader, StaticStrings::Writable) => {
                Ok(false)
            }
            (BufferedKind::RwPair, StaticStrings::Seekable) => Ok(false),
            (BufferedKind::RwPair, StaticStrings::Writable) => call_bool(writer, method, vm),
            _ => call_bool(raw, method, vm),
        }
    }

    /// One `raw.read(size)`, or `raw.read()` for `None`; a `None` result (no
    /// data from a non-blocking stream) reads as empty.
    fn read_raw(&self, size: Option<usize>, vm: &mut VM<'h>) -> RunResult<Vec<u8>> {
        let raw = self.get(vm.heap).raw.clone_with_heap(vm.heap);
        defer_drop!(raw, vm);
        let args = match size {
            Some(size) => ArgValues::One(position_value(size)),
            None => ArgValues::Empty,
        };
        let chunk = call_method(raw, StaticStrings::Read, args, vm)?;
        defer_drop!(chunk, vm);
        match chunk.py_value(vm) {
            PyValue::None => Ok(Vec::new()),
            _ => bytes_payload(chunk, vm),
        }
    }

    /// `read(size)`: the held bytes, then raw reads until `size` bytes or the end.
    fn read(&self, size: Option<usize>, vm: &mut VM<'h>) -> RunResult<Vec<u8>> {
        let mut out = self.take_held(size, vm)?;
        match size {
            None => {
                let chunk = self.read_raw(None, vm)?;
                vm.heap
                    .tracker
                    .check_allocation(buffer_growth(out.len() + chunk.len(), out.capacity()))?;
                out.extend(chunk);
            }
            Some(size) => {
                // Each raw read runs no bytecode of this loop's own, so poll the limits here.
                let mut reads = 0;
                while out.len() < size {
                    vm.heap.tracker.check_memory_time_every(reads)?;
                    reads += 1;
                    let chunk = self.read_raw(Some(size - out.len()), vm)?;
                    if chunk.is_empty() {
                        break;
                    }
                    vm.heap
                        .tracker
                        .check_allocation(buffer_growth(out.len() + chunk.len(), out.capacity()))?;
                    out.extend(chunk);
                }
            }
        }
        Ok(out)
    }

    /// `read1(size)`: the held bytes if any, else at most one raw read.
    fn read1(&self, size: Option<usize>, vm: &mut VM<'h>) -> RunResult<Vec<u8>> {
        if size == Some(0) {
            return Ok(Vec::new());
        }
        let stream = self.get_mut(vm.heap);
        if stream.ahead.is_empty() {
            let chunk_size = size.unwrap_or(stream.buffer_size);
            return self.read_raw(Some(chunk_size), vm);
        }
        self.take_held(size, vm)
    }

    /// Takes up to `size` held bytes (all for `None`), preflighting any copy first so a
    /// refused one leaves them in place.
    fn take_held(&self, size: Option<usize>, vm: &mut VM<'h>) -> RunResult<Vec<u8>> {
        vm.heap
            .tracker
            .check_allocation(self.get(vm.heap).ahead.copy_len(size))?;
        Ok(self.get_mut(vm.heap).ahead.take(size))
    }

    /// The next `\n`-terminated line, cut to `limit` bytes, reading chunks as needed.
    fn readline(&self, limit: Option<usize>, vm: &mut VM<'h>) -> RunResult<Vec<u8>> {
        if !self.get(vm.heap).kind.reads() {
            self.ensure_attached(vm)?;
            return Err(ExcType::unsupported_operation("read"));
        }
        self.ensure_readable(vm, "readline of closed file")?;
        // Bytes of `ahead` already searched for `\n`, so each chunk is scanned once.
        let mut scanned = 0;
        let mut chunks = 0;
        loop {
            // A small `buffer_size` makes many raw reads per line; poll the limits between them.
            vm.heap.tracker.check_memory_time_every(chunks)?;
            chunks += 1;
            let stream = self.get_mut(vm.heap);
            // A raw `read()` can re-enter this stream and drain `ahead`.
            scanned = scanned.min(stream.ahead.len());
            let end = stream.ahead.bytes()[scanned..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|i| scanned + i + 1);
            scanned = stream.ahead.len();
            let cut = match (end, limit) {
                (Some(end), Some(limit)) => Some(end.min(limit)),
                (Some(end), None) => Some(end),
                (None, Some(limit)) if stream.ahead.len() >= limit => Some(limit),
                (None, _) => None,
            };
            if cut.is_some() {
                return self.take_held(cut, vm);
            }
            let chunk_size = stream.buffer_size;
            let chunk = self.read_raw(Some(chunk_size), vm)?;
            if chunk.is_empty() {
                return self.take_held(None, vm);
            }
            let growth = self.get(vm.heap).ahead.growth(chunk.len());
            vm.heap.tracker.check_allocation(growth)?;
            self.get_mut(vm.heap).ahead.extend(chunk);
        }
    }

    /// `readlines(hint=-1, /)`, `IOBase`'s, over `readline()`.
    fn readlines(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let hint = args.reject_kwargs("_IOBase.readlines", vm.heap)?;
        let hint = optional_size(hint.get_zero_one_arg("readlines", vm.heap)?, vm)?.unwrap_or(-1);
        self.ensure_attached(vm)?;
        if self.is_closed(vm)? {
            return Err(ExcType::value_error_closed_file());
        }
        // Guarded so a limit error mid-loop releases the lines built so far.
        let mut lines_guard = DropGuard::new(Vec::new(), vm);
        let (lines, vm) = lines_guard.as_parts_mut();
        let mut total: i64 = 0;
        loop {
            // A native buffer runs no bytecode between lines, so poll the limits here.
            vm.heap.tracker.check_memory_time_every(lines.len())?;
            let line = self.readline(None, vm)?;
            if line.is_empty() {
                break;
            }
            let length = i64::try_from(line.len()).unwrap_or(i64::MAX);
            vm.heap
                .tracker
                .check_growth(lines.len(), lines.capacity(), VALUE_SIZE)?;
            lines.push(allocate_bytes(line, vm.heap));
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

    /// Writes `data` straight to the raw stream (a pair's writer), first moving
    /// a random-access raw stream back over any bytes held for reading.
    fn write(&self, data: Vec<u8>, vm: &mut VM<'h>) -> RunResult<Value> {
        self.rewind(vm)?;
        let stream = self.get(vm.heap);
        let kind = stream.kind;
        let target = if kind == BufferedKind::RwPair {
            &stream.writer
        } else {
            &stream.raw
        };
        let target = target.clone_with_heap(vm.heap);
        defer_drop!(target, vm);
        let written = position_value(data.len());
        let chunk = allocate_bytes(data, vm.heap);
        let result = call_method(target, StaticStrings::Write, ArgValues::One(chunk), vm)?;
        result.drop_with(vm);
        Ok(written)
    }

    /// Moves a random-access raw stream back over the bytes held for reading and drops them,
    /// so the raw position is this stream's own before a write or truncate.
    fn rewind(&self, vm: &mut VM<'h>) -> RunResult<()> {
        let stream = self.get(vm.heap);
        let held = stream.ahead.len();
        if stream.kind == BufferedKind::Random && held > 0 {
            let raw = stream.raw.clone_with_heap(vm.heap);
            defer_drop!(raw, vm);
            let back = -i64::try_from(held).unwrap_or(i64::MAX);
            let moved = call_method(
                raw,
                StaticStrings::Seek,
                ArgValues::Two(Value::Int(back), Value::Int(1)),
                vm,
            )?;
            moved.drop_with(vm);
            self.get_mut(vm.heap).ahead.clear();
        }
        Ok(())
    }

    /// `flush()`: a writer refuses once closed, then flushes its raw stream; a
    /// reader only checks it is open.
    fn flush(&self, vm: &mut VM<'h>) -> RunResult<()> {
        let kind = self.get(vm.heap).kind;
        if kind.writes() {
            self.ensure_open(vm, "flush of closed file")?;
            let stream = self.get(vm.heap);
            let target = if kind == BufferedKind::RwPair {
                &stream.writer
            } else {
                &stream.raw
            };
            let target = target.clone_with_heap(vm.heap);
            defer_drop!(target, vm);
            let result = call_method(target, StaticStrings::Flush, ArgValues::Empty, vm)?;
            result.drop_with(vm);
            Ok(())
        } else {
            self.ensure_attached(vm)?;
            if self.is_closed(vm)? {
                Err(ExcType::value_error_closed_file())
            } else {
                Ok(())
            }
        }
    }

    /// `close()`: nothing once closed; otherwise flush, then close the raw
    /// stream (a pair closes its writer, then its reader).
    fn close(&self, vm: &mut VM<'h>) -> RunResult<()> {
        self.ensure_attached(vm)?;
        let closed = self.is_closed(vm)?;
        // A pair whose writer was closed directly still closes its reader.
        if closed && self.get(vm.heap).kind != BufferedKind::RwPair {
            return Ok(());
        }
        let flushed = if self.get(vm.heap).kind.writes() && !closed {
            self.flush(vm)
        } else {
            Ok(())
        };
        let stream = self.get(vm.heap);
        let (raw, writer) = (
            stream.raw.clone_with_heap(vm.heap),
            stream.writer.clone_with_heap(vm.heap),
        );
        defer_drop!(raw, vm);
        defer_drop!(writer, vm);
        // A pair still closes its reader when closing the writer fails; the first error wins.
        let mut result = flushed;
        for target in [writer, raw] {
            if !matches!(target, Value::None) {
                let closed = call_method(target, StaticStrings::Close, ArgValues::Empty, vm).map(|v| v.drop_with(vm));
                result = result.and(closed);
            }
        }
        result
    }

    /// `raw.tell()` less the bytes held for reading.
    fn tell(&self, vm: &mut VM<'h>) -> RunResult<usize> {
        let stream = self.get(vm.heap);
        let (raw, held) = (stream.raw.clone_with_heap(vm.heap), stream.ahead.len());
        defer_drop!(raw, vm);
        let pos = call_method(raw, StaticStrings::Tell, ArgValues::Empty, vm)?;
        defer_drop!(pos, vm);
        let pos = pos.as_int(vm)?;
        let pos = usize::try_from(pos).map_err(|_| raw_position_error(pos))?;
        Ok(pos.saturating_sub(held))
    }
}

/// `OSError: Raw stream returned invalid position -1`, for a negative `tell()`.
fn raw_position_error(pos: i64) -> RunError {
    SimpleException::new_msg(ExcType::OSError, format!("Raw stream returned invalid position {pos}")).into()
}

/// `stream.closed`, read as a bool.
fn stream_closed(stream: &Value, vm: &mut VM<'_>) -> RunResult<bool> {
    let closed = get_attr(stream, StaticStrings::Closed, vm)?;
    defer_drop!(closed, vm);
    closed.py_bool(vm)
}
