//! The streams of the `io` module, and the newline handling they share with
//! `open()` text files.
//!
//! [`StringIo`] and [`BytesIo`] are leaf heap objects owning their buffers as
//! plain Rust data, so they hold no heap references and dump with the session.
//! Their methods follow CPython's C implementations (`Modules/_io/stringio.c`
//! and `bytesio.c`), including where the two word the same error differently.
//!
//! [`TextWrapper`] and [`Buffered`] are `TextIOWrapper(buffer)` and the
//! `Buffered*(raw)` classes built over another stream, whose methods they call
//! synchronously through [`call_method`]. [`NewlineDecoder`] is
//! `IncrementalNewlineDecoder`.

pub(crate) mod buffered;
pub(crate) mod bytes_io;
pub(crate) mod newline;
pub(crate) mod newline_decoder;
pub(crate) mod string_io;
pub(crate) mod text_wrapper;

use std::fmt::Write;

pub(crate) use buffered::Buffered;
pub(crate) use bytes_io::{BytesIo, PyBytesIoImpl};
pub(crate) use newline::{Newline, translate_newlines};
pub(crate) use newline_decoder::{NewlineDecoder, PyNewlineDecoderImpl};
pub(crate) use string_io::{PyStringIoImpl, StringIo};
pub(crate) use text_wrapper::TextWrapper;

use crate::{
    args::ArgValues,
    bytecode::{CallResult, RunReentryGuard, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{DropWithContext, Heap, HeapData, HeapId},
    intern::StaticStrings,
    py_attrs::MethodCall,
    py_value::PyValue,
    types::{LazyHeapSet, PyTrait},
    value::{EitherStr, Value},
};

/// CPython's `DEFAULT_BUFFER_SIZE`, also the buffered classes' default chunk size.
pub(crate) const DEFAULT_BUFFER_SIZE: i64 = 128 * 1024;

/// Runs an `open()`-file descriptor, sending `io` wrappers, which share the file types, to their own methods.
pub(crate) fn call_file_descriptor<'h>(
    receiver: &mut PyValue<'h>,
    attr: &EitherStr,
    call: MethodCall,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    match receiver {
        PyValue::TextWrapper(_) | PyValue::Buffered(_) => receiver.py_call_attr(vm, attr, args),
        _ => call(receiver, args, vm),
    }
}

/// `stream.<method>(*args)`, run to completion.
///
/// A Python-defined method runs in a nested frame; one that reaches the host
/// (an `open()` file's `read`) raises `NotImplementedError`, since a wrapper's
/// Rust code cannot suspend. That is why the wrappers refuse `open()` files.
///
/// A native re-entry level is held for the call even when `stream` is itself a
/// wrapper, so a deep stack of wrappers raises `RecursionError` instead of
/// overflowing the Rust stack.
pub(crate) fn call_method(stream: &Value, method: StaticStrings, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    if let Err(error) = vm.enter_run_reentry() {
        args.drop_with(vm);
        return Err(error.into());
    }
    let mut vm = RunReentryGuard::new(vm);
    let name = vm.interns.intern_static(method);
    let stream = stream.clone_with_heap(vm.heap);
    vm.call_attr(stream, name, args)?.finish_synchronously(&mut vm)
}

/// `stream.<attr>`, run to completion like [`call_method`].
pub(crate) fn get_attr(stream: &Value, attr: StaticStrings, vm: &mut VM<'_>) -> RunResult<Value> {
    vm.enter_run_reentry()?;
    let mut vm = RunReentryGuard::new(vm);
    let attr = EitherStr::Interned(vm.interns.intern_static(attr));
    stream.py_getattr(&attr, &mut vm)?.finish_synchronously(&mut vm)
}

