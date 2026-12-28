//! Mutable byte storage and scoped access to its contiguous buffer.

use std::fmt::Write;

use monty_macros::pyattrs;

use crate::{
    args::{ArgValues, FromArgs, StrArg},
    bytecode::{CallResult, VM},
    comparison::{RichCompareOp, compare_bytes},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult, SimpleException},
    heap::{
        DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReadMut, HeapReadOutput,
        heap_read_ref_as_field,
    },
    intern::StaticStrings,
    percent_format::percent_format_bytes,
    py_attrs::PyAttrs,
    py_value::PyValue,
    resource_checks::repeated_len,
    types::{
        BytesIterator, LazyHeapSet, MemoryView, PyTrait, Slice, Type, TypeRef,
        bytes::{
            ByteSequence, byte_value, bytes_fromhex, bytes_maketrans, bytes_repr_fmt, collect_iterator, copy_buffer,
            encode_text, fill_repeated, try_bytes_from_size,
        },
        instance::class_defines,
        slice::slice_len,
    },
    value::{Value, eq_bytes},
};

/// A bytearray owns its buffer; heap capabilities keep scoped borrows valid across aliases.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(from = "DumpedByteArray")]
pub(crate) struct ByteArray {
    #[serde(rename = "B", with = "serde_bytes")]
    bytes: Vec<u8>,
    // Exports last only for synchronous native calls and never survive a snapshot.
    #[serde(skip)]
    exports: usize,
    /// Live memoryviews pin the buffer across snapshots.
    #[serde(rename = "E", default, skip_serializing_if = "num_traits::Zero::is_zero")]
    view_exports: usize,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum DumpedByteArray {
    Fields {
        #[serde(rename = "B", with = "serde_bytes")]
        bytes: Vec<u8>,
        #[serde(rename = "E", default)]
        exports: usize,
    },
    ViewsTuple(#[serde(with = "serde_bytes")] Vec<u8>, usize),
    Legacy(#[serde(with = "serde_bytes")] Vec<u8>),
}

impl From<DumpedByteArray> for ByteArray {
    fn from(value: DumpedByteArray) -> Self {
        match value {
            DumpedByteArray::Fields { bytes, exports } | DumpedByteArray::ViewsTuple(bytes, exports) => Self {
                bytes,
                exports: 0,
                view_exports: exports,
            },
            DumpedByteArray::Legacy(bytes) => Self::new(bytes),
        }
    }
}

impl ByteArray {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            ..Self::default()
        }
    }

    pub(crate) fn add_export(&mut self) {
        self.view_exports += 1;
    }

    pub(crate) fn remove_export(&mut self) {
        self.view_exports -= 1;
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// A mutable slice permits writes but cannot resize the buffer during a borrow.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Transfers an already-budgeted buffer into the heap without copying its contents.
    pub(crate) fn allocate(bytes: Vec<u8>, heap: &Heap) -> Value {
        Value::Ref(heap.allocate(HeapData::ByteArray(Self::new(bytes))))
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
            let data = encode_text(text, encoding, errors.as_ref(), vm)?;
            return Ok(Self::allocate(data, vm.heap));
        }

        if source_str.is_some() {
            return Err(ExcType::type_error_string_without_encoding());
        }
        if errors.is_some() {
            return Err(ExcType::type_error_errors_without_string());
        }

        // Prefer `__index__` over iteration when the source implements both protocols.
        let data = match source {
            None => Vec::new(),
            Some(value) => match try_bytes_from_size(value, vm)? {
                Some(bytes) => bytes,
                None if value.py_is_iterable(vm) => collect_bytes(value, vm)?,
                None => {
                    return Err(ExcType::type_error(format!(
                        "cannot convert '{}' object to bytearray",
                        value.py_type_name(vm)
                    )));
                }
            },
        };

        Ok(Self::allocate(data, vm.heap))
    }

    fn check_resize(&self, new_len: usize) -> RunResult<()> {
        if new_len != self.bytes.len() {
            self.check_no_exports()?;
        }
        Ok(())
    }

    fn check_no_exports(&self) -> RunResult<()> {
        if self.exports != 0 || self.view_exports != 0 {
            return Err(ExcType::buffer_error_resize());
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
    if let Some(view) = value.get_as::<MemoryView>(vm.heap) {
        return view.to_vec(vm);
    }
    if let Some(bytes) = value.as_buffer(vm) {
        return copy_buffer(bytes, vm.heap);
    }
    let iterator = value.py_iter(vm)?.require_synchronous(vm)?;
    collect_iterator(iterator, vm, byte_value)
}

impl HeapItem for ByteArray {
    fn py_dec_ref_ids(&mut self, _: &mut Vec<HeapId>) {}
}

/// Keeps nested native exports active until each call returns or raises.
pub(crate) enum BufferExport<'h> {
    ByteArray(HeapObjectRead<'h, ByteArray>),
    View(HeapObjectRead<'h, MemoryView>),
}

impl<'h> DropWithContext<VM<'h>> for BufferExport<'h> {
    fn drop_with(self, vm: &mut VM<'h>) {
        match self {
            Self::ByteArray(buffer) => buffer.get_mut(vm.heap).exports -= 1,
            Self::View(view) => view.get_mut(vm.heap).exports -= 1,
        }
    }
}

impl Value {
    /// Validate the buffer before a callback and prevent mutable storage from resizing until the guard drops.
    pub(crate) fn export_buffer<'h>(&self, vm: &mut VM<'h>) -> RunResult<Option<BufferExport<'h>>> {
        self.try_as_buffer(vm)?;
        Ok(self.ref_id().and_then(|id| export_buffer(id, vm)))
    }
}

/// Prevent resizing a bytearray or releasing the specific view borrowed by a native call.
pub(crate) fn export_buffer<'h>(id: HeapId, vm: &mut VM<'h>) -> Option<BufferExport<'h>> {
    match vm.heap.read(id) {
        HeapReadOutput::ByteArray(buffer) => {
            buffer.get_mut(vm.heap).exports += 1;
            Some(BufferExport::ByteArray(buffer))
        }
        HeapReadOutput::MemoryView(view) => {
            view.get_mut(vm.heap).exports += 1;
            Some(BufferExport::View(view))
        }
        _ => None,
    }
}

