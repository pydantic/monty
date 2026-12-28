//! Shared, scoped views of byte buffers. Views retain owners rather than storage pointers.

use std::{fmt::Write, mem};

use monty_macros::pyattrs;
use monty_types::ResourceTracker;

mod format;
mod layout;
use format::BufferFormat;

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    hash::{HashValue, hash_python_bytes},
    heap::{DropGuard, DropWithContext, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReader},
    py_attrs::PyAttrs,
    py_value::PyValue,
    resource_checks::check_repeat_size,
    types::{PyTrait, Type, TypeRef, instance::class_defines, str::PyStr},
    value::{VALUE_SIZE, Value},
};

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct MemoryView {
    owner: Value,
    /// Native calls borrow this view only until their synchronous callbacks return.
    #[serde(skip)]
    pub(super) exports: usize,
    start: i64,
    step: i64,
    len: usize,
    readonly: bool,
    format: BufferFormat,
    native_prefix: bool,
    #[serde(default)]
    cached_hash: Option<HashValue>,
}

impl MemoryView {
    pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let InitArgs { object: owner } = InitArgs::from_args(args, vm)?;
        defer_drop!(owner, vm);
        let view = if let Value::Ref(id) = owner
            && let HeapData::MemoryView(view) = vm.heap.get(*id)
        {
            view.check_live()?;
            Self {
                owner: view.owner.clone_with_heap(vm.heap),
                start: view.start,
                step: view.step,
                len: view.len,
                readonly: view.readonly,
                format: view.format,
                native_prefix: view.native_prefix,
                exports: 0,
                cached_hash: None,
            }
        } else {
            let bytes = owner.as_buffer(vm).ok_or_else(|| {
                ExcType::type_error(format!(
                    "memoryview: a bytes-like object is required, not '{}'",
                    owner.py_type_name(vm)
                ))
            })?;
            let len = bytes.len();
            let readonly = !matches!(owner, Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::ByteArray(_)));
            Self {
                owner: owner.clone_with_heap(vm.heap),
                start: 0,
                step: 1,
                len,
                readonly,
                format: BufferFormat::BYTE,
                native_prefix: false,
                exports: 0,
                cached_hash: None,
            }
        };
        Ok(Self::allocate(view, vm))
    }

    fn allocate(view: Self, vm: &mut VM<'_>) -> Value {
        if let Value::Ref(id) = &view.owner
            && let Some(owner) = vm.heap.read_as::<super::ByteArray>(*id)
        {
            owner.get_mut(vm.heap).add_export();
        }
        Value::Ref(vm.heap.allocate(HeapData::MemoryView(Box::new(view))))
    }

    fn is_released(&self) -> bool {
        matches!(self.owner, Value::None)
    }

    pub(crate) fn check_live(&self) -> Result<(), SimpleException> {
        if self.is_released() {
            Err(SimpleException::new_msg(
                ExcType::ValueError,
                "operation forbidden on released memoryview object",
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn owner_id(&self) -> Option<HeapId> {
        if let Value::Ref(id) = self.owner {
            Some(id)
        } else {
            None
        }
    }

    // Called before the owned reference is decremented, including implicit heap cleanup.
    pub(crate) fn remove_export(&self, heap: &mut HeapReader<'_>) {
        if let Some(owner) = self.owner.read_as::<super::ByteArray>(heap) {
            owner.get_mut(heap).remove_export();
        }
    }
}

impl HeapItem for MemoryView {
    fn py_dec_ref_ids(&mut self, ids: &mut Vec<HeapId>) {
        self.owner.py_dec_ref_ids(ids);
    }
}

impl<'h> HeapObjectRead<'h, MemoryView> {
    fn release(&self, vm: &mut VM<'h>) -> RunResult<()> {
        let exports = self.get(vm.heap).exports;
        if exports != 0 {
            let suffix = if exports == 1 { "" } else { "s" };
            return Err(SimpleException::new_msg(
                ExcType::BufferError,
                format!("memoryview has {exports} exported buffer{suffix}"),
            )
            .into());
        }
        if let Some(id) = self.get(vm.heap).owner_id()
            && let Some(owner) = vm.heap.read_as::<super::ByteArray>(id)
        {
            owner.get_mut(vm.heap).remove_export();
        }
        let owner = mem::replace(&mut self.get_mut(vm.heap).owner, Value::None);
        owner.drop_with(vm);
        Ok(())
    }

    fn subview(&self, start: i64, step: i64, len: usize, readonly: bool, vm: &mut VM<'h>) -> Value {
        let data = self.get(vm.heap);
        let view = MemoryView {
            owner: data.owner.clone_with_heap(vm.heap),
            start,
            step,
            len,
            readonly,
            format: data.format,
            native_prefix: data.native_prefix,
            exports: 0,
            cached_hash: None,
        };
        MemoryView::allocate(view, vm)
    }
    fn scalar_index(&self, key: &Value, assignment: bool, vm: &mut VM<'h>) -> RunResult<usize> {
        let tuple = if let Value::Ref(id) = key
            && let HeapData::Tuple(tuple) = vm.heap.get(*id)
        {
            if tuple.as_slice().len() > 64 {
                check_repeat_size(tuple.as_slice().len(), VALUE_SIZE + 8, vm.heap.tracker())?;
            }
            Some(
                tuple
                    .as_slice()
                    .iter()
                    .map(|value| value.clone_with_heap(vm.heap))
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        defer_drop!(tuple, vm);
        if let Some(values) = tuple {
            let slice_count = values
                .iter()
                .filter(|value| matches!(value, Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::Slice(_))))
                .count();
            if slice_count != 0 {
                if slice_count != values.len() {
                    return Err(invalid_key());
                }
                return Err(not_implemented(if assignment {
                    "memoryview slice assignments are currently restricted to ndim = 1"
                } else {
                    "multi-dimensional slicing is not implemented"
                }));
            }
            // Validate key kinds and tuple length before invoking any index callbacks.
            if !values.iter().all(|value| is_index_key(value, vm)) {
                return Err(invalid_key());
            }
            if values.len() != 1 {
                if values.is_empty() {
                    return Err(not_implemented("sub-views are not implemented"));
                }
                return Err(ExcType::type_error(format!(
                    "cannot index 1-dimension view with {}-element tuple",
                    values.len()
                )));
            }
            let coordinate = coerce_index(&values[0], vm)?;
            let index = normalize_index(coordinate, self.get(vm.heap).len, 0)?;
            self.get(vm.heap).check_live()?;
            return Ok(index);
        }
        let index = coerce_index(key, vm)?;
        if assignment {
            let index = normalize_index(index, self.get(vm.heap).len, 0)?;
            self.get(vm.heap).check_live()?;
            return Ok(index);
        }
        self.get(vm.heap).check_live()?;
        normalize_index(index, self.get(vm.heap).len, 0)
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, MemoryView> {
    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::MemoryView.into()
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let len = self.get(vm.heap).checked_len()?;
        Ok(Some(CallResult::Value(Value::Int(
            i64::try_from(len).expect("view length"),
        ))))
    }
    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut super::LazyHeapSet) -> RunResult<()> {
        f.write_str(if self.get(vm.heap).is_released() {
            "<released memory at 0x0>"
        } else {
            "<memory at 0x0>"
        })?;
        Ok(())
    }
    fn py_is_context_manager(&self, _: &VM<'h>) -> bool {
        true
    }
    fn py_enter(&mut self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        self.get(vm.heap).check_live()?;
        vm.heap.inc_ref(self.id());
        Ok(CallResult::Value(Value::Ref(self.id())))
    }
    fn py_exit(&mut self, vm: &mut VM<'h>, _: Option<HeapId>) -> RunResult<CallResult> {
        self.release(vm)?;
        Ok(CallResult::Value(Value::None))
    }
    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let data = self.get(vm.heap);
        if let Some(hash) = data.cached_hash {
            return Ok(Some(hash));
        }
        data.check_live()?;
        if !data.readonly {
            return Err(ExcType::value_error("cannot hash writable memoryview object"));
        }
        if let Value::Ref(id) = data.owner
            && matches!(vm.heap.get(id), HeapData::ByteArray(_))
        {
            return Err(ExcType::type_error("unhashable type: 'bytearray'"));
        }
        let hash = if data.is_contiguous() {
            hash_python_bytes(data.contiguous(vm)?)
        } else {
            hash_python_bytes(&data.to_vec(vm)?)
        };
        self.get_mut(vm.heap).cached_hash = Some(hash);
        Ok(Some(hash))
    }
    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        if self.get(vm.heap).is_released() {
            return Ok(Some(matches!(other, Value::Ref(id) if *id == self.id())));
        }
        if let Value::Ref(id) = other
            && let Some(other) = vm.heap.read_as::<MemoryView>(*id)
        {
            if other.get(vm.heap).is_released() {
                return Ok(Some(false));
            }
            if self.get(vm.heap).len != other.get(vm.heap).len {
                return Ok(Some(false));
            }
            for i in 0..self.get(vm.heap).len {
                let a = self.get(vm.heap).item(i, vm);
                defer_drop!(a, vm);
                let b = other.get(vm.heap).item(i, vm);
                defer_drop!(b, vm);
                if !a.py_eq_operator(b, vm)? {
                    return Ok(Some(false));
                }
                vm.heap.tracker().check_time_every(i)?;
            }
            return Ok(Some(true));
        }
        let Some(bytes) = other.as_buffer(vm) else {
            return Ok(None);
        };
        if self.get(vm.heap).len != bytes.len() {
            return Ok(Some(false));
        }
        for i in 0..self.get(vm.heap).len {
            let byte = Value::Int(i64::from(other.as_buffer(vm).expect("buffer")[i]));
            let item = self.get(vm.heap).item(i, vm);
            defer_drop!(item, vm);
            if !item.py_eq_operator(&byte, vm)? {
                return Ok(Some(false));
            }
            vm.heap.tracker().check_time_every(i)?;
        }
        Ok(Some(true))
    }
    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let data = self.get(vm.heap);
        data.check_live()?;
        let value = match attr.as_str(vm) {
            "obj" => data.owner.clone_with_heap(vm.heap),
            "nbytes" => Value::Int(i64::try_from(data.len).expect("view size")),
            "readonly" => Value::Bool(data.readonly),
            "itemsize" | "ndim" => Value::Int(1),
            "format" => Value::from_str(data.format.to_string(), vm.heap),
            "shape" => super::Tuple::allocate(
                vec![Value::Int(i64::try_from(data.len).expect("view length"))].into(),
                vm.heap,
            ),
            "strides" => super::Tuple::allocate(vec![Value::Int(data.step)].into(), vm.heap),
            "suboffsets" => super::Tuple::allocate(vec![].into(), vm.heap),
            "c_contiguous" | "f_contiguous" | "contiguous" => Value::Bool(data.is_contiguous()),
            _ => return Ok(None),
        };
        Ok(Some(CallResult::Value(value)))
    }
    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        self.get(vm.heap).check_live()?;
        if let Value::Ref(id) = key
            && let HeapData::Slice(slice) = vm.heap.get(*id)
        {
            let (start, stop, step) = slice.indices(self.get(vm.heap).checked_len()?)?;
            // PySlice_Unpack reserves SSIZE_MIN, so native buffer slicing clamps it to -SSIZE_MAX.
            let step = step.max(-i64::MAX);
            let axis_len = slice_length(start, stop, step);
            let data = self.get(vm.heap);
            let offset = if axis_len == 0 {
                0
            } else {
                start
                    .checked_mul(data.step)
                    .and_then(|offset| data.start.checked_add(offset))
                    .ok_or_else(ExcType::overflow_index_sized_int)?
            };
            let stride = if axis_len <= 1 {
                data.step.wrapping_mul(step)
            } else {
                data.step
                    .checked_mul(step)
                    .ok_or_else(ExcType::overflow_index_sized_int)?
            };
            return Ok(self.subview(offset, stride, axis_len, data.readonly, vm));
        }
        let index = self.scalar_index(key, false, vm)?;
        Ok(self.get(vm.heap).item(index, vm))
    }

    fn py_setitem(&mut self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        defer_drop!(key, vm);
        defer_drop!(value, vm);
        self.get(vm.heap).check_live()?;
        if self.get(vm.heap).readonly {
            return Err(ExcType::type_error("cannot modify read-only memory"));
        }
        let slice = if let Value::Ref(id) = key
            && let HeapData::Slice(slice) = vm.heap.get(*id)
        {
            Some(slice.clone())
        } else {
            None
        };
        if let Some(slice) = slice {
            let (start, stop, step) = slice.indices(self.get(vm.heap).len)?;
            let count = slice_length(start, stop, step);
            let bytes = if let Value::Ref(id) = value
                && let HeapData::MemoryView(other) = vm.heap.get(*id)
            {
                other.check_live()?;
                other.to_vec(vm)?
            } else {
                let source = value.as_buffer(vm).ok_or_else(|| {
                    ExcType::type_error(format!(
                        "a bytes-like object is required, not '{}'",
                        value.py_type_name(vm)
                    ))
                })?;
                check_repeat_size(source.len(), 1, vm.heap.tracker())?;
                source.to_vec()
            };
            let data = self.get(vm.heap);
            if bytes.len() != count {
                return Err(structure_error());
            }
            let view_start = data.start;
            let view_step = data.step;
            let id = data.owner_id().expect("writable owner");
            let owner = vm.heap.read_as::<super::ByteArray>(id).expect("bytearray owner");
            // End each mutable buffer borrow before polling the execution clock.
            let batch_size = ResourceTracker::LOOP_CHECK_INTERVAL;
            for (batch_index, batch) in bytes.chunks(batch_size).enumerate() {
                let target = owner.get_mut(vm.heap).as_mut_slice();
                for (relative, &byte) in batch.iter().enumerate() {
                    let index = batch_index * batch_size + relative;
                    let logical = i128::from(start) + i128::try_from(index).expect("view index") * i128::from(step);
                    let offset = i128::from(view_start) + logical * i128::from(view_step);
                    let offset = usize::try_from(offset).expect("normalized view offset");
                    target[offset] = byte;
                }
                vm.heap
                    .tracker()
                    .check_time_every(batch_index * batch_size + batch.len() - 1)?;
            }
            return Ok(());
        }
        let index = self.scalar_index(key, true, vm)?;
        let format = self.get(vm.heap).format;
        let byte = format.pack(value, vm)?;
        self.get(vm.heap).check_live()?;
        let data = self.get(vm.heap);
        let offset = data.offset(index);
        let id = data.owner_id().expect("writable owner");
        let owner = vm.heap.read_as::<super::ByteArray>(id).expect("bytearray owner");
        owner.get_mut(vm.heap).as_mut_slice()[offset] = byte;
        Ok(())
    }
    fn py_contains_impl(&self, _: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.get(vm.heap).check_live()?;
        Ok(None)
    }
    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }
    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        self.get(vm.heap).check_live()?;
        vm.heap.inc_ref(self.id());
        Ok(CallResult::Value(Value::Ref(vm.heap.allocate(
            HeapData::MemoryViewIterator(MemoryViewIterator {
                view: Value::Ref(self.id()),
                index: 0,
            }),
        ))))
    }
}

