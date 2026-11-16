//! Mutable byte storage and scoped access to its contiguous buffer.

use std::{fmt::Write, iter::successors};

use crate::{
    args::{ArgValues, FromArgs, KwargsValues, StrArg},
    bytecode::{CallResult, VM},
    codecs::Codec,
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult, SimpleException},
    heap::{
        DropGuard, DropWithContext, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReadOutput, heap_read_ref_as_field,
    },
    intern::StaticStrings,
    percent_format::{copy_bytes_template, percent_format_bytes},
    py_value::PyValue,
    resource_checks::check_repeat_size,
    types::{BytesIterator, CmpOrder, LazyHeapSet, PyTrait, Type, TypeRef, iter::checked_preallocation_hint},
    value::{EitherStr, VALUE_SIZE, Value, eq_bytes},
};

/// A bytearray owns its buffer; heap capabilities keep scoped borrows valid across aliases.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct ByteArray {
    #[serde(with = "serde_bytes")]
    bytes: Vec<u8>,
    // Exports last only for synchronous native calls and never survive a snapshot.
    #[serde(skip)]
    exports: usize,
}

impl ByteArray {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, exports: 0 }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// A mutable slice permits writes but cannot resize the buffer during a borrow.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Transfers an already-budgeted buffer into the heap without copying its contents.
    pub(crate) fn allocate(bytes: Vec<u8>, vm: &VM<'_>) -> Value {
        Value::Ref(vm.heap.allocate(HeapData::ByteArray(Self::new(bytes))))
    }

    /// Constructs from encoded text, a zero-filled size, a buffer, or an iterable of byte values.
    pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let InitArgs {
            source,
            encoding,
            errors,
        } = InitArgs::from_args(args, vm)?;
        defer_drop!(source, vm);
        defer_drop!(encoding, vm);
        defer_drop!(errors, vm);

        // Encoding requires text; validate this before trying the index or iterator protocols.
        let source_str = source.as_ref().and_then(|value| value.as_str(vm));
        if let Some(encoding) = encoding {
            let Some(text) = source_str else {
                return Err(ExcType::type_error_encoding_without_string());
            };
            let encoding = encoding.as_str(vm);
            let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
            let errors = errors.as_ref().map_or("strict", |value| value.as_str(vm));
            return Ok(Self::allocate(codec.encode(text, errors, &vm.heap.tracker)?, vm));
        }

        if source_str.is_some() {
            return Err(ExcType::type_error_string_without_encoding());
        }
        if errors.is_some() {
            return Err(ExcType::type_error_errors_without_string());
        }

        // Prefer `__index__` over iteration when the source implements both protocols.
        let count = match source {
            Some(value) => value.py_index_impl(vm)?,
            None => None,
        };
        defer_drop!(count, vm);

        let data = match (source, count) {
            (_, Some(value)) => {
                let count = value.as_int(vm)?;
                if count < 0 {
                    return Err(ExcType::value_error_negative_bytes_count());
                }

                // Preflight the full buffer so a large size fails before reaching the allocator's hard limit.
                let count = usize::try_from(count).map_err(|_| ExcType::overflow_index_sized_int())?;
                check_repeat_size(count, 1, &vm.heap.tracker)?;
                let mut data = Vec::new();
                data.try_reserve_exact(count)
                    .map_err(|_| ExcType::allocation_too_large())?;

                data.resize(count, 0);
                data
            }
            (None, None) => Vec::new(),
            // Buffers are copied; other inputs must yield integers in `0..=255`.
            (Some(value), None) => collect_bytes(value, vm)?,
        };

        Ok(Self::allocate(data, vm))
    }

    fn check_resize(&self, new_len: usize) -> RunResult<()> {
        if new_len != self.bytes.len() {
            self.check_no_exports()?;
        }
        Ok(())
    }

    fn check_no_exports(&self) -> RunResult<()> {
        if self.exports != 0 {
            return Err(SimpleException::new_msg(
                ExcType::BufferError,
                "Existing exports of data: object cannot be re-sized",
            )
            .into());
        }
        Ok(())
    }
}

#[derive(FromArgs)]
#[from_args(name = "bytearray", at_most_total, bad_arg_named)]
struct InitArgs {
    #[from_args(default)]
    source: Option<Value>,
    #[from_args(default)]
    encoding: Option<StrArg>,
    #[from_args(default)]
    errors: Option<StrArg>,
}