impl<'h> HeapObjectRead<'h, ByteArray> {
    /// Copies storage so mutations to the new bytearray cannot affect the source.
    pub(crate) fn allocate_copy(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = copy_buffer(self.get(vm.heap).as_slice(), vm.heap)?;
        Ok(ByteArray::allocate(bytes, vm.heap))
    }
}

impl<'h> HeapReadMut<'h, ByteArray> {
    /// Collect the replacement before normalizing bounds. Iteration can resize the destination.
    fn setitem_slice(&self, slice: &Slice, value: &Value, vm: &mut VM<'h>) -> RunResult<()> {
        if slice.step == Some(0) {
            return Err(ExcType::value_error_slice_step_zero());
        }
        // Slice assignment rejects indexable objects without invoking either protocol.
        let invalid = match value.py_value(vm) {
            PyValue::Int(_) | PyValue::Bool(_) | PyValue::Str(_) => true,
            PyValue::Instance(obj) => class_defines(obj.get(vm.heap).class(), "__index__", vm),
            _ => false,
        };
        if invalid {
            return Err(ExcType::type_error(
                "can assign only bytes, buffers, or iterables of ints in range(0, 256)",
            ));
        }

        // Collect before writing replacement bytes, handling self-assignment and iterator errors.
        let replacement = collect_bytes(value, vm)?;

        let len = self.get(vm.heap).bytes.len();
        let (start, stop, step) = slice.indices(len)?;
        let count = slice_len(start, stop, step);
        if step == 1 {
            let start = usize::try_from(start).expect("normalized slice start");
            self.prepare_resize(len - count + replacement.len(), vm)?;
            self.get_mut(vm.heap).bytes.splice(start..start + count, replacement);
        } else if replacement.is_empty() {
            // An empty replacement deletes an extended slice, even though list assignment rejects it.
            // CPython checks exports even for an empty selection.
            self.get(vm.heap).check_no_exports()?;
            let mut index = 0i64;
            self.get_mut(vm.heap).bytes.retain(|_| {
                let in_range = if step > 0 {
                    start <= index && index < stop
                } else {
                    stop < index && index <= start
                };
                let selected = in_range && index.abs_diff(start).is_multiple_of(step.unsigned_abs());
                index += 1;
                !selected
            });
        } else if replacement.len() != count {
            return Err(ExcType::value_error(format!(
                "attempt to assign bytes of size {} to extended slice of size {count}",
                replacement.len()
            )));
        } else {
            let data = self.get_mut(vm.heap).as_mut_slice();
            let mut index = start;
            for byte in replacement {
                data[usize::try_from(index).expect("normalized slice index")] = byte;
                index = index.saturating_add(step);
            }
        }
        Ok(())
    }