#[pyattrs(pytrait_adapters(__iter__))]
impl<'h> PyAttrs<'h> for MemoryView {
    type Receiver = HeapObjectRead<'h, MemoryView>;

    #[pymethod(Release)]
    fn release<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("memoryview.release", vm.heap)?;
        view.release(vm)?;
        Ok(Value::None)
    }

    #[pymethod(Enter)]
    fn enter<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("__enter__", vm.heap)?;
        view.get(vm.heap).check_live()?;
        Ok(view.clone_value(vm.heap))
    }

    #[pymethod(Exit)]
    fn exit<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.drop_with(vm);
        view.release(vm)?;
        Ok(Value::None)
    }

    #[pymethod(Tobytes)]
    fn tobytes<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let ToBytesArgs { order } = ToBytesArgs::from_args(args, vm)?;
        defer_drop!(order, vm);
        match order.as_str(vm) {
            None if matches!(order, Value::None) => {}
            None => {
                return Err(ExcType::type_error_bad_arg_named(
                    "tobytes",
                    "order",
                    "str or None",
                    order.py_type_name(vm),
                ));
            }
            Some("C" | "F" | "A") => {}
            Some(s) if s.contains('\0') => return Err(ExcType::value_error("embedded null character")),
            Some(_) => return Err(ExcType::value_error("order must be 'C', 'F' or 'A'")),
        }
        Ok(super::Bytes::allocate(view.get(vm.heap).to_vec(vm)?, vm.heap))
    }

    #[pymethod(Count)]
    fn count<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        view.search(args, false, vm)
    }

    #[pymethod(Index)]
    fn index<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        view.search(args, true, vm)
    }

    #[pymethod(Tolist)]
    fn tolist<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("memoryview.tolist", vm.heap)?;
        let data = view.get(vm.heap);
        data.check_live()?;
        check_repeat_size(data.len, VALUE_SIZE, vm.heap.tracker())?;
        let mut guard = DropGuard::new(Vec::with_capacity(data.len), vm);
        let (values, vm) = guard.as_parts_mut();
        for index in 0..view.get(vm.heap).len {
            values.push(view.get(vm.heap).item(index, vm));
            vm.heap.tracker().check_time_every(index)?;
        }
        let (values, vm) = guard.into_parts();
        Ok(Value::Ref(vm.heap.allocate(HeapData::List(super::List::new(values)))))
    }

    #[pymethod(Toreadonly)]
    fn toreadonly<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("memoryview.toreadonly", vm.heap)?;
        let data = view.get(vm.heap);
        data.check_live()?;
        Ok(view.subview(data.start, data.step, data.len, true, vm))
    }

    #[pymethod(Hex)]
    fn hex<'h>(view: &HeapObjectRead<'h, MemoryView>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (sep, group) = super::bytes::parse_bytes_hex_args(args, vm)?;
        view.get(vm.heap).check_live()?;
        let bytes = view.get(vm.heap).to_vec(vm)?;
        super::bytes::hex_data(&bytes, sep, group, vm)
    }
}