/// Copies bytes/bytearray buffers or collects a synchronous iterable of integer byte values.
/// Finishes collection before the caller mutates its destination, including when both are aliases.
fn collect_bytes(value: &Value, vm: &mut VM<'_>) -> RunResult<Vec<u8>> {
    if let Some(bytes) = value.as_buffer(vm) {
        check_repeat_size(bytes.len(), 1, &vm.heap.tracker)?;
        return Ok(bytes.to_vec());
    }

    // Iterable items can run Python through `__index__`; guard each yielded value on errors.
    let iterator = value.py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(iterator, vm);
    let mut iterator = iterator.read(vm);
    let hint = checked_preallocation_hint(iterator.iter_size_hint(vm), 1, &vm.heap.tracker)?;
    let mut bytes = Vec::with_capacity(hint);
    while let Some(value) = iterator.py_next(vm)? {
        defer_drop!(value, vm);
        let byte = byte_value(value, vm)?;
        vm.heap.tracker.check_growth(bytes.len(), bytes.capacity(), 1)?;
        bytes.push(byte);
        vm.heap.tracker.check_time_every(bytes.len())?;
    }
    Ok(bytes)
}

/// Applies `__index__` and rejects values outside `0..=255`, including oversized integers.
fn byte_value(value: &Value, vm: &mut VM<'_>) -> RunResult<u8> {
    let n = value.saturating_index(vm)?;
    u8::try_from(n).map_err(|_| SimpleException::new_msg(ExcType::ValueError, "byte must be in range(0, 256)").into())
}

impl HeapItem for ByteArray {
    fn py_dec_ref_ids(&mut self, _: &mut Vec<HeapId>) {}
}

/// Keeps nested native exports active until each call returns or raises.
pub(super) struct BufferExport<'h>(HeapObjectRead<'h, ByteArray>);

impl<'h> DropWithContext<VM<'h>> for BufferExport<'h> {
    fn drop_with(self, vm: &mut VM<'h>) {
        self.0.get_mut(vm.heap).exports -= 1;
    }
}

/// Pins mutable buffer storage across callbacks; immutable bytes need no export count.
pub(super) fn export_buffer<'h>(id: HeapId, vm: &mut VM<'h>) -> Option<BufferExport<'h>> {
    let HeapReadOutput::ByteArray(buffer) = vm.heap.read(id) else {
        return None;
    };
    buffer.get_mut(vm.heap).exports += 1;
    Some(BufferExport(buffer))
}