    /// Reserve only when growth exceeds capacity; in-place writes and shrinking allocate nothing.
    fn prepare_resize(&self, new_len: usize, vm: &mut VM<'h>) -> RunResult<()> {
        let data = self.get(vm.heap);
        data.check_resize(new_len)?;
        if new_len > data.bytes.capacity() {
            vm.heap.tracker().check_allocation(new_len - data.bytes.capacity())?;
            let additional = new_len - data.bytes.len();
            self.get_mut(vm.heap)
                .bytes
                .try_reserve_exact(additional)
                .map_err(|_| ExcType::allocation_too_large())?;
        }
        Ok(())
    }
}

impl<'h> ByteSequence<'h> for HeapObjectRead<'h, ByteArray> {
    const TYPE: Type = Type::ByteArray;

    fn as_bytes<'a>(&'a self, vm: &'a VM<'h>) -> &'a [u8] {
        self.get(vm.heap).as_slice()
    }

    fn allocate_result(bytes: Vec<u8>, heap: &Heap) -> Value {
        ByteArray::allocate(bytes, heap)
    }

    fn export(&self, vm: &mut VM<'h>) -> Option<BufferExport<'h>> {
        export_buffer(self.id(), vm)
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, ByteArray> {
    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::ByteArray.into()
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        i64::try_from(self.get(vm.heap).bytes.len())
            .map(|length| Some(CallResult::Value(Value::Int(length))))
            .map_err(|_| ExcType::overflow_c_ssize_t())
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

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        Ok(compare_bytes(self.get(vm.heap).as_slice(), other, op, vm))
    }

    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let export = self.export(vm);
        defer_drop!(export, vm);
        let field = heap_read_ref_as_field!(self, ByteArray, bytes);
        percent_format_bytes(&field.as_slice(), other, vm).map(|bytes| Some(ByteArray::allocate(bytes, vm.heap)))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        f.write_str("bytearray(")?;
        bytes_repr_fmt(self.get(vm.heap).as_slice(), f)?;
        Ok(f.write_char(')')?)
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.contains(item, vm).map(Some)
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        self.getitem(key, vm)
    }

    /// Assigns one byte by index, or replaces a slice from a buffer or iterable of byte values.
    fn py_setitem(&mut self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        defer_drop!(key, vm);
        defer_drop!(value, vm);

        if let Some(slice) = key.get_as::<Slice>(vm.heap).cloned() {
            return self.setitem_slice(&slice, value, vm);
        }

        // Both conversions may call `__index__` and mutate this buffer; read its length afterward.
        let index = key.as_index(vm, Type::ByteArray)?;
        let byte = byte_value(value, vm)?;

        let (index, _) = self.normalize_index(index, vm);
        let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|i| self.get_mut(vm.heap).bytes.get_mut(i))
        else {
            return Err(ExcType::index_error_bytearray_out_of_range());
        };

        *slot = byte;
        Ok(())
    }

    /// Extends from bytes/bytearray, preserving identity; reflected addition has already been tried.
    fn py_iadd_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        // CPython holds a buffer export during extension, so nonempty self-extension cannot resize.
        if matches!(other, Value::Ref(id) if *id == self.id()) && !self.get(vm.heap).bytes.is_empty() {
            return Err(ExcType::buffer_error_resize());
        }

        let Some(bytes) = other.contiguous_buffer(vm)? else {
            // Binary fallback would run a declining __radd__ twice.
            return Err(ExcType::type_error(format!(
                "can't concat {} to bytearray",
                other.py_type_name(vm)
            )));
        };
        self.get(vm.heap)
            .check_resize(self.get(vm.heap).bytes.len().saturating_add(bytes.len()))?;
        // Budget the temporary copy while the source is live; copying ends the borrow before mutation.
        let bytes = copy_buffer(bytes, vm.heap)?;
        self.prepare_resize(self.get(vm.heap).bytes.len().saturating_add(bytes.len()), vm)?;
        self.get_mut(vm.heap).bytes.extend(bytes);
        Ok(true)
    }

    /// Repeats for integer or `__index__` counts without replacing the receiver.
    fn py_imul_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(false);
        };
        // `__index__` can resize the receiver; use its length after conversion.
        let total = repeated_len(self.get(vm.heap).bytes.len(), count, 1)?;
        self.prepare_resize(total, vm)?;
        fill_repeated(&mut self.get_mut(vm.heap).bytes, total);
        Ok(true)
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.repeat(other, vm)
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.add(other, vm)
    }
}