impl<'h> HeapObjectRead<'h, MemoryView> {
    fn search(&self, args: ArgValues, find_index: bool, vm: &mut VM<'h>) -> RunResult<Value> {
        let (value, start, stop) = if find_index {
            let IndexArgs { value, start, stop } = IndexArgs::from_args(args, vm)?;
            (value, start, stop)
        } else {
            (args.get_one_arg("count", vm.heap)?, None, None)
        };
        defer_drop!(value, vm);
        defer_drop!(start, vm);
        defer_drop!(stop, vm);
        let len = i64::try_from(self.get(vm.heap).len).expect("view len");
        let start = start.as_ref().map(|v| search_bound(v, vm)).transpose()?.unwrap_or(0);
        let stop = stop.as_ref().map(|v| search_bound(v, vm)).transpose()?.unwrap_or(len);
        self.get(vm.heap).check_live()?;
        let start = if start < 0 { start.saturating_add(len) } else { start }.clamp(0, len);
        let stop = if stop < 0 { stop.saturating_add(len) } else { stop }.clamp(0, len);
        let mut count = 0;
        for index in start..stop {
            self.get(vm.heap).check_live()?;
            let item = self.get(vm.heap).item(usize::try_from(index).expect("view index"), vm);
            defer_drop!(item, vm);
            if item.py_eq_operator(value, vm)? {
                if find_index {
                    return Ok(Value::Int(index));
                }
                count += 1;
            }
            vm.heap
                .tracker()
                .check_time_every(usize::try_from(index).expect("view index"))?;
        }
        if find_index {
            return Err(ExcType::value_error("memoryview.index(x): x not found"));
        }
        Ok(Value::Int(count))
    }
}