impl<'h> HeapObjectRead<'h, ByteArray> {
    /// Copies storage so mutations to the new bytearray cannot affect the source.
    pub(crate) fn allocate_copy(&self, vm: &VM<'h>) -> RunResult<Value> {
        check_repeat_size(self.get(vm.heap).bytes.len(), 1, &vm.heap.tracker)?;
        Ok(ByteArray::allocate(self.get(vm.heap).bytes.clone(), vm))
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, ByteArray> {
    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::ByteArray.into()
    }

    fn py_len(&self, vm: &VM<'h>) -> Option<usize> {
        Some(self.get(vm.heap).bytes.len())
    }

    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    /// Iterates the live buffer; mutations can change which bytes remain to be visited.
    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(BytesIterator::from_heap(self.id(), vm)))
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(eq_bytes(self.get(vm.heap).as_slice(), other, vm))
    }

    fn py_cmp(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<CmpOrder> {
        Ok(CmpOrder::Ordered(
            self.get(vm.heap).as_slice().cmp(other.get(vm.heap).as_slice()),
        ))
    }

    /// Uses bytes formatting rules but returns a mutable bytearray result.
    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        // Formatting arguments can call Python and mutate this buffer; snapshot the template first.
        let template = copy_bytes_template(self.get(vm.heap).as_slice(), &vm.heap.tracker)?;
        let value = percent_format_bytes(&template, other, vm)?;
        convert_result(value, vm).map(Some)
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        f.write_str("bytearray(")?;
        super::bytes::bytes_repr_fmt(self.get(vm.heap).as_slice(), f)?;
        Ok(f.write_char(')')?)
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        super::bytes::bytes_contains(self.get(vm.heap).as_slice(), item, vm).map(Some)
    }

    /// Integer indices return byte values; slices return independent bytearrays.
    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        if matches!(key, Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::Slice(_))) {
            let field = heap_read_ref_as_field!(self, ByteArray, bytes);
            let value = super::bytes::bytes_getitem(&field.as_slice(), key, vm)?;
            convert_result(value, vm)
        } else {
            let index = key.as_index(vm, Type::ByteArray)?;
            let byte = super::bytes::get_byte_at_index(self.get(vm.heap).as_slice(), index)
                .ok_or_else(|| SimpleException::new_msg(ExcType::IndexError, "bytearray index out of range"))?;
            Ok(Value::Int(i64::from(byte)))
        }
    }

    /// Assigns one byte by index, or replaces a slice from a buffer or iterable of byte values.
    fn py_setitem(&mut self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        defer_drop!(key, vm);
        defer_drop!(value, vm);

        let slice = match key {
            Value::Ref(id) => match vm.heap.get(*id) {
                HeapData::Slice(slice) => Some(slice.clone()),
                _ => None,
            },
            _ => None,
        };

        if let Some(slice) = slice {
            if matches!(value.py_value(vm), PyValue::Int(_) | PyValue::Bool(_) | PyValue::Str(_)) {
                return Err(ExcType::type_error(
                    "can assign only bytes, buffers, or iterables of ints in range(0, 256)",
                ));
            }

            // Collect before writing replacement bytes, handling self-assignment and iterator errors.
            let replacement = collect_bytes(value, vm)?;

            // User iteration can mutate the destination, so normalize against its final length.
            let (start, stop, step) = slice.indices(self.get(vm.heap).bytes.len())?;

            if step == 1 {
                // Contiguous slices may resize; a reversed start/stop denotes an insertion point.
                let start = usize::try_from(start).expect("normalized slice start");
                let stop = (usize::try_from(stop).expect("normalized slice stop")).max(start);
                let new_len = self.get(vm.heap).bytes.len() - (stop - start) + replacement.len();
                self.get(vm.heap).check_resize(new_len)?;
                check_repeat_size(new_len, 1, &vm.heap.tracker)?;
                self.get_mut(vm.heap).bytes.splice(start..stop, replacement);
            } else {
                // An empty replacement deletes an extended slice, unlike list assignment.
                if replacement.is_empty() {
                    // CPython checks exports even when the selected slice is empty.
                    self.get(vm.heap).check_no_exports()?;
                    let mut index = 0i64;
                    self.get_mut(vm.heap).bytes.retain(|_| {
                        let selected = if step > 0 {
                            index >= start
                                && index < stop
                                && (index - start).unsigned_abs().is_multiple_of(step.unsigned_abs())
                        } else {
                            index <= start
                                && index > stop
                                && (start - index).unsigned_abs().is_multiple_of(step.unsigned_abs())
                        };
                        index += 1;
                        !selected
                    });
                    return Ok(());
                }

                // Extended slices cannot resize: validate the replacement length before writing any bytes.
                let indices = successors(Some(start), |i| i.checked_add(step))
                    .take_while(|i| if step > 0 { *i < stop } else { *i > stop })
                    .map(|i| usize::try_from(i).expect("normalized slice index"));
                let count = indices.clone().count();
                if count != replacement.len() {
                    return Err(SimpleException::new_msg(
                        ExcType::ValueError,
                        format!(
                            "attempt to assign bytes of size {} to extended slice of size {}",
                            replacement.len(),
                            count
                        ),
                    )
                    .into());
                }

                let data = self.get_mut(vm.heap);
                for (index, byte) in indices.zip(replacement) {
                    data.as_mut_slice()[index] = byte;
                }
            }
            return Ok(());
        }

        // Both conversions may call `__index__` and mutate this buffer; read its length afterward.
        let index = key.as_index(vm, Type::ByteArray)?;
        let byte = byte_value(value, vm)?;

        let len = i64::try_from(self.get(vm.heap).bytes.len()).expect("buffer length fits i64");
        let index = if index < 0 { index + len } else { index };
        let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|i| self.get_mut(vm.heap).bytes.get_mut(i))
        else {
            return Err(SimpleException::new_msg(ExcType::IndexError, "bytearray index out of range").into());
        };

        *slot = byte;
        Ok(())
    }

    /// Extends from bytes/bytearray, preserving identity; other operands request binary fallback.
    fn py_iadd_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        // CPython holds a buffer export during extension, so nonempty self-extension cannot resize.
        if matches!(other, Value::Ref(id) if *id == self.id()) && !self.get(vm.heap).bytes.is_empty() {
            return Err(SimpleException::new_msg(
                ExcType::BufferError,
                "Existing exports of data: object cannot be re-sized",
            )
            .into());
        }

        let Some(bytes) = other.as_buffer(vm) else {
            return Ok(false);
        };
        self.get(vm.heap)
            .check_resize(self.get(vm.heap).bytes.len().saturating_add(bytes.len()))?;
        // Budget the temporary copy while the source is live; copying ends the borrow before mutation.
        vm.heap.tracker.check_allocation(bytes.len())?;
        let bytes = bytes.to_vec();
        check_repeat_size(
            self.get(vm.heap).bytes.len().saturating_add(bytes.len()),
            1,
            &vm.heap.tracker,
        )?;
        // Match the preflight instead of doubling capacity for a small extension.
        self.get_mut(vm.heap)
            .bytes
            .try_reserve_exact(bytes.len())
            .map_err(|_| ExcType::allocation_too_large())?;
        self.get_mut(vm.heap).bytes.extend(bytes);
        Ok(true)
    }

    /// Repeats for integer or `__index__` counts without replacing the receiver.
    fn py_imul_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(false);
        };
        // `__index__` can resize the receiver; budget against its length after conversion.
        self.get(vm.heap)
            .check_resize(self.get(vm.heap).bytes.len().saturating_mul(count))?;
        check_repeat_size(self.get(vm.heap).bytes.len(), count, &vm.heap.tracker)?;
        repeat_in_place(&mut self.get_mut(vm.heap).bytes, count)?;
        Ok(true)
    }

    /// Repeats into fresh mutable storage, leaving the source unchanged after count conversion.
    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(None);
        };
        check_repeat_size(self.get(vm.heap).bytes.len(), count, &vm.heap.tracker)?;
        // A new result must not alias the source, but zero repetitions need no initial copy.
        let mut data = if count == 0 {
            Vec::new()
        } else {
            self.get(vm.heap).bytes.clone()
        };
        repeat_in_place(&mut data, count)?;
        Ok(Some(ByteArray::allocate(data, vm)))
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    /// Concatenates bytes/bytearray into a fresh bytearray; other operand types return `None`.
    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(rhs) = other.as_buffer(vm) else {
            return Ok(None);
        };
        let lhs = self.get(vm.heap).as_slice();
        let len = lhs.len().saturating_add(rhs.len());
        check_repeat_size(len, 1, &vm.heap.tracker)?;
        // Reserve the complete result so a small suffix cannot double the copied prefix's capacity.
        let mut bytes = Vec::with_capacity(len);
        bytes.extend_from_slice(lhs);
        bytes.extend_from_slice(rhs);
        Ok(Some(ByteArray::allocate(bytes, vm)))
    }

    /// Handles mutation and bytearray-specific results; shared byte algorithms handle the rest.
    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &EitherStr, args: ArgValues) -> RunResult<CallResult> {
        let Some(method) = attr.static_string(vm.interns) else {
            args.drop_with(vm);
            return Err(ExcType::attribute_error(Type::ByteArray, attr.as_str(vm.interns)));
        };
        let name: &'static str = method.into();

        match method {
            StaticStrings::Clear | StaticStrings::Reverse | StaticStrings::Copy => {
                args.check_zero_args(&format!("bytearray.{name}"), vm.heap)?;
                match method {
                    StaticStrings::Clear => {
                        self.get(vm.heap).check_resize(0)?;
                        self.get_mut(vm.heap).bytes.clear();
                    }
                    StaticStrings::Reverse => self.get_mut(vm.heap).bytes.reverse(),
                    _ => return self.allocate_copy(vm).map(CallResult::Value),
                }
                return Ok(CallResult::Value(Value::None));
            }
            StaticStrings::Expandtabs => return expandtabs(self, args, vm).map(CallResult::Value),
            StaticStrings::Translate => return translate(self, args, vm).map(CallResult::Value),
            StaticStrings::Maketrans => return maketrans(args, vm).map(CallResult::Value),
            StaticStrings::Fromhex => {
                let result = super::bytes::bytes_fromhex(args, vm)?;
                return Ok(CallResult::Value(convert_result(result, vm)?));
            }
            StaticStrings::Resize => {
                let value = args.get_one_arg("bytearray.resize", vm.heap)?;
                defer_drop!(value, vm);
                // `__index__` may mutate this bytearray; finish conversion before borrowing its storage.
                let size = value.as_int(vm)?;
                if size < 0 {
                    return Err(ExcType::value_error(format!(
                        "Can only resize to positive sizes, got {size}"
                    )));
                }
                let size = usize::try_from(size).map_err(|_| ExcType::overflow_index_sized_int())?;
                self.get(vm.heap).check_resize(size)?;
                check_repeat_size(size, 1, &vm.heap.tracker)?;
                let data = self.get_mut(vm.heap);
                // Saturating subtraction keeps shrinking on the allocation-free path.
                data.bytes
                    .try_reserve_exact(size.saturating_sub(data.bytes.len()))
                    .map_err(|_| ExcType::allocation_too_large())?;
                data.bytes.resize(size, 0);
                return Ok(CallResult::Value(Value::None));
            }
            StaticStrings::Append | StaticStrings::Extend | StaticStrings::Remove => {
                let value = args.get_one_arg(&format!("bytearray.{name}"), vm.heap)?;
                defer_drop!(value, vm);
                if method == StaticStrings::Extend {
                    // Unlike construction, extend does not interpret an integer as a zero-filled size.
                    if matches!(value.py_value(vm), PyValue::Int(_) | PyValue::Bool(_)) {
                        return Err(ExcType::type_error(format!(
                            "can't extend bytearray with {}",
                            value.py_type_name(vm)
                        )));
                    }
                    // Collect first: an iterator failure must not leave a partially applied extension.
                    let bytes = collect_bytes(value, vm)?;
                    self.get(vm.heap)
                        .check_resize(self.get(vm.heap).bytes.len().saturating_add(bytes.len()))?;
                    check_repeat_size(
                        self.get(vm.heap).bytes.len().saturating_add(bytes.len()),
                        1,
                        &vm.heap.tracker,
                    )?;
                    self.get_mut(vm.heap).bytes.extend(bytes);
                } else {
                    // Byte conversion can call Python, so inspect or mutate the live buffer only afterward.
                    let byte = byte_value(value, vm)?;
                    if method == StaticStrings::Append {
                        let data = self.get(vm.heap);
                        data.check_no_exports()?;
                        vm.heap
                            .tracker
                            .check_growth(data.bytes.len(), data.bytes.capacity(), 1)?;
                        self.get_mut(vm.heap).bytes.push(byte);
                    } else {
                        let Some(index) = self.get(vm.heap).bytes.iter().position(|b| *b == byte) else {
                            return Err(
                                SimpleException::new_msg(ExcType::ValueError, "value not found in bytearray").into(),
                            );
                        };
                        self.get(vm.heap).check_no_exports()?;
                        self.get_mut(vm.heap).bytes.remove(index);
                    }
                }
                return Ok(CallResult::Value(Value::None));
            }
            StaticStrings::Pop | StaticStrings::Insert => {
                let values = args.into_pos_only(&format!("bytearray.{name}"), vm.heap)?;
                defer_drop!(values, vm);
                let (index, byte) = match (method, values.as_slice()) {
                    (StaticStrings::Pop, []) => (-1, None),
                    (StaticStrings::Pop, [index]) => (index.as_int(vm)?, None),
                    (StaticStrings::Insert, [index, value]) => (index.as_int(vm)?, Some(byte_value(value, vm)?)),
                    _ => {
                        return Err(ExcType::type_error(format!(
                            "bytearray.{name} received an invalid number of arguments"
                        )));
                    }
                };
                // Either conversion can resize the receiver; normalize indices against its current length.
                let len = i64::try_from(self.get(vm.heap).bytes.len()).expect("buffer length fits i64");
                let index = if index < 0 { index.saturating_add(len) } else { index };
                if let Some(byte) = byte {
                    // Insert clamps out-of-range indices; pop instead rejects them below.
                    let data = self.get(vm.heap);
                    data.check_no_exports()?;
                    vm.heap
                        .tracker
                        .check_growth(data.bytes.len(), data.bytes.capacity(), 1)?;
                    self.get_mut(vm.heap).bytes.insert(
                        usize::try_from(index.clamp(0, len)).expect("clamped buffer index"),
                        byte,
                    );
                    return Ok(CallResult::Value(Value::None));
                }
                if len == 0 {
                    return Err(SimpleException::new_msg(ExcType::IndexError, "pop from empty bytearray").into());
                }
                if index < 0 || index >= len {
                    return Err(SimpleException::new_msg(ExcType::IndexError, "pop index out of range").into());
                }
                self.get(vm.heap).check_no_exports()?;
                return Ok(CallResult::Value(Value::Int(i64::from(
                    self.get_mut(vm.heap)
                        .bytes
                        .remove(usize::try_from(index).expect("checked buffer index")),
                ))));
            }
            _ => {}
        }
        let search = matches!(
            method,
            StaticStrings::Find
                | StaticStrings::Rfind
                | StaticStrings::Index
                | StaticStrings::Rindex
                | StaticStrings::Count
        );
        // Search bounds may resize the receiver; the needle's `__index__` runs under an export.
        let args = if search {
            prepare_search_bounds(name, args, vm)?
        } else {
            args
        };
        let export = if search || method == StaticStrings::Join {
            export_buffer(self.id(), vm)
        } else {
            None
        };
        defer_drop!(export, vm);

        // Keep a scoped view, rather than a slice, because argument conversion can resize the buffer.
        let field = heap_read_ref_as_field!(self, ByteArray, bytes);
        let result = super::bytes::call_bytes_method_impl(&field.as_slice(), method, args, vm)?;
        Ok(CallResult::Value(convert_result(result, vm)?))
    }
}