impl<'h> HeapObjectRead<'h, ByteArray> {
    fn clear(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.clear", vm.heap)?;
        self.get(vm.heap).check_resize(0)?;
        self.get_mut(vm.heap).bytes = Vec::new();
        Ok(Value::None)
    }

    fn reverse(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.reverse", vm.heap)?;
        self.get_mut(vm.heap).bytes.reverse();
        Ok(Value::None)
    }

    fn copy(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.copy", vm.heap)?;
        self.allocate_copy(vm)
    }

    fn resize(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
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
        self.prepare_resize(size, vm)?;
        self.get_mut(vm.heap).bytes.resize(size, 0);
        Ok(Value::None)
    }

    fn extend(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("bytearray.extend", vm.heap)?;
        defer_drop!(value, vm);
        if let PyValue::Str(text) = value.py_value(vm) {
            if text.as_str(vm).is_empty() {
                return Ok(Value::None);
            }
            return Err(ExcType::type_error("expected iterable of integers; got: 'str'"));
        }
        if !value.py_is_iterable(vm) {
            return Err(ExcType::type_error(format!(
                "can't extend bytearray with {}",
                value.py_type_name(vm)
            )));
        }
        // Collect first: an iterator failure must not leave a partially applied extension.
        let bytes = collect_bytes(value, vm)?;
        self.prepare_resize(self.get(vm.heap).bytes.len().saturating_add(bytes.len()), vm)?;
        self.get_mut(vm.heap).bytes.extend(bytes);
        Ok(Value::None)
    }

    fn append(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("bytearray.append", vm.heap)?;
        defer_drop!(value, vm);
        let byte = byte_value(value, vm)?;
        let data = self.get(vm.heap);
        data.check_no_exports()?;
        vm.heap
            .tracker()
            .check_growth(data.bytes.len(), data.bytes.capacity(), 1)?;
        self.get_mut(vm.heap).bytes.push(byte);
        Ok(Value::None)
    }

    fn remove(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("bytearray.remove", vm.heap)?;
        defer_drop!(value, vm);
        let byte = byte_value(value, vm)?;
        let Some(index) = self.get(vm.heap).bytes.iter().position(|b| *b == byte) else {
            return Err(SimpleException::new_msg(ExcType::ValueError, "value not found in bytearray").into());
        };
        self.get(vm.heap).check_no_exports()?;
        self.get_mut(vm.heap).bytes.remove(index);
        Ok(Value::None)
    }

    fn insert(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let values = args.into_pos_only("bytearray.insert", vm.heap)?;
        defer_drop!(values, vm);
        let [index, value] = values.as_slice() else {
            return Err(ExcType::type_error_arg_count("insert", 2, values.len()));
        };
        let index = index.as_int(vm)?;
        let byte = byte_value(value, vm)?;
        let (index, len) = self.normalize_index(index, vm);
        // Insert clamps out-of-range indices; pop rejects them.
        let data = self.get(vm.heap);
        data.check_no_exports()?;
        vm.heap
            .tracker()
            .check_growth(data.bytes.len(), data.bytes.capacity(), 1)?;
        self.get_mut(vm.heap).bytes.insert(
            usize::try_from(index.clamp(0, len)).expect("clamped buffer index"),
            byte,
        );
        Ok(Value::None)
    }