#[derive(FromArgs)]
#[from_args(name = "memoryview", style = c_named, at_most_total)]
struct InitArgs {
    object: Value,
}

#[derive(FromArgs)]
#[from_args(name = "tobytes", at_most_total)]
struct ToBytesArgs {
    #[from_args(default = Value::None)]
    order: Value,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct MemoryViewIterator {
    view: Value,
    index: usize,
}
impl HeapItem for MemoryViewIterator {
    fn py_dec_ref_ids(&mut self, ids: &mut Vec<HeapId>) {
        self.view.py_dec_ref_ids(ids);
    }
}
impl MemoryViewIterator {
    pub(crate) fn owner_id(&self) -> Option<HeapId> {
        if let Value::Ref(id) = self.view { Some(id) } else { None }
    }
}
impl<'h> PyTrait<'h> for HeapObjectRead<'h, MemoryViewIterator> {
    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }
    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::MemoryViewIterator.into()
    }
    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }
    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        vm.heap.inc_ref(self.id());
        Ok(CallResult::Value(Value::Ref(self.id())))
    }
    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let data = self.get(vm.heap);
        let Some(id) = data.owner_id() else {
            return Ok(None);
        };
        let view = vm.heap.read_as::<MemoryView>(id).expect("view iterator owner");
        if data.index >= view.get(vm.heap).len {
            drop(view);
            let owner = mem::replace(&mut self.get_mut(vm.heap).view, Value::None);
            owner.drop_with(vm);
            return Ok(None);
        }
        view.get(vm.heap).check_live()?;
        let item = view.get(vm.heap).item(data.index, vm);
        self.get_mut(vm.heap).index += 1;
        Ok(Some(CallResult::Value(item)))
    }
}