/// Converts search bounds before exporting the buffer, preserving CPython's callback order.
fn prepare_search_bounds(method: &str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<ArgValues> {
    if matches!(args, ArgValues::One(_)) {
        return Ok(args);
    }

    let method = format!("bytes.{method}");
    let pos = args.into_pos_only(&method, vm.heap)?;
    defer_drop!(pos, vm);

    match pos.as_slice() {
        [needle, bounds @ ..] if bounds.len() <= 2 => {
            let start = bounds
                .first()
                .map(|value| super::slice::value_to_option_i64(value, vm))
                .transpose()?
                .flatten();
            let end = bounds
                .get(1)
                .map(|value| super::slice::value_to_option_i64(value, vm))
                .transpose()?
                .flatten();
            Ok(ArgValues::ArgsKargs {
                args: vec![
                    needle.clone_with_heap(vm),
                    start.map_or(Value::None, Value::Int),
                    end.map_or(Value::None, Value::Int),
                ],
                kwargs: KwargsValues::Empty,
            })
        }
        [] => Err(ExcType::type_error_at_least(&method, 1, 0)),
        _ => Err(ExcType::type_error_at_most(&method, 3, pos.len())),
    }
}

/// Rebuilds bytes and list/tuple method results with mutable bytearray leaves; other values pass through.
/// Takes ownership of the result and releases all temporary references if conversion fails.
pub(crate) fn convert_result(value: Value, vm: &mut VM<'_>) -> RunResult<Value> {
    let mut guard = DropGuard::new(value, vm);
    let (value, vm) = guard.as_parts_mut();
    let data = match value {
        Value::InternBytes(id) => {
            let bytes = vm.interns.get_bytes(*id);
            vm.heap.tracker.check_allocation(bytes.len())?;
            Some(bytes.to_vec())
        }
        Value::Ref(id) => match vm.heap.get(*id) {
            HeapData::Bytes(bytes) => {
                // The temporary bytes stay alive during this copy, so budget for both buffers.
                vm.heap.tracker.check_allocation(bytes.as_slice().len())?;
                Some(bytes.as_slice().to_vec())
            }
            _ => None,
        },
        _ => None,
    };
    if let Some(data) = data {
        let (value, vm) = guard.into_parts();
        value.drop_with(vm);
        return Ok(ByteArray::allocate(data, vm));
    }

    let sequence = match value {
        Value::Ref(id) => {
            let (tuple, items) = match vm.heap.get(*id) {
                HeapData::List(list) => (false, list.as_slice()),
                HeapData::Tuple(tuple) => (true, tuple.as_slice()),
                _ => {
                    let (value, _) = guard.into_parts();
                    return Ok(value);
                }
            };
            // Both the input snapshot and converted output hold one slot per item.
            vm.heap
                .tracker
                .check_allocation(items.len().saturating_mul(2 * VALUE_SIZE))?;
            Some((
                tuple,
                items.iter().map(|v| v.clone_with_heap(vm.heap)).collect::<Vec<_>>(),
            ))
        }
        _ => None,
    };
    let (value, vm) = guard.into_parts();
    let Some((tuple, items)) = sequence else {
        return Ok(value);
    };
    // Release the original container before allocating replacements; guard both partial and pending items.
    value.drop_with(vm);
    let iter = items.into_iter();
    defer_drop_mut!(iter, vm);
    let mut output = DropGuard::new(Vec::with_capacity(iter.len()), vm);
    for item in iter {
        let (output, vm) = output.as_parts_mut();
        output.push(convert_result(item, vm)?);
    }
    let (items, vm) = output.into_parts();
    Ok(if tuple {
        super::tuple::allocate_tuple(items.into_iter().collect(), vm.heap)
    } else {
        Value::Ref(vm.heap.allocate(HeapData::List(super::List::new(items))))
    })
}

// Limit each uninterrupted scan or fill to 64 KiB, including a single expanded tab.
const BYTE_WORK_CHUNK: usize = 64 * 1024;

#[derive(FromArgs)]
#[from_args(name = "expandtabs")]
struct ExpandtabsArgs {
    #[from_args(default = Value::Int(8))]
    tabsize: Value,
}

/// Computes the expanded size before allocating; tabs advance to tab stops and newlines reset the column.
fn expandtabs<'h>(value: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let ExpandtabsArgs { tabsize } = ExpandtabsArgs::from_args(args, vm)?;
    defer_drop!(tabsize, vm);
    let tabsize = tabsize.as_int_with_overflow(vm, ExcType::overflow_c_int)?;
    let tabsize = i32::try_from(tabsize).map_err(|_| ExcType::overflow_c_int())?;
    let tabsize = usize::try_from(tabsize.max(0)).expect("nonnegative tab size");
    let bytes = value.get(vm.heap).as_slice();
    // Saturate during sizing so enormous tab widths are rejected rather than wrapping the estimate.
    let mut size = 0usize;
    let mut column = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if index % BYTE_WORK_CHUNK == BYTE_WORK_CHUNK - 1 {
            vm.heap.tracker.check_time()?;
        }
        if *byte == b'\t' {
            let spaces = if tabsize == 0 { 0 } else { tabsize - column % tabsize };
            size = size.saturating_add(spaces);
            column = column.saturating_add(spaces);
        } else {
            size = size.saturating_add(1);
            column = if matches!(*byte, b'\n' | b'\r') {
                0
            } else {
                column.saturating_add(1)
            };
        }
    }
    check_repeat_size(size, 1, &vm.heap.tracker)?;
    let mut result = Vec::new();
    result
        .try_reserve_exact(size)
        .map_err(|_| ExcType::allocation_too_large())?;
    column = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if index % BYTE_WORK_CHUNK == BYTE_WORK_CHUNK - 1 {
            vm.heap.tracker.check_time()?;
        }
        if *byte == b'\t' {
            let spaces = if tabsize == 0 { 0 } else { tabsize - column % tabsize };
            let end = result.len() + spaces;
            // One tab can produce a huge fill even when the input has only one byte.
            while end - result.len() > BYTE_WORK_CHUNK {
                result.resize(result.len() + BYTE_WORK_CHUNK, b' ');
                vm.heap.tracker.check_time()?;
            }
            result.resize(end, b' ');
            column += spaces;
        } else {
            result.push(*byte);
            column = if matches!(*byte, b'\n' | b'\r') { 0 } else { column + 1 };
        }
    }
    Ok(ByteArray::allocate(result, vm))
}