    fn pop(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let values = args.into_pos_only("bytearray.pop", vm.heap)?;
        defer_drop!(values, vm);
        let index = match values.as_slice() {
            [] => -1,
            [index] => index.as_int(vm)?,
            _ => {
                return Err(ExcType::type_error_at_most("pop", 1, values.len()));
            }
        };
        let (index, len) = self.normalize_index(index, vm);
        if len == 0 {
            return Err(SimpleException::new_msg(ExcType::IndexError, "pop from empty bytearray").into());
        }
        if index < 0 || index >= len {
            return Err(SimpleException::new_msg(ExcType::IndexError, "pop index out of range").into());
        }
        self.get(vm.heap).check_no_exports()?;
        Ok(Value::Int(i64::from(
            self.get_mut(vm.heap)
                .bytes
                .remove(usize::try_from(index).expect("checked buffer index")),
        )))
    }

    /// Normalize after argument conversion because __index__ can resize the receiver.
    fn normalize_index(&self, index: i64, vm: &VM<'h>) -> (i64, i64) {
        let len = i64::try_from(self.get(vm.heap).bytes.len()).expect("buffer length fits i64");
        (if index < 0 { index.saturating_add(len) } else { index }, len)
    }
}

#[cfg(test)]
mod tests {
    use super::ByteArray;

    #[test]
    fn load_bytearray_dump_formats() {
        // Bytearray-only dumps used a byte string, then a map. Early views used a tuple.
        for (wire, exports) in [
            (b"\x41x".as_slice(), 0),
            (b"\xa1\x61B\x41x", 0),
            (b"\x82\x41x\x02", 2),
            (b"\xa2\x61B\x41x\x61E\x02", 2),
        ] {
            let restored: ByteArray = minicbor_serde::from_slice(wire).unwrap();
            assert_eq!(restored.bytes, b"x");
            assert_eq!(restored.view_exports, exports);
            let expected = if exports == 0 {
                b"\xa1\x61B\x41x".as_slice()
            } else {
                b"\xa2\x61B\x41x\x61E\x02"
            };
            assert_eq!(minicbor_serde::to_vec(&restored).unwrap(), expected);
        }
    }

    #[test]
    fn dumps_use_named_fields_and_omit_transient_exports() {
        let value = ByteArray {
            bytes: b"abc".to_vec(),
            exports: 2,
            view_exports: 0,
        };
        let bytes = minicbor_serde::to_vec(&value).unwrap();
        assert_eq!(bytes, b"\xa1\x61B\x43abc");

        let restored: ByteArray = minicbor_serde::from_slice(&bytes).unwrap();
        assert_eq!(restored.as_slice(), b"abc");
        restored.check_resize(4).unwrap();
    }
}

#[pyattrs(pytrait_adapters(__iter__))]
impl<'h> PyAttrs<'h> for ByteArray {
    type Receiver = HeapObjectRead<'h, ByteArray>;