#[derive(FromArgs)]
#[from_args(name = "index", at_most_total)]
struct IndexArgs {
    #[from_args(pos_only)]
    value: Value,
    #[from_args(pos_only, default)]
    start: Option<Value>,
    #[from_args(pos_only, default)]
    stop: Option<Value>,
}

fn search_bound(value: &Value, vm: &mut VM<'_>) -> RunResult<i64> {
    let index = value
        .py_index_impl_sync(vm)?
        .ok_or_else(|| ExcType::type_error("slice indices must be integers or have an __index__ method"))?;
    defer_drop!(index, vm);
    index.saturating_index(vm)
}

fn slice_length(start: i64, stop: i64, step: i64) -> usize {
    let count = if step > 0 {
        if start >= stop {
            0
        } else {
            (i128::from(stop) - i128::from(start) - 1) / i128::from(step) + 1
        }
    } else if start <= stop {
        0
    } else {
        (i128::from(start) - i128::from(stop) - 1) / -i128::from(step) + 1
    };
    usize::try_from(count).expect("normalized slice length")
}

fn invalid_key() -> RunError {
    ExcType::type_error("memoryview: invalid slice key")
}
fn not_implemented(message: &str) -> RunError {
    SimpleException::new_msg(ExcType::NotImplementedError, message).into()
}
fn structure_error() -> RunError {
    ExcType::value_error("memoryview assignment: lvalue and rvalue have different structures")
}
fn is_index_key(value: &Value, vm: &VM<'_>) -> bool {
    match value.py_value(vm) {
        PyValue::Int(_) | PyValue::Bool(_) => true,
        PyValue::Instance(obj) => class_defines(obj.get(vm.heap).class(), "__index__", vm),
        _ => false,
    }
}
fn index_number(value: &Value, original: &Value, vm: &VM<'_>) -> RunResult<i64> {
    let number = match value.py_value(vm) {
        PyValue::Int(number) => number.to_i64(vm),
        PyValue::Bool(value) => Some(i64::from(value)),
        _ => None,
    };
    number.ok_or_else(|| {
        SimpleException::new_msg(
            ExcType::IndexError,
            format!("cannot fit '{}' into an index-sized integer", original.py_type_name(vm)),
        )
        .into()
    })
}
fn coerce_index(value: &Value, vm: &mut VM<'_>) -> RunResult<i64> {
    let Some(index) = value.py_index_impl_sync(vm)? else {
        return Err(invalid_key());
    };
    defer_drop!(index, vm);
    index_number(index, value, vm)
}
fn normalize_index(index: i64, length: usize, axis: usize) -> RunResult<usize> {
    let length = i64::try_from(length).expect("dimension length");
    let index = if index < 0 { index.saturating_add(length) } else { index };
    if index < 0 || index >= length {
        return Err(SimpleException::new_msg(
            ExcType::IndexError,
            format!("index out of bounds on dimension {}", axis + 1),
        )
        .into());
    }
    Ok(usize::try_from(index).expect("normalized index"))
}