#[derive(FromArgs)]
#[from_args(name = "translate")]
struct TranslateArgs {
    #[from_args(pos_only)]
    table: Value,
    #[from_args(default)]
    delete: Option<Value>,
}

/// Requires a bytes/bytearray buffer without accepting arbitrary iterables or conversion hooks.
fn buffer_argument<'a>(value: &Value, vm: &'a VM<'_>) -> RunResult<&'a [u8]> {
    value.as_buffer(vm).ok_or_else(|| {
        ExcType::type_error(format!(
            "a bytes-like object is required, not '{}'",
            value.py_type_name(vm)
        ))
    })
}

/// Deletes selected byte values and maps survivors through a 256-byte table; `None` keeps their values.
fn translate<'h>(value: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let TranslateArgs { table, delete } = TranslateArgs::from_args(args, vm)?;
    defer_drop!(table, vm);
    defer_drop!(delete, vm);

    let table = if matches!(table, Value::None) {
        None
    } else {
        Some(buffer_argument(table, vm)?)
    };
    if table.is_some_and(|table| table.len() != 256) {
        return Err(ExcType::value_error("translation table must be 256 characters long"));
    }

    // A lookup table avoids rescanning the delete buffer for every source byte.
    let mut deleted = [false; 256];
    if let Some(delete) = delete {
        for (index, byte) in buffer_argument(delete, vm)?.iter().enumerate() {
            deleted[usize::from(*byte)] = true;
            if index % BYTE_WORK_CHUNK == BYTE_WORK_CHUNK - 1 {
                vm.heap.tracker.check_time()?;
            }
        }
    }

    let bytes = value.get(vm.heap).as_slice();
    // The source remains live, and translation can retain every byte.
    vm.heap.tracker.check_allocation(bytes.len())?;
    let mut result = Vec::with_capacity(bytes.len());
    for chunk in bytes.chunks(BYTE_WORK_CHUNK) {
        result.extend(chunk.iter().filter_map(|byte| {
            if deleted[usize::from(*byte)] {
                None
            } else {
                Some(table.map_or(*byte, |table| table[usize::from(*byte)]))
            }
        }));
        vm.heap.tracker.check_time()?;
    }
    Ok(ByteArray::allocate(result, vm))
}