    #[pymethod(Decode)]
    fn decode<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.decode(args, vm)
    }

    #[pymethod(Lower)]
    fn lower<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.lower", vm.heap)?;
        this.lower(vm)
    }

    #[pymethod(Upper)]
    fn upper<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.upper", vm.heap)?;
        this.upper(vm)
    }

    #[pymethod(Capitalize)]
    fn capitalize<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.capitalize", vm.heap)?;
        this.capitalize(vm)
    }

    #[pymethod(Title)]
    fn title<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.title", vm.heap)?;
        this.title(vm)
    }

    #[pymethod(Swapcase)]
    fn swapcase<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.swapcase", vm.heap)?;
        this.swapcase(vm)
    }

    #[pymethod(Isalpha)]
    fn isalpha<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.isalpha", vm.heap)?;
        this.isalpha(vm)
    }

    #[pymethod(Isdigit)]
    fn isdigit<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.isdigit", vm.heap)?;
        this.isdigit(vm)
    }

    #[pymethod(Isalnum)]
    fn isalnum<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.isalnum", vm.heap)?;
        this.isalnum(vm)
    }

    #[pymethod(Isspace)]
    fn isspace<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.isspace", vm.heap)?;
        this.isspace(vm)
    }

    #[pymethod(Islower)]
    fn islower<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.islower", vm.heap)?;
        this.islower(vm)
    }

    #[pymethod(Isupper)]
    fn isupper<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.isupper", vm.heap)?;
        this.isupper(vm)
    }

    #[pymethod(Isascii)]
    fn isascii<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.isascii", vm.heap)?;
        this.isascii(vm)
    }

    #[pymethod(Istitle)]
    fn istitle<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("bytearray.istitle", vm.heap)?;
        this.istitle(vm)
    }

    #[pymethod(Count)]
    fn count<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.count(args, vm)
    }

    #[pymethod(Find)]
    fn find<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.find(args, vm)
    }

    #[pymethod(Rfind)]
    fn rfind<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rfind(args, vm)
    }

    #[pymethod(Index)]
    fn index<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.index(args, vm)
    }

    #[pymethod(Rindex)]
    fn rindex<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rindex(args, vm)
    }

    #[pymethod(Startswith)]
    fn startswith<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.startswith(args, vm)
    }

    #[pymethod(Endswith)]
    fn endswith<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.endswith(args, vm)
    }

    #[pymethod(Strip)]
    fn strip<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.strip(args, vm)
    }

    #[pymethod(Lstrip)]
    fn lstrip<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.lstrip(args, vm)
    }

    #[pymethod(Rstrip)]
    fn rstrip<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rstrip(args, vm)
    }

    #[pymethod(Removeprefix)]
    fn removeprefix<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.removeprefix(args, vm)
    }

    #[pymethod(Removesuffix)]
    fn removesuffix<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.removesuffix(args, vm)
    }

    #[pymethod(Split)]
    fn split<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.split(args, vm)
    }

    #[pymethod(Rsplit)]
    fn rsplit<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rsplit(args, vm)
    }

    #[pymethod(Splitlines)]
    fn splitlines<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.splitlines(args, vm)
    }

    #[pymethod(Partition)]
    fn partition<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.partition(args, vm)
    }

    #[pymethod(Rpartition)]
    fn rpartition<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rpartition(args, vm)
    }

    #[pymethod(Replace)]
    fn replace<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.replace(args, vm)
    }

    #[pymethod(Center)]
    fn center<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.center(args, vm)
    }

    #[pymethod(Ljust)]
    fn ljust<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.ljust(args, vm)
    }

    #[pymethod(Rjust)]
    fn rjust<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.rjust(args, vm)
    }

    #[pymethod(Zfill)]
    fn zfill<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.zfill(args, vm)
    }

    #[pymethod(Expandtabs)]
    fn expandtabs<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.expandtabs(args, vm)
    }

    #[pymethod(Join)]
    fn join<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.join(args, vm)
    }

    #[pymethod(Hex)]
    fn hex<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.hex(args, vm)
    }

    #[pymethod(Translate)]
    fn translate<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.translate(args, vm)
    }

    #[pymethod(Append)]
    fn append<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.append(args, vm)
    }

    #[pymethod(Clear)]
    fn clear<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.clear(args, vm)
    }

    #[pymethod(Copy)]
    fn copy<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.copy(args, vm)
    }

    #[pymethod(Extend)]
    fn extend<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.extend(args, vm)
    }

    #[pymethod(Insert)]
    fn insert<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.insert(args, vm)
    }

    #[pymethod(Pop)]
    fn pop<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.pop(args, vm)
    }

    #[pymethod(Remove)]
    fn remove<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.remove(args, vm)
    }

    #[pymethod(Resize)]
    fn resize<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.resize(args, vm)
    }

    #[pymethod(Reverse)]
    fn reverse<'h>(this: &HeapObjectRead<'h, ByteArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.reverse(args, vm)
    }

    #[pystaticmethod(Maketrans)]
    fn maketrans(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        bytes_maketrans("bytearray.maketrans", args, vm)
    }

    #[pyclassmethod(Fromhex)]
    fn fromhex(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        bytes_fromhex("bytearray.fromhex", args, vm).map(|bytes| CallResult::Value(ByteArray::allocate(bytes, vm.heap)))
    }
}