/// Writes ` name=<repr>` for the repr of wrapper `self_id` when `stream` has a `name`.
///
/// CPython's `Py_ReprEnter` guard: a name whose repr leads back to the wrapper
/// raises `RuntimeError` rather than recursing.
pub(crate) fn write_name_repr(
    f: &mut impl Write,
    self_id: HeapId,
    stream: &Value,
    class: &str,
    vm: &mut VM<'_>,
    heap_ids: &mut LazyHeapSet,
) -> RunResult<()> {
    if heap_ids.contains(&self_id) {
        return Err(ExcType::runtime_error_reentrant_repr(class));
    }
    // Held across the name's repr, which can be another wrapper's: a long chain then
    // raises `RecursionError` instead of overflowing the Rust stack.
    vm.enter_run_reentry()?;
    let vm = &mut *RunReentryGuard::new(vm);
    // CPython leaves the name out when looking it up raises `AttributeError` or `ValueError`.
    let name = match get_attr(stream, StaticStrings::Name, vm) {
        Ok(name) => name,
        Err(err) if err.is_catchable(ExcType::AttributeError) || err.is_catchable(ExcType::ValueError) => {
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    defer_drop!(name, vm);
    f.write_str(" name=")?;
    heap_ids.insert(self_id);
    let result = name.py_repr_fmt(f, vm, heap_ids);
    heap_ids.remove(&self_id);
    result
}

/// `bool(stream.<method>())`, the capability checks the wrappers make.
pub(crate) fn call_bool(stream: &Value, method: StaticStrings, vm: &mut VM<'_>) -> RunResult<bool> {
    let result = call_method(stream, method, ArgValues::Empty, vm)?;
    defer_drop!(result, vm);
    result.py_bool(vm)
}

/// Refuses an `open()` file as the stream a wrapper is built over, since every
/// read or write of one is a host call the wrapper could not wait for.
pub(crate) fn reject_open_file(stream: &Value, class: &str, heap: &Heap) -> RunResult<()> {
    if matches!(stream, Value::Ref(id) if matches!(heap.get(*id), HeapData::OpenFile(_))) {
        Err(ExcType::not_implemented(format!(
            "{class}() over an open() file is not supported; open the file in the mode you need instead"
        ))
        .into())
    } else {
        Ok(())
    }
}

/// Whether `value` is an `open()` file or an [`is_io_stream`] object.
///
/// Monty cannot hand out these objects' methods as values, so code that
/// CPython writes as `fp.write(...)` through a looked-up attribute (`json.dump`,
/// `csv.writer`, `print(file=...)`) must call them by name with `call_attr`.
pub(crate) fn is_native_stream(value: &Value, heap: &Heap) -> bool {
    matches!(value, Value::Ref(id) if matches!(heap.get(*id), HeapData::OpenFile(_))) || is_io_stream(value, heap)
}

/// Whether `value` is a `StringIO`, `BytesIO` or wrapper built by the `io`
/// module, whose methods complete without suspending to the host.
pub(crate) fn is_io_stream(value: &Value, heap: &Heap) -> bool {
    matches!(
        value,
        Value::Ref(id) if matches!(
            heap.get(*id),
            HeapData::StringIo(_) | HeapData::BytesIo(_) | HeapData::TextWrapper(_) | HeapData::Buffered(_)
        )
    )
}

/// An optional `size`/`hint` argument, as CPython's
/// `_Py_convert_optional_to_ssize_t` reads it: `None` or absent, else an
/// `__index__` value that must fit `ssize_t`, which is narrower than `i64` on 32-bit targets.
pub(crate) fn optional_size(arg: Option<Value>, vm: &mut VM<'_>) -> RunResult<Option<i64>> {
    let Some(arg) = arg else {
        return Ok(None);
    };
    defer_drop!(arg, vm);
    let size = match arg {
        Value::None => return Ok(None),
        Value::Int(n) => *n,
        _ => match arg.py_index_impl(vm)? {
            Some(index) => {
                defer_drop!(index, vm);
                index.as_int_with_overflow(vm, overflow_index_sized)?
            }
            None => return Err(ExcType::type_error_integer_or_none(&arg.py_type_name(vm))),
        },
    };
    isize::try_from(size).map_err(|_| overflow_index_sized())?;
    Ok(Some(size))
}

/// The `OverflowError` CPython's `PyNumber_AsSsize_t(obj, OverflowError)` raises.
fn overflow_index_sized() -> RunError {
    ExcType::overflow_index_sized_int().into()
}

/// `seek(pos, whence=0, /)`'s arguments: `pos` as a C `ssize_t` (so within `isize`), `whence` as a C `int`.
///
/// Keywords are refused with `{kw_name}() takes no keyword arguments`.
pub(crate) fn seek_args(args: ArgValues, kw_name: &str, vm: &mut VM<'_>) -> RunResult<(i64, i64)> {
    let (pos, whence) = args
        .reject_kwargs(kw_name, vm.heap)?
        .get_one_two_args("seek", vm.heap)?;
    defer_drop!(pos, vm);
    defer_drop!(whence, vm);
    let pos = pos.as_int(vm)?;
    isize::try_from(pos).map_err(|_| ExcType::overflow_c_ssize_t())?;
    let whence = match whence {
        Some(whence) => {
            let whence = whence.as_int_with_overflow(vm, ExcType::overflow_c_int)?;
            i32::try_from(whence).map_err(|_| ExcType::overflow_c_int())?;
            whence
        }
        None => 0,
    };
    Ok((pos, whence))
}

/// A non-negative position or size as a stream offset: CPython's `OverflowError`
/// past `ssize_t`, which on 32-bit targets is below `i64::MAX`.
pub(crate) fn stream_position(pos: i64) -> RunResult<usize> {
    isize::try_from(pos)
        .ok()
        .and_then(|pos| usize::try_from(pos).ok())
        .ok_or_else(ExcType::overflow_c_ssize_t)
}

/// A size argument as a limit: negative means unlimited, as `-1` does in CPython.
pub(crate) fn non_negative(size: Option<i64>) -> Option<usize> {
    size.and_then(|size| usize::try_from(size).ok())
}

/// The bytes a stream buffer of `capacity` allocates to hold `needed` bytes,
/// or zero if it already fits.
///
/// Mirrors `Vec::reserve`'s amortized doubling. The writes reserve the whole
/// result in one step, so preflighting this covers the seek padding and the
/// data together rather than missing a second doubling between them.
pub(crate) fn buffer_growth(needed: usize, capacity: usize) -> usize {
    if needed <= capacity {
        0
    } else {
        needed.max(capacity.saturating_mul(2)) - capacity
    }
}

/// A position or length as a Python `int`.
pub(crate) fn position_value(pos: usize) -> Value {
    Value::Int(i64::try_from(pos).unwrap_or(i64::MAX))
}

/// `fileno()` / `detach()`: `UnsupportedOperation`, after `TypeError` for any argument.
pub(crate) fn unsupported_no_args(name: &'static str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    if matches!(args, ArgValues::Empty) {
        Err(ExcType::unsupported_operation(name))
    } else {
        args.drop_with(vm);
        Err(ExcType::type_error_takes_no_arguments(name))
    }
}