/// Builds an immutable 256-byte translation table, leaving unlisted byte values unchanged.
pub(crate) fn maketrans(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (from, to) = args.get_two_args("maketrans", vm.heap)?;
    defer_drop!(from, vm);
    defer_drop!(to, vm);
    let from = buffer_argument(from, vm)?;
    let to = buffer_argument(to, vm)?;
    if from.len() != to.len() {
        return Err(ExcType::value_error("maketrans arguments must have same length"));
    }
    let mut table: Vec<u8> = (0..=255).collect();
    // Later pairs overwrite earlier mappings for a repeated source byte, matching CPython.
    for (index, (from, to)) in from.iter().zip(to).enumerate() {
        table[usize::from(*from)] = *to;
        if index % BYTE_WORK_CHUNK == BYTE_WORK_CHUNK - 1 {
            vm.heap.tracker.check_time()?;
        }
    }
    Ok(super::bytes::allocate_bytes(table, vm.heap))
}

/// Reuses owned storage for repetition; callers must preflight the final buffer size.
fn repeat_in_place(data: &mut Vec<u8>, count: usize) -> RunResult<()> {
    if count == 0 {
        data.clear();
        return Ok(());
    }
    if data.is_empty() || count == 1 {
        return Ok(());
    }
    let target = data
        .len()
        .checked_mul(count)
        .ok_or_else(ExcType::allocation_too_large)?;
    data.try_reserve_exact(target - data.len())
        .map_err(|_| ExcType::allocation_too_large())?;
    // Copy the filled prefix each round, capping the final copy at the remaining length.
    while data.len() < target {
        let available = data.len().min(target - data.len());
        data.extend_from_within(..available);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ByteArray;

    #[test]
    fn exports_do_not_change_the_dump_format() {
        let value = ByteArray {
            bytes: b"abc".to_vec(),
            exports: 2,
        };
        let bytes = minicbor_serde::to_vec(&value).unwrap();
        assert_eq!(bytes, b"\x43abc");

        let restored: ByteArray = minicbor_serde::from_slice(&bytes).unwrap();
        assert_eq!(restored.as_slice(), b"abc");
        restored.check_resize(4).unwrap();
    }
}
