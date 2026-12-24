//! `numpy.ndarray` and `numpy.dtype`: thin heap types over the `monty-numpy` engine.
//!
//! The engine owns every array algorithm. This module converts between `Value`s and
//! engine types, maps engine errors to Python exceptions and backs the engine's
//! allocation budget with the resource tracker.

use std::{
    fmt::{self, Write},
    mem,
};

use monty_macros::pyattrs;
use monty_numpy::{
    Array, ArrayBuilder, ArrayView, BinaryOp, Budget, CompareOp, DType, Dims, FormatStyle, IndexItem, Layout, MAX_DIMS,
    NdError, Operand, Reduce, Scalar, Storage, UnaryOp, all, any, arange, arg_extremum, argsort, assign, assign_where,
    binary, binary_in_place, compare, cumulative, dot, fill_diagonal, filter, format_array, max, mean, merge_axes, min,
    nonzero, prod, put, put_points, reduce, round, sort, sum, take, take_points, trace, unary, variance,
};
use smallvec::SmallVec;

use crate::{
    args::{ArgValues, FromArgs},
    builtins::Builtins,
    bytecode::{CallResult, VM},
    comparison::RichCompareOp,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    hash::{HashValue, hash_python_str},
    heap::{DropWithContext, Heap, HeapId, HeapItem, HeapObjectRead, HeapPayload},
    intern::StaticStrings,
    modules::{
        numpy_shape::{repeated, swapped, taken},
        numpy_stats::searched,
    },
    py_attrs::PyAttrs,
    string_builder::StringBuilder,
    types::{
        LazyHeapSet, List, PyTrait, Range, Slice, Tuple, Type, TypeRef, iter::SequenceIterator, native::Constructor,
        sequence::SequenceItems, str::PyStr,
    },
    value::{VALUE_SIZE, Value},
};

/// Binds `$budget` to an engine [`Budget`] backed by the VM's resource tracker, and
/// `$raise` to the conversion of an engine error into the Python exception to raise.
///
/// The tracker's error is kept when it refuses an allocation: by the time the engine has
/// unwound, its temporaries are freed and asking again could succeed.
macro_rules! budget {
    ($vm:expr, $budget:ident, $raise:ident) => {
        let tracker = $vm.heap.tracker();
        let refused = std::cell::Cell::new(None);
        // A request for no bytes is a long kernel asking whether it may go on.
        let checked = |bytes: usize| {
            if bytes == 0 {
                tracker.check_time()
            } else {
                tracker.check_allocation(bytes)
            }
        };
        let allow = |bytes: usize| match checked(bytes) {
            Ok(()) => true,
            Err(error) => {
                refused.set(Some(error));
                false
            }
        };
        let $budget = monty_numpy::Budget::new(&allow);
        let $raise = |error: monty_numpy::NdError| match (error, refused.take()) {
            (monty_numpy::NdError::Memory { .. }, Some(refusal)) => refusal.into(),
            (error, _) => $crate::types::ndarray::nd_error(error),
        };
    };
}
pub(crate) use budget;

/// A `numpy.ndarray`.
///
/// An array owns its elements or is a view: a layout over the elements of another
/// array, so a write through either is seen by both.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct NdArray {
    #[serde(rename = "D")]
    data: Data,
    #[serde(rename = "L")]
    layout: Layout,
}

/// Where an array's elements live.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum Data {
    /// A C-contiguous buffer holding exactly this array's elements.
    #[serde(rename = "O")]
    Own(Storage),
    /// An owned reference to the array holding the elements, which itself owns them.
    #[serde(rename = "B")]
    Base(HeapId),
}

impl NdArray {
    /// Allocates `array` on the heap.
    pub(crate) fn allocate(array: Array, heap: &Heap) -> Value {
        let (storage, layout) = array.into_parts();
        let data = Data::Own(storage);
        Value::allocate(Self { data, layout }, heap)
    }

    /// The Python value of an operation's result: a scalar when it has no axes, as NumPy returns.
    pub(crate) fn finish(array: Array, heap: &Heap) -> Value {
        match array.view().first() {
            Some(only) if array.layout().ndim() == 0 => scalar_value(only),
            _ => Self::allocate(array, heap),
        }
    }

    pub(crate) fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The array holding this view's elements; `None` for an array that owns its own.
    pub(crate) fn base_id(&self) -> Option<HeapId> {
        match self.data {
            Data::Own(_) => None,
            Data::Base(base) => Some(base),
        }
    }

    /// Borrows the elements for a kernel.
    pub(crate) fn view<'a>(&'a self, heap: &'a Heap) -> ArrayView<'a> {
        ArrayView::new(self.storage(heap), &self.layout)
    }

    /// The buffer holding the elements, which for a view is its base's.
    fn storage<'a>(&'a self, heap: &'a Heap) -> &'a Storage {
        match &self.data {
            Data::Own(storage) => storage,
            Data::Base(base) => match Self::from_heap_data(heap.get(*base)).map(|base| &base.data) {
                Some(Data::Own(storage)) => storage,
                _ => unreachable!("a view's base is an array that owns its elements"),
            },
        }
    }

    /// The buffer of an array that owns its elements.
    fn own_storage_mut(&mut self) -> &mut Storage {
        match &mut self.data {
            Data::Own(storage) => storage,
            Data::Base(_) => unreachable!("a view's base is an array that owns its elements"),
        }
    }
}

impl<'h> HeapObjectRead<'h, NdArray> {
    /// Allocates a new array holding a copy of the elements, as `a.copy()` does.
    pub(crate) fn allocate_copy(&self, vm: &VM<'h>) -> RunResult<Value> {
        budget!(vm, budget, raise);
        let copy = self.get(vm.heap).view(vm.heap).copy(budget).map_err(&raise)?;
        Ok(NdArray::allocate(copy, vm.heap))
    }

    /// Allocates a view of these elements through `layout`.
    pub(crate) fn allocate_view(&self, layout: Layout, vm: &VM<'h>) -> Value {
        let base = self.owner(vm);
        vm.heap.inc_ref(base);
        let data = Data::Base(base);
        Value::allocate(NdArray { data, layout }, vm.heap)
    }

    /// A view of these elements through `layout`, or the element itself when the layout has no axes.
    fn view_or_scalar(&self, layout: Layout, vm: &VM<'h>) -> Value {
        match ArrayView::new(self.get(vm.heap).storage(vm.heap), &layout).first() {
            Some(only) if layout.ndim() == 0 => scalar_value(only),
            _ => self.allocate_view(layout, vm),
        }
    }

    /// Overwrites the elements with those of `source`, which has this array's shape.
    pub(crate) fn store(&self, source: &Array, vm: &mut VM<'h>) -> RunResult<()> {
        let layout = self.get(vm.heap).layout().clone();
        write_elements(self.owner(vm), vm, |storage, vm| {
            budget!(vm, budget, raise);
            assign(storage, &layout, Operand::Array(source.view()), budget).map_err(&raise)
        })
    }

    /// The array that owns these elements: this one or its base.
    fn owner(&self, vm: &VM<'h>) -> HeapId {
        self.get(vm.heap).base_id().unwrap_or(self.id())
    }
}

impl HeapItem for NdArray {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        stack.extend(self.base_id());
    }
}

/// Converts an engine error to the Python exception NumPy raises.
///
/// Errors from an operation with a [`budget!`] go through its `raise` instead, which
/// reports a refused allocation as the tracker did.
pub(crate) fn nd_error(error: NdError) -> RunError {
    match error {
        NdError::Memory { .. } => SimpleException::new(ExcType::MemoryError, None).into(),
        NdError::Value(message) => ExcType::value_error(message),
        NdError::Type(message) => ExcType::type_error(message),
        NdError::Index(message) => SimpleException::new_msg(ExcType::IndexError, message).into(),
        NdError::Overflow(message) => ExcType::overflow_error(message),
        NdError::ZeroDivision(message) => SimpleException::new_msg(ExcType::ZeroDivisionError, message).into(),
        NdError::Unsupported(message) => unsupported(message),
        NdError::Format => fmt::Error.into(),
    }
}

/// The error for a NumPy feature Monty does not implement.
pub(crate) fn unsupported(what: impl fmt::Display) -> RunError {
    SimpleException::new_msg(ExcType::NotImplementedError, format_args!("numpy: {what}")).into()
}

/// An element as the Python scalar Monty returns for it.
pub(crate) fn scalar_value(scalar: Scalar) -> Value {
    match scalar {
        Scalar::Bool(value) => Value::Bool(value),
        Scalar::Int(value) => Value::Int(value),
        Scalar::Float(value) => Value::Float(value),
    }
}

/// A Python `bool`, `int` or `float` as an engine scalar; `None` for any other value.
pub(crate) fn scalar_from_value(value: &Value, vm: &VM<'_>) -> RunResult<Option<Scalar>> {
    match value {
        Value::Bool(value) => Ok(Some(Scalar::Bool(*value))),
        Value::Int(value) => Ok(Some(Scalar::Int(*value))),
        Value::Float(value) => Ok(Some(Scalar::Float(*value))),
        _ if value.as_long_int(vm).is_some() => {
            Err(ExcType::overflow_error("Python int too large to convert to C long"))
        }
        _ => Ok(None),
    }
}

/// A value taking part in an array operation.
pub(crate) enum Coerced<'a> {
    Scalar(Scalar),
    Borrowed(ArrayView<'a>),
    /// A list or tuple converted for this operation.
    Owned(Array),
}

impl<'a> Coerced<'a> {
    /// Coerces a number, array, list or tuple; `None` for anything else.
    pub(crate) fn new(value: &Value, vm: &'a VM<'_>) -> RunResult<Option<Self>> {
        if let Some(scalar) = scalar_from_value(value, vm)? {
            Ok(Some(Self::Scalar(scalar)))
        } else if let Some(array) = value.get_as::<NdArray>(vm.heap) {
            Ok(Some(Self::Borrowed(array.view(vm.heap))))
        } else if is_sequence(value, vm) {
            let array = array_from_value(value, None, vm)?;
            Ok(Some(Self::Owned(array)))
        } else {
            Ok(None)
        }
    }

    /// Coerces an argument that must be array-like, as `np.asarray` would.
    pub(crate) fn array_like(value: &Value, vm: &'a VM<'_>) -> RunResult<Self> {
        if let Some(coerced) = Self::new(value, vm)? {
            Ok(coerced)
        } else {
            let array = array_from_value(value, None, vm)?;
            Ok(Self::Owned(array))
        }
    }

    pub(crate) fn operand(&self) -> Operand<'_> {
        match self {
            Self::Scalar(scalar) => Operand::Scalar(*scalar),
            Self::Borrowed(view) => Operand::Array(*view),
            Self::Owned(array) => Operand::Array(array.view()),
        }
    }

    /// Runs `f` on the value as an array: a scalar becomes a 0-d array.
    pub(crate) fn with_view<R>(&self, vm: &VM<'_>, f: impl FnOnce(ArrayView<'_>) -> RunResult<R>) -> RunResult<R> {
        match self {
            Self::Scalar(scalar) => {
                budget!(vm, budget, raise);
                let array = monty_numpy::filled(Dims::new(), *scalar, budget).map_err(&raise)?;
                f(array.view())
            }
            Self::Borrowed(view) => f(*view),
            Self::Owned(array) => f(array.view()),
        }
    }
}

/// An array-like argument as an array: borrowed when it is one, converted otherwise.
pub(crate) enum ArrayArg<'a> {
    Borrowed(ArrayView<'a>),
    Owned(Array),
}

impl<'a> ArrayArg<'a> {
    /// Converts as `np.asarray` would; a number becomes a 0-d array.
    pub(crate) fn new(value: &Value, vm: &'a VM<'_>) -> RunResult<Self> {
        match value.get_as::<NdArray>(vm.heap) {
            Some(array) => Ok(Self::Borrowed(array.view(vm.heap))),
            None => Ok(Self::Owned(array_from_value(value, None, vm)?)),
        }
    }

    pub(crate) fn view(&self) -> ArrayView<'_> {
        match self {
            Self::Borrowed(view) => *view,
            Self::Owned(array) => array.view(),
        }
    }
}

/// What a format spec applies to when `value` is an array: the element of a 0-d array, as NumPy formats it.
pub(crate) fn format_operand(value: &Value, vm: &VM<'_>) -> RunResult<Option<Scalar>> {
    match value.get_as::<NdArray>(vm.heap).map(|array| array.view(vm.heap)) {
        Some(view) if view.shape().is_empty() => {
            let mut element = None;
            view.for_each(|scalar| element = Some(scalar));
            Ok(element)
        }
        Some(_) => Err(ExcType::type_error(
            "unsupported format string passed to numpy.ndarray.__format__",
        )),
        None => Ok(None),
    }
}

/// The elements of an array of one axis or more as `bytes(a)` reads them: in C order, little-endian.
pub(crate) fn buffer_bytes(value: &Value, vm: &VM<'_>) -> RunResult<Option<Vec<u8>>> {
    let Some(view) = value.get_as::<NdArray>(vm.heap).map(|array| array.view(vm.heap)) else {
        return Ok(None);
    };
    if view.shape().is_empty() {
        return Ok(None);
    }
    let len = view.size().saturating_mul(view.dtype().itemsize());
    vm.heap.tracker().check_allocation(len)?;
    let mut bytes = Vec::with_capacity(len);
    view.for_each(|scalar| match scalar {
        Scalar::Bool(value) => bytes.push(u8::from(value)),
        Scalar::Int(value) => bytes.extend_from_slice(&value.to_le_bytes()),
        Scalar::Float(value) => bytes.extend_from_slice(&value.to_le_bytes()),
    });
    Ok(Some(bytes))
}

/// Whether `value` is a list, a tuple or a range: what an operator converts to an array.
fn is_sequence(value: &Value, vm: &VM<'_>) -> bool {
    SequenceItems::from_value(value, vm.heap).is_some() || value.get_as::<Range>(vm.heap).is_some()
}

/// `value` as an array object: itself when it is one, otherwise a new array built from it.
pub(crate) fn as_array(value: &Value, vm: &VM<'_>) -> RunResult<Value> {
    if value.get_as::<NdArray>(vm.heap).is_some() {
        Ok(value.clone_with_heap(vm.heap))
    } else {
        Ok(NdArray::allocate(array_from_value(value, None, vm)?, vm.heap))
    }
}

/// `np.array(value, dtype)`: builds an array from numbers and nested lists, tuples or arrays.
pub(crate) fn array_from_value(value: &Value, dtype: Option<DType>, vm: &VM<'_>) -> RunResult<Array> {
    budget!(vm, budget, raise);
    if let Some(existing) = value.get_as::<NdArray>(vm.heap) {
        let view = existing.view(vm.heap);
        return view.cast(dtype.unwrap_or(view.dtype()), budget).map_err(&raise);
    }
    if let Some(range) = value.get_as::<Range>(vm.heap) {
        let (start, stop, step) = (
            Scalar::Int(range.start),
            Scalar::Int(range.stop),
            Scalar::Int(range.step),
        );
        // An empty range is an empty sequence, which NumPy makes a float array.
        let dtype = dtype.or(range.is_empty().then_some(DType::Float64));
        return arange(start, stop, step, dtype, budget).map_err(&raise);
    }
    let mut shape = Dims::new();
    discover_shape(value, &mut shape, vm)?;
    if dtype == Some(DType::Int64) {
        check_int_elements(value, shape.len(), &mut 0, vm)?;
    }
    let mut builder = ArrayBuilder::default();
    collect_elements(value, &shape, &mut builder, &mut 0, budget, &raise, vm)?;
    builder.finish(shape, dtype, budget).map_err(&raise)
}

/// Follows first elements down the nesting to find the shape `value` should have.
fn discover_shape(value: &Value, shape: &mut Dims, vm: &VM<'_>) -> RunResult<()> {
    if let Some(array) = value.get_as::<NdArray>(vm.heap) {
        shape.extend_from_slice(array.layout().shape());
        if shape.len() > MAX_DIMS {
            Err(ExcType::value_error(format_args!(
                "setting an array element with a sequence. The requested array would exceed the maximum number of dimension of {MAX_DIMS}."
            )))
        } else {
            Ok(())
        }
    } else if let Some(range) = value.get_as::<Range>(vm.heap) {
        push_axis(shape, range.len())
    } else if let Some(items) = SequenceItems::from_value(value, vm.heap) {
        push_axis(shape, items.len())?;
        if items.len() == 0 {
            Ok(())
        } else {
            items.map_item(0, |first| discover_shape(first, shape, vm))
        }
    } else {
        Ok(())
    }
}

/// Adds an axis of `len` elements to a shape being discovered.
fn push_axis(shape: &mut Dims, len: usize) -> RunResult<()> {
    if shape.len() == MAX_DIMS {
        Err(ExcType::value_error("too many dimensions 'array'"))
    } else {
        shape.push(len);
        Ok(())
    }
}

/// Appends the elements under `value`, which must match the remaining `shape`; `visited` counts sequences.
fn collect_elements(
    value: &Value,
    shape: &[usize],
    builder: &mut ArrayBuilder,
    visited: &mut usize,
    budget: Budget<'_>,
    raise: &impl Fn(NdError) -> RunError,
    vm: &VM<'_>,
) -> RunResult<()> {
    if let Some(array) = value.get_as::<NdArray>(vm.heap) {
        if array.layout().shape() != shape {
            return Err(inhomogeneous());
        }
        let mut result = Ok(());
        array.view(vm.heap).for_each(|scalar| {
            if result.is_ok() {
                result = builder.push(scalar, budget);
            }
        });
        result.map_err(raise)
    } else if let Some(range) = value.get_as::<Range>(vm.heap) {
        if shape == [range.len()] {
            let mut element = range.start;
            (0..range.len())
                .try_for_each(|_| {
                    let pushed = builder.push(Scalar::Int(element), budget);
                    // Wrapping: the step past the last element can leave `i64`.
                    element = element.wrapping_add(range.step);
                    pushed
                })
                .map_err(raise)
        } else {
            Err(inhomogeneous())
        }
    } else if let Some(items) = SequenceItems::from_value(value, vm.heap) {
        let Some((len, rest)) = shape.split_first() else {
            return Err(inhomogeneous());
        };
        if items.len() != *len {
            return Err(inhomogeneous());
        }
        // Shared sublists make the walk exponential in the input, and empty ones never reach the budget.
        *visited += 1;
        vm.heap.tracker().check_time_every(*visited)?;
        (0..items.len()).try_for_each(|index| {
            items.map_item(index, |item| {
                collect_elements(item, rest, builder, visited, budget, raise, vm)
            })
        })
    } else if !shape.is_empty() {
        Err(inhomogeneous())
    } else if let Some(scalar) = scalar_from_value(value, vm)? {
        builder.push(scalar, budget).map_err(raise)
    } else if value.is_str(vm.heap) {
        Err(unsupported("string arrays are not supported"))
    } else {
        Err(unsupported(format_args!(
            "arrays of '{}' objects are not supported",
            value.py_type_name(vm)
        )))
    }
}

fn inhomogeneous() -> RunError {
    ExcType::value_error("setting an array element with a sequence. The requested array has an inhomogeneous shape.")
}

/// Resolves a `dtype=` argument: a dtype object, a scalar type, a Python type or a name.
pub(crate) fn dtype_from_value(value: &Value, vm: &VM<'_>) -> RunResult<Option<DType>> {
    match value {
        Value::None => Ok(None),
        Value::Builtin(Builtins::Type(Type::Bool | Type::NpBool)) => Ok(Some(DType::Bool)),
        Value::Builtin(Builtins::Type(Type::Int | Type::NpInt64)) => Ok(Some(DType::Int64)),
        Value::Builtin(Builtins::Type(Type::Float | Type::NpFloat64)) => Ok(Some(DType::Float64)),
        Value::Builtin(Builtins::Type(other)) => {
            Err(unsupported(format_args!("dtype '{}' is not supported", other.name())))
        }
        _ => {
            if let Some(dtype) = value.get_as::<NdDType>(vm.heap) {
                Ok(Some(dtype.0))
            } else if let Some(name) = value.as_str(vm) {
                DType::parse(name).map(Some).map_err(nd_error)
            } else {
                Err(ExcType::type_error(format_args!(
                    "Cannot interpret '{}' as a data type",
                    value.py_type_name(vm)
                )))
            }
        }
    }
}

/// A shape argument: an int, or a tuple or list of ints.
pub(crate) fn shape_from_value(value: &Value, vm: &VM<'_>) -> RunResult<Dims> {
    match SequenceItems::from_value(value, vm.heap) {
        Some(items) => items.map(|dim| dimension(dim, vm)).collect(),
        None => dimension(value, vm).map(|len| Dims::from_slice(&[len])),
    }
}

/// One dimension given as a non-negative int.
pub(crate) fn dimension(value: &Value, vm: &VM<'_>) -> RunResult<usize> {
    match value {
        Value::Int(len) => {
            usize::try_from(*len).map_err(|_| ExcType::value_error("negative dimensions are not allowed"))
        }
        other => Err(ExcType::type_error(format_args!(
            "'{}' object cannot be interpreted as an integer",
            other.py_type_name(vm)
        ))),
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, NdArray> {
    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::NdArray.into()
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        match self.get(vm.heap).layout().shape().first() {
            Some(len) => Ok(Some(CallResult::Value(Value::Int(
                i64::try_from(*len).unwrap_or(i64::MAX),
            )))),
            None => Err(ExcType::type_error("len() of unsized object")),
        }
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let view = self.get(vm.heap).view(vm.heap);
        match (view.size(), view.first()) {
            (1, Some(only)) => Ok(CallResult::Value(Value::Bool(only.as_bool()))),
            (0, _) => Err(ExcType::value_error(
                "The truth value of an empty array is ambiguous. Use `array.size > 0` to check that an array is not empty.",
            )),
            _ => Err(ExcType::value_error(
                "The truth value of an array with more than one element is ambiguous. Use a.any() or a.all()",
            )),
        }
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        budget!(vm, budget, raise);
        let view = self.get(vm.heap).view(vm.heap);
        format_array(view, FormatStyle::Repr, f, budget).map_err(&raise)
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        let view = self.get(vm.heap).view(vm.heap);
        if let (true, Some(only)) = (view.shape().is_empty(), view.first()) {
            return scalar_value(only).py_str(vm);
        }
        budget!(vm, budget, raise);
        let mut builder = StringBuilder::new(vm.heap.tracker());
        match format_array(view, FormatStyle::Str, &mut builder, budget) {
            // A failed write is recorded in the builder, which reports it.
            Ok(()) | Err(NdError::Format) => builder.finish(vm.heap),
            Err(error) => Err(raise(error)),
        }
    }

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        let Some(other) = Coerced::new(other, vm)? else {
            // NumPy compares unequal to anything it cannot treat as an array.
            return if op.is_equality() {
                budget!(vm, budget, raise);
                let shape = self.get(vm.heap).layout().shape().into();
                let unequal = Scalar::Bool(op == RichCompareOp::Ne);
                let result = monty_numpy::filled(shape, unequal, budget).map_err(&raise)?;
                Ok(NdArray::finish(result, vm.heap))
            } else {
                Ok(Value::NotImplemented)
            };
        };
        let op = match op {
            RichCompareOp::Eq => CompareOp::Eq,
            RichCompareOp::Ne => CompareOp::Ne,
            RichCompareOp::Lt => CompareOp::Lt,
            RichCompareOp::Le => CompareOp::Le,
            RichCompareOp::Gt => CompareOp::Gt,
            RichCompareOp::Ge => CompareOp::Ge,
        };
        budget!(vm, budget, raise);
        let this = Operand::Array(self.get(vm.heap).view(vm.heap));
        let result = compare(op, this, other.operand(), budget).map_err(&raise)?;
        Ok(NdArray::finish(result, vm.heap))
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(item) = Coerced::new(item, vm)? else {
            return Ok(Some(false));
        };
        budget!(vm, budget, raise);
        let this = Operand::Array(self.get(vm.heap).view(vm.heap));
        let equal = compare(CompareOp::Eq, this, item.operand(), budget).map_err(&raise)?;
        let mut found = false;
        equal.view().for_each(|scalar| found |= scalar.as_bool());
        Ok(Some(found))
    }

    fn py_neg_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        unary_op(self, UnaryOp::Neg, vm).map(Some)
    }

    fn py_pos_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        unary_op(self, UnaryOp::Pos, vm).map(Some)
    }

    fn py_abs_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        unary_op(self, UnaryOp::Abs, vm).map(Some)
    }

    fn py_invert_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        unary_op(self, UnaryOp::Invert, vm).map(Some)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::Add, false, vm)
    }

    fn py_radd_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::Add, true, vm)
    }

    fn py_sub_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::Sub, false, vm)
    }

    fn py_rsub_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::Sub, true, vm)
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::Mul, false, vm)
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::Mul, true, vm)
    }

    fn py_truediv_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::TrueDiv, false, vm)
    }

    fn py_rtruediv_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::TrueDiv, true, vm)
    }

    fn py_floordiv_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::FloorDiv, false, vm)
    }

    fn py_rfloordiv_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::FloorDiv, true, vm)
    }

    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::Mod, false, vm)
    }

    fn py_rmod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::Mod, true, vm)
    }

    fn py_pow_impl(&self, other: &Value, modulus: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match modulus {
            None => binary_op(self, other, BinaryOp::Pow, false, vm),
            Some(_) => Ok(None),
        }
    }

    fn py_rpow_impl(&self, other: &Value, modulus: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match modulus {
            None => binary_op(self, other, BinaryOp::Pow, true, vm),
            Some(_) => Ok(None),
        }
    }

    fn py_and_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::BitAnd, false, vm)
    }

    fn py_rand_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::BitAnd, true, vm)
    }

    fn py_or_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::BitOr, false, vm)
    }

    fn py_ror_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::BitOr, true, vm)
    }

    fn py_xor_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::BitXor, false, vm)
    }

    fn py_rxor_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        binary_op(self, other, BinaryOp::BitXor, true, vm)
    }

    fn py_iadd_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::Add, vm)
    }

    fn py_isub_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::Sub, vm)
    }

    fn py_imul_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::Mul, vm)
    }

    fn py_itruediv_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::TrueDiv, vm)
    }

    fn py_ifloordiv_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::FloorDiv, vm)
    }

    fn py_imod_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::Mod, vm)
    }

    fn py_ipow_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::Pow, vm)
    }

    fn py_iand_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::BitAnd, vm)
    }

    fn py_ior_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::BitOr, vm)
    }

    fn py_ixor_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        inplace_op(self, other, BinaryOp::BitXor, vm)
    }

    fn py_matmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(other) = Coerced::new(other, vm)? else {
            return Ok(None);
        };
        other
            .with_view(vm, |other| dot_values(self.get(vm.heap).view(vm.heap), other, vm))
            .map(Some)
    }

    fn py_rmatmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(other) = Coerced::new(other, vm)? else {
            return Ok(None);
        };
        other
            .with_view(vm, |other| dot_values(other, self.get(vm.heap).view(vm.heap), vm))
            .map(Some)
    }

    fn py_float_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<f64>> {
        let only = only_element(self, vm)?;
        Ok(Some(only.as_f64()))
    }

    fn py_int_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match only_element(self, vm)? {
            Scalar::Float(value) => Value::Float(value).py_int_impl(vm),
            only => Ok(Some(Value::Int(only.as_i64()))),
        }
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        check_index_arrays(key, vm)?;
        let array = self.get(vm.heap);
        if let Value::Int(index) = key
            && let Some(position) = array.layout().element(*index).map_err(nd_error)?
        {
            return Ok(scalar_value(array.storage(vm.heap).get(position)));
        }
        if is_array_key(key, vm) {
            let index = ArrayArg::new(key, vm)?;
            let (view, index) = (array.view(vm.heap), index.view());
            budget!(vm, budget, raise);
            let selected = if index.dtype() == DType::Bool {
                filter(view, index, budget)
            } else {
                take(view, index, budget)
            };
            Ok(NdArray::finish(selected.map_err(&raise)?, vm.heap))
        } else if let Some((points, items)) = PointKey::new(key, vm)? {
            let layout = array.layout().index(&points.basic).map_err(nd_error)?;
            let indices = points.arrays.iter().map(|at| ArrayArg::new(&items[*at], vm));
            let indices = indices.collect::<RunResult<SmallVec<[_; 2]>>>()?;
            let views: SmallVec<[_; 2]> = indices.iter().map(ArrayArg::view).collect();
            budget!(vm, budget, raise);
            let view = ArrayView::new(array.storage(vm.heap), &layout);
            let taken = take_points(view, &views, points.axis(layout.ndim()), budget).map_err(&raise)?;
            Ok(NdArray::finish(taken, vm.heap))
        } else {
            let layout = array.layout().index(&basic_key(key, vm)?).map_err(nd_error)?;
            Ok(self.view_or_scalar(layout, vm))
        }
    }

    fn py_setitem(&mut self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        defer_drop!(key, vm);
        defer_drop!(value, vm);
        set_item(self, key, value, vm)
    }

    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    /// Iterates by indexing, so each item is a row view or a scalar.
    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        if self.get(vm.heap).layout().ndim() == 0 {
            Err(ExcType::type_error("iteration over a 0-d array"))
        } else {
            vm.heap.inc_ref(self.id());
            Ok(CallResult::Value(Value::allocate(
                SequenceIterator::new(self.id()),
                vm.heap,
            )))
        }
    }
}

/// Whether `key` is an index that is itself an array: a boolean mask or integer positions,
/// given as an `ndarray` or a list.
fn is_array_key(key: &Value, vm: &VM<'_>) -> bool {
    key.get_as::<NdArray>(vm.heap).is_some() || key.get_as::<List>(vm.heap).is_some()
}

/// Refuses a float array as an index, alone or in a tuple; an empty list is one the engine lets through.
fn check_index_arrays(key: &Value, vm: &VM<'_>) -> RunResult<()> {
    let float = |item: &Value| {
        item.get_as::<NdArray>(vm.heap)
            .is_some_and(|array| array.view(vm.heap).dtype() == DType::Float64)
    };
    let found = match key.get_as::<Tuple>(vm.heap) {
        Some(tuple) => tuple.as_slice().iter().any(float),
        None => float(key),
    };
    if found {
        Err(ExcType::index_error(
            "arrays used as indices must be of integer (or boolean) type",
        ))
    } else {
        Ok(())
    }
}

/// A tuple key holding index arrays, as in `a[rows, columns]` and `a[:, columns]`.
struct PointKey {
    /// The key to apply first: the tuple with a whole slice in place of each array.
    basic: SmallVec<[IndexItem; 4]>,
    /// Where the arrays are in the tuple.
    arrays: SmallVec<[usize; 2]>,
    /// The slices before the first array, which is the axis it indexes unless an ellipsis precedes it.
    before: usize,
    /// With an ellipsis before the arrays, the axes from the first array on.
    from_end: Option<usize>,
}

impl PointKey {
    /// Splits `key`, also returning its items; `None` for a key that is not a tuple holding an array.
    fn new<'a>(key: &Value, vm: &'a VM<'_>) -> RunResult<Option<(Self, &'a [Value])>> {
        let Some(tuple) = key.get_as::<Tuple>(vm.heap) else {
            return Ok(None);
        };
        let items = tuple.as_slice();
        let is_array = |item: &Value| is_array_key(item, vm) || item.get_as::<Tuple>(vm.heap).is_some();
        if !items.iter().any(is_array) {
            return Ok(None);
        }
        let whole = IndexItem::Slice {
            start: None,
            stop: None,
            step: None,
        };
        let mut key = Self {
            basic: SmallVec::new(),
            arrays: SmallVec::new(),
            before: 0,
            from_end: None,
        };
        let (mut after, mut ellipsis, mut numbers) = (0, false, SmallVec::<[usize; 4]>::new());
        for (at, item) in items.iter().enumerate() {
            let item = if is_array(item) {
                key.arrays.push(at);
                numbers.push(at);
                whole
            } else {
                index_item(item, vm)?
            };
            match item {
                IndexItem::Int(_) => numbers.push(at),
                IndexItem::Slice { .. } if key.arrays.is_empty() => key.before += 1,
                IndexItem::Slice { .. } => after += 1,
                IndexItem::Ellipsis => ellipsis |= key.arrays.is_empty(),
                IndexItem::NewAxis => return Err(unsupported("np.newaxis beside an index array is not supported")),
            }
            key.basic.push(item);
        }
        // NumPy moves the indexed axes to the front when a slice separates the arrays and ints.
        if numbers
            .last()
            .zip(numbers.first())
            .map(|(last, first)| last - first + 1)
            != Some(numbers.len())
        {
            return Err(unsupported(
                "index arrays and integers separated by a slice are not supported",
            ));
        }
        key.from_end = ellipsis.then_some(after);
        Ok(Some((key, items)))
    }

    /// The axis the first array indexes, in the `ndim` axes the basic key leaves.
    fn axis(&self, ndim: usize) -> usize {
        self.from_end.map_or(self.before, |after| ndim.saturating_sub(after))
    }
}

/// A basic index (ints, slices, `...` and `None`, alone or in a tuple) as the engine takes it.
fn basic_key(key: &Value, vm: &VM<'_>) -> RunResult<SmallVec<[IndexItem; 4]>> {
    let mut items = SmallVec::new();
    match key.get_as::<Tuple>(vm.heap) {
        Some(tuple) => {
            for item in tuple.as_slice() {
                items.push(index_item(item, vm)?);
            }
        }
        None => items.push(index_item(key, vm)?),
    }
    Ok(items)
}

/// One item of an index expression as the engine takes it.
fn index_item(value: &Value, vm: &VM<'_>) -> RunResult<IndexItem> {
    match value {
        Value::Int(index) => Ok(IndexItem::Int(*index)),
        Value::None => Ok(IndexItem::NewAxis),
        Value::Ellipsis => Ok(IndexItem::Ellipsis),
        Value::Bool(_) => Err(unsupported("indexing with a bool is not supported")),
        _ => {
            if let Some(slice) = value.get_as::<Slice>(vm.heap) {
                Ok(IndexItem::Slice {
                    start: slice.start,
                    stop: slice.stop,
                    step: slice.step,
                })
            } else if value.get_as::<NdArray>(vm.heap).is_some() || value.get_as::<List>(vm.heap).is_some() {
                Err(unsupported(
                    "indexing with an array or list inside a tuple is not supported",
                ))
            } else {
                Err(SimpleException::new_msg(
                    ExcType::IndexError,
                    "only integers, slices (`:`), ellipsis (`...`), numpy.newaxis (`None`) and integer or boolean arrays are valid indices",
                )
                .into())
            }
        }
    }
}

/// `a[key] = value`: writes into the elements `a` shares with its base and its views.
fn set_item<'h>(this: &HeapObjectRead<'h, NdArray>, key: &Value, value: &Value, vm: &mut VM<'h>) -> RunResult<()> {
    check_index_arrays(key, vm)?;
    check_storable(this, value, vm)?;
    let owner = this.owner(vm);
    // One number into one element of a 1-D array is the body of a loop over indices.
    if let (Value::Int(index), Value::Int(_) | Value::Float(_) | Value::Bool(_)) = (key, value)
        && let Some(position) = this.get(vm.heap).layout().element(*index).map_err(nd_error)?
        && let Some(scalar) = scalar_from_value(value, vm)?
    {
        store_element(owner, position, scalar, vm);
        return Ok(());
    }
    if is_array_key(key, vm) {
        let layout = this.get(vm.heap).layout().clone();
        let (index, source) = (Detached::new(key, owner, vm)?, Detached::new(value, owner, vm)?);
        write_elements(owner, vm, |storage, vm| {
            budget!(vm, budget, raise);
            let source = source.operand(value, vm);
            match index.operand(key, vm) {
                Operand::Array(mask) if mask.dtype() == DType::Bool => {
                    assign_where(storage, &layout, mask, source, budget)
                }
                Operand::Array(positions) => put(storage, &layout, positions, source, budget),
                Operand::Scalar(_) => unreachable!("an index array is an array"),
            }
            .map_err(&raise)
        })
    } else if let Some((points, items)) = PointKey::new(key, vm)? {
        let layout = this.get(vm.heap).layout().index(&points.basic).map_err(nd_error)?;
        let indices = points.arrays.iter().map(|at| Detached::new(&items[*at], owner, vm));
        let indices = indices.collect::<RunResult<SmallVec<[_; 2]>>>()?;
        let source = Detached::new(value, owner, vm)?;
        write_elements(owner, vm, |storage, vm| {
            let Some(tuple) = key.get_as::<Tuple>(vm.heap) else {
                unreachable!("a key with index arrays is a tuple");
            };
            let views =
                points
                    .arrays
                    .iter()
                    .zip(&indices)
                    .map(|(at, index)| match index.operand(&tuple.as_slice()[*at], vm) {
                        Operand::Array(view) => view,
                        Operand::Scalar(_) => unreachable!("an index array is an array"),
                    });
            let views: SmallVec<[_; 2]> = views.collect();
            budget!(vm, budget, raise);
            let source = source.operand(value, vm);
            put_points(storage, &layout, &views, points.axis(layout.ndim()), source, budget).map_err(&raise)
        })
    } else {
        let target = this
            .get(vm.heap)
            .layout()
            .index(&basic_key(key, vm)?)
            .map_err(nd_error)?;
        match scalar_from_value(value, vm)? {
            Some(scalar) if target.ndim() == 0 => {
                store_element(owner, target.offset(), scalar, vm);
                Ok(())
            }
            _ => {
                let source = Detached::new(value, owner, vm)?;
                write_elements(owner, vm, |storage, vm| {
                    budget!(vm, budget, raise);
                    assign(storage, &target, source.operand(value, vm), budget).map_err(&raise)
                })
            }
        }
    }
}

/// Refuses a value holding a Python float with no `int64` value as elements of an int array.
fn check_storable<'h>(this: &HeapObjectRead<'h, NdArray>, value: &Value, vm: &VM<'h>) -> RunResult<()> {
    let checked = matches!(value, Value::Float(_)) || SequenceItems::from_value(value, vm.heap).is_some();
    if checked && this.get(vm.heap).view(vm.heap).dtype() == DType::Int64 {
        check_int_elements(value, MAX_DIMS, &mut 0, vm)
    } else {
        Ok(())
    }
}

/// Refuses a Python float with no `int64` value among the numbers at most `depth` sequences under `value`,
/// as NumPy does when it converts them one by one; `visited` counts sequences.
fn check_int_elements(value: &Value, depth: usize, visited: &mut usize, vm: &VM<'_>) -> RunResult<()> {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    match value {
        Value::Float(float) if (-LIMIT..LIMIT).contains(float) => Ok(()),
        Value::Float(float) if float.is_nan() => Err(ExcType::value_error("cannot convert float NaN to integer")),
        Value::Float(float) if float.is_infinite() => {
            Err(ExcType::overflow_error("cannot convert float infinity to integer"))
        }
        Value::Float(_) => Err(ExcType::overflow_error("Python int too large to convert to C long")),
        _ => match SequenceItems::from_value(value, vm.heap).filter(|_| depth > 0) {
            Some(items) => {
                *visited += 1;
                vm.heap.tracker().check_time_every(*visited)?;
                (0..items.len()).try_for_each(|index| {
                    items.map_item(index, |item| check_int_elements(item, depth - 1, visited, vm))
                })
            }
            None => Ok(()),
        },
    }
}

/// Stores `scalar` at buffer position `position` of the array `owner`, which owns its elements.
fn store_element(owner: HeapId, position: usize, scalar: Scalar, vm: &mut VM<'_>) {
    let Some(owner) = vm.heap.read_as::<NdArray>(owner) else {
        unreachable!("a view's base is an array");
    };
    owner.get_mut(vm.heap).own_storage_mut().set(position, scalar);
}

/// An operand of an assignment, made safe to read while the target's elements are out of the heap.
enum Detached {
    Scalar(Scalar),
    /// A list or tuple converted to an array, or a copy of an array that shares the target's elements.
    Copied(Array),
    /// An array with elements of its own, read where it is.
    InPlace,
}

impl Detached {
    fn new(value: &Value, owner: HeapId, vm: &VM<'_>) -> RunResult<Self> {
        Self::try_new(value, owner, vm)?.ok_or_else(|| {
            ExcType::type_error(format_args!(
                "cannot assign a '{}' object to array elements",
                value.py_type_name(vm)
            ))
        })
    }

    /// As [`Self::new`], with `None` for a value that is not a number, an array or a sequence.
    fn try_new(value: &Value, owner: HeapId, vm: &VM<'_>) -> RunResult<Option<Self>> {
        if let Some(scalar) = scalar_from_value(value, vm)? {
            Ok(Some(Self::Scalar(scalar)))
        } else if let Some(array) = value.get_as::<NdArray>(vm.heap) {
            if value.ref_id() == Some(owner) || array.base_id() == Some(owner) {
                budget!(vm, budget, raise);
                let copy = array.view(vm.heap).copy(budget).map_err(&raise)?;
                Ok(Some(Self::Copied(copy)))
            } else {
                Ok(Some(Self::InPlace))
            }
        } else if is_sequence(value, vm) {
            let array = array_from_value(value, None, vm)?;
            Ok(Some(Self::Copied(array)))
        } else {
            Ok(None)
        }
    }

    /// The operand to read; `value` is what [`Self::new`] was given.
    fn operand<'a>(&'a self, value: &Value, vm: &'a VM<'_>) -> Operand<'a> {
        match self {
            Self::Scalar(scalar) => Operand::Scalar(*scalar),
            Self::Copied(array) => Operand::Array(array.view()),
            Self::InPlace => match value.get_as::<NdArray>(vm.heap) {
                Some(array) => Operand::Array(array.view(vm.heap)),
                None => unreachable!("an in-place operand is an array"),
            },
        }
    }
}

/// Runs `write` on the elements of the array `owner`, which are out of the heap meanwhile:
/// `write` must not read `owner` or a view of it.
fn write_elements<'h>(
    owner: HeapId,
    vm: &mut VM<'h>,
    write: impl FnOnce(&mut Storage, &VM<'h>) -> RunResult<()>,
) -> RunResult<()> {
    let Some(owner) = vm.heap.read_as::<NdArray>(owner) else {
        unreachable!("a view's base is an array");
    };
    let mut storage = mem::take(owner.get_mut(vm.heap).own_storage_mut());
    let result = write(&mut storage, vm);
    *owner.get_mut(vm.heap).own_storage_mut() = storage;
    result
}

fn binary_op<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    other: &Value,
    op: BinaryOp,
    reflected: bool,
    vm: &mut VM<'h>,
) -> RunResult<Option<Value>> {
    let Some(other) = Coerced::new(other, vm)? else {
        return Ok(None);
    };
    budget!(vm, budget, raise);
    let this = Operand::Array(this.get(vm.heap).view(vm.heap));
    let (lhs, rhs) = if reflected {
        (other.operand(), this)
    } else {
        (this, other.operand())
    };
    let result = binary(op, lhs, rhs, budget).map_err(&raise)?;
    Ok(Some(NdArray::finish(result, vm.heap)))
}

/// `a op= other`: the array keeps its identity, dtype and shape, so every name bound to it sees the result.
fn inplace_op<'h>(
    this: &mut HeapObjectRead<'h, NdArray>,
    other: &Value,
    op: BinaryOp,
    vm: &mut VM<'h>,
) -> RunResult<bool> {
    // The usual case updates the elements where they are; the rest computes a result to check and store.
    let owner = this.owner(vm);
    let Some(rhs) = Detached::try_new(other, owner, vm)? else {
        return Ok(false);
    };
    let layout = this.get(vm.heap).layout().clone();
    let mut updated = false;
    write_elements(owner, vm, |storage, vm| {
        budget!(vm, budget, raise);
        updated = binary_in_place(op, storage, &layout, rhs.operand(other, vm), budget).map_err(&raise)?;
        Ok(())
    })?;
    if updated {
        return Ok(true);
    }
    let result = {
        budget!(vm, budget, raise);
        let current = this.get(vm.heap).view(vm.heap);
        let result = binary(op, Operand::Array(current), rhs.operand(other, vm), budget).map_err(&raise)?;
        if result.view().dtype() != current.dtype() {
            return Err(ExcType::type_error(format_args!(
                "Cannot cast ufunc '{}' output from dtype('{}') to dtype('{}') with casting rule 'same_kind'",
                op.ufunc_name(),
                result.view().dtype().name(),
                current.dtype().name()
            )));
        }
        if result.view().shape() != current.shape() {
            return Err(ExcType::value_error(format_args!(
                "non-broadcastable output operand with shape {} doesn't match the broadcast shape {}",
                current.layout().compact_shape(),
                result.layout().compact_shape()
            )));
        }
        result
    };
    match this.get(vm.heap).base_id() {
        // The result has this array's shape and dtype, so its buffer replaces the old one.
        None => *this.get_mut(vm.heap).own_storage_mut() = result.into_parts().0,
        Some(base) => {
            let layout = this.get(vm.heap).layout().clone();
            write_elements(base, vm, |storage, vm| {
                budget!(vm, budget, raise);
                assign(storage, &layout, Operand::Array(result.view()), budget).map_err(&raise)
            })?;
        }
    }
    Ok(true)
}

fn unary_op<'h>(this: &HeapObjectRead<'h, NdArray>, op: UnaryOp, vm: &mut VM<'h>) -> RunResult<Value> {
    budget!(vm, budget, raise);
    let result = unary(op, this.get(vm.heap).view(vm.heap), budget).map_err(&raise)?;
    Ok(NdArray::finish(result, vm.heap))
}

/// Stores `value` on the main diagonal of the 2-D array `this`.
pub(crate) fn fill_diagonal_with<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    value: Scalar,
    vm: &mut VM<'h>,
) -> RunResult<()> {
    let layout = this.get(vm.heap).layout().clone();
    write_elements(this.owner(vm), vm, |storage, _| {
        fill_diagonal(storage, &layout, value).map_err(nd_error)
    })
}

/// `a.cumsum(axis=None)` or, with `product`, `a.cumprod(axis=None)`.
fn running<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    args: ArgValues,
    name: &'static str,
    product: bool,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let AxisArgs { axis } = AxisArgs::from_args(args, vm, name)?;
    defer_drop!(axis, vm);
    let view = this.get(vm.heap).view(vm.heap);
    let axis = optional_axis(axis, view.shape().len(), vm)?;
    budget!(vm, budget, raise);
    let totals = cumulative(view, axis, product, budget).map_err(&raise)?;
    Ok(NdArray::allocate(totals, vm.heap))
}

/// `np.dot(lhs, rhs)`: a scalar for two 1-D arrays.
pub(crate) fn dot_values(lhs: ArrayView<'_>, rhs: ArrayView<'_>, vm: &VM<'_>) -> RunResult<Value> {
    budget!(vm, budget, raise);
    let product = dot(lhs, rhs, budget).map_err(&raise)?;
    Ok(NdArray::finish(product, vm.heap))
}

/// The element of a 0-d array, for `float(a)` and `int(a)`.
fn only_element<'h>(this: &HeapObjectRead<'h, NdArray>, vm: &VM<'h>) -> RunResult<Scalar> {
    let view = this.get(vm.heap).view(vm.heap);
    match view.first() {
        Some(only) if view.shape().is_empty() => Ok(only),
        _ => Err(ExcType::type_error(
            "only 0-dimensional arrays can be converted to Python scalars",
        )),
    }
}

/// Reduces every element of `view` to one scalar.
fn reduce_all(kind: Reduce, view: ArrayView<'_>, vm: &VM<'_>) -> RunResult<Value> {
    budget!(vm, budget, raise);
    let reduced = match kind {
        Reduce::Sum => sum(view, budget),
        Reduce::Mean => mean(view, budget).map(Scalar::Float),
        Reduce::Min => min(view, budget),
        Reduce::Max => max(view, budget),
        Reduce::Prod => prod(view, budget),
        Reduce::All => all(view, budget).map(Scalar::Bool),
        Reduce::Any => any(view, budget).map(Scalar::Bool),
    };
    Ok(scalar_value(reduced.map_err(&raise)?))
}

/// The arguments of `ndarray.repeat(repeats, axis=None)`.
#[derive(FromArgs)]
#[from_args(name = "repeat", style = c_named)]
struct RepeatArgs {
    repeats: Value,
    #[from_args(default = Value::None)]
    axis: Value,
}

/// The arguments of `ndarray.take(indices, axis=None)`.
#[derive(FromArgs)]
#[from_args(name = "take", style = c_named)]
struct TakeArgs {
    indices: Value,
    #[from_args(default = Value::None)]
    axis: Value,
}

/// The arguments of `ndarray.searchsorted(v, side='left')`.
#[derive(FromArgs)]
#[from_args(name = "searchsorted", style = c_named)]
struct SearchsortedArgs {
    v: Value,
    #[from_args(default = Value::None)]
    side: Value,
}

/// The arguments of a method taking only `axis`: `(axis=None)`.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = c_named)]
struct AxisArgs {
    #[from_args(default = Value::None)]
    axis: Value,
}

/// The arguments of a reduction method: `(axis=None, *, keepdims=False)`.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = c_named)]
struct ReduceArgs {
    #[from_args(default = Value::None)]
    axis: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    keepdims: Value,
}

/// The arguments of `sort` and `argsort`: `(axis=-1)`.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = c_named)]
struct SortArgs {
    #[from_args(default = Value::Int(-1))]
    axis: Value,
}

/// `np.sort(a, axis=-1)`: a sorted copy.
pub(crate) fn sorted_copy<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let sorted = sorted_along(this, args, "sort", sort, true, vm)?;
    Ok(NdArray::allocate(sorted, vm.heap))
}

/// Runs the engine's `sort` or `argsort` along the `axis` argument: the flattened array for `None`
/// and for a 0-d array. `flatten` is whether `None` is accepted, which sorting in place does not.
fn sorted_along<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    args: ArgValues,
    name: &'static str,
    sorter: fn(ArrayView<'_>, Option<usize>, Budget<'_>) -> monty_numpy::NdResult<Array>,
    flatten: bool,
    vm: &mut VM<'h>,
) -> RunResult<Array> {
    let SortArgs { axis } = SortArgs::from_args(args, vm, name)?;
    defer_drop!(axis, vm);
    let view = this.get(vm.heap).view(vm.heap);
    let axis = match (axis, view.shape().len()) {
        (Value::None, _) if !flatten => {
            return Err(ExcType::type_error(
                "'NoneType' object cannot be interpreted as an integer",
            ));
        }
        (Value::None, _) | (_, 0) => None,
        (axis, ndim) => Some(axis_index(axis, ndim, vm)?),
    };
    budget!(vm, budget, raise);
    sorter(view, axis, budget).map_err(&raise)
}

/// The arguments of `ndarray.std` and `ndarray.var`: `(axis=None, *, ddof=0, keepdims=False)`.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = c_named)]
struct SpreadArgs {
    #[from_args(default = Value::None)]
    axis: Value,
    #[from_args(kw_only, default = Value::Int(0))]
    ddof: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    keepdims: Value,
}

/// The arguments of `ndarray.clip(min=None, max=None)`.
#[derive(FromArgs)]
#[from_args(name = "clip", style = c_named)]
struct ClipArgs {
    #[from_args(default = Value::None)]
    min: Value,
    #[from_args(default = Value::None)]
    max: Value,
}

/// The arguments of `ndarray.round(decimals=0)`.
#[derive(FromArgs)]
#[from_args(name = "round", style = c_named)]
struct RoundArgs {
    #[from_args(default = Value::Int(0))]
    decimals: Value,
}

/// An `axis` argument: `None` for the whole array, or one of an array's `ndim` axes.
pub(crate) fn optional_axis(axis: &Value, ndim: usize, vm: &VM<'_>) -> RunResult<Option<usize>> {
    match axis {
        Value::None => Ok(None),
        // A 0-d array has no axes, yet NumPy lets its only element be reduced along axis 0.
        Value::Int(0 | -1) if ndim == 0 => Ok(None),
        _ if SequenceItems::from_value(axis, vm.heap).is_some() => {
            Err(unsupported("several axes are not supported here"))
        }
        axis => axis_index(axis, ndim, vm).map(Some),
    }
}

/// An axis number, counted from the end when negative, of an array with `ndim` axes.
pub(crate) fn axis_index(axis: &Value, ndim: usize, vm: &VM<'_>) -> RunResult<usize> {
    let Value::Int(axis) = axis else {
        return Err(ExcType::type_error(format_args!(
            "'{}' object cannot be interpreted as an integer",
            axis.py_type_name(vm)
        )));
    };
    let wrapped = if *axis < 0 {
        *axis + i64::try_from(ndim).unwrap_or(i64::MAX)
    } else {
        *axis
    };
    usize::try_from(wrapped)
        .ok()
        .filter(|axis| *axis < ndim)
        .ok_or_else(|| {
            ExcType::value_error(format_args!(
                "axis {axis} is out of bounds for array of dimension {ndim}"
            ))
        })
}

/// Reduces `view` with `reduce` over `axis`: every element for `None`, else an int or a tuple of ints.
///
/// With `keepdims` the result keeps each reduced axis with length one.
pub(crate) fn reduced(
    view: ArrayView<'_>,
    axis: &Value,
    keepdims: bool,
    vm: &VM<'_>,
    reduce: impl FnOnce(ArrayView<'_>, Option<usize>, Budget<'_>) -> monty_numpy::NdResult<Array>,
) -> RunResult<Value> {
    let ndim = view.shape().len();
    let axes: SmallVec<[usize; 4]> = match SequenceItems::from_value(axis, vm.heap) {
        Some(items) if items.len() == 0 => return Err(unsupported("reducing over no axes is not supported")),
        Some(items) => items.map(|axis| axis_index(axis, ndim, vm)).collect::<RunResult<_>>()?,
        None => optional_axis(axis, ndim, vm)?.into_iter().collect(),
    };
    if (1..axes.len()).any(|at| axes[..at].contains(&axes[at])) {
        return Err(ExcType::value_error("duplicate value in 'axis'"));
    }
    budget!(vm, budget, raise);
    let result = match *axes.as_slice() {
        [] => reduce(view, None, budget),
        [axis] => reduce(view, Some(axis), budget),
        _ if axes.len() == ndim => reduce(view, None, budget),
        _ => {
            let merged = merge_axes(view, &axes, budget).map_err(&raise)?;
            reduce(merged.view(), Some(ndim - axes.len()), budget)
        }
    }
    .map_err(&raise)?;
    if keepdims {
        let kept = |(axis, dim): (usize, &usize)| {
            if axes.is_empty() || axes.contains(&axis) {
                1
            } else {
                *dim
            }
        };
        let shape = view.shape().iter().enumerate().map(kept).collect();
        let (storage, _) = result.into_parts();
        Ok(NdArray::allocate(
            Array::new(storage, Layout::contiguous(shape)),
            vm.heap,
        ))
    } else {
        Ok(NdArray::finish(result, vm.heap))
    }
}

/// Applies `kind` to the whole array or over `axis`.
pub(crate) fn reduce_whole(
    view: ArrayView<'_>,
    axis: &Value,
    keepdims: bool,
    kind: Reduce,
    vm: &VM<'_>,
) -> RunResult<Value> {
    if matches!(axis, Value::None) && !keepdims {
        reduce_all(kind, view, vm)
    } else {
        reduced(view, axis, keepdims, vm, |view, axis, budget| {
            reduce(kind, view, axis, budget)
        })
    }
}

/// A method taking `axis` and `keepdims`, which `apply` gets with the array's elements.
fn axis_method<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    args: ArgValues,
    name: &'static str,
    vm: &mut VM<'h>,
    apply: impl FnOnce(ArrayView<'_>, &Value, bool, &VM<'h>) -> RunResult<Value>,
) -> RunResult<Value> {
    let ReduceArgs { axis, keepdims } = ReduceArgs::from_args(args, vm, name)?;
    defer_drop!(axis, vm);
    defer_drop!(keepdims, vm);
    let keepdims = keepdims.py_bool_sync(vm)?;
    apply(this.get(vm.heap).view(vm.heap), axis, keepdims, vm)
}

/// A reduction method taking `axis` and `keepdims`.
fn reduce_method<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    args: ArgValues,
    name: &'static str,
    kind: Reduce,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    axis_method(this, args, name, vm, |view, axis, keepdims, vm| {
        reduce_whole(view, axis, keepdims, kind, vm)
    })
}

/// `a.std()` or `a.var()`.
fn spread_method<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    args: ArgValues,
    name: &'static str,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let SpreadArgs { axis, ddof, keepdims } = SpreadArgs::from_args(args, vm, name)?;
    defer_drop!(axis, vm);
    defer_drop!(ddof, vm);
    defer_drop!(keepdims, vm);
    let keepdims = keepdims.py_bool_sync(vm)?;
    let ddof = scalar_from_value(ddof, vm)?
        .ok_or_else(|| ExcType::type_error("ddof must be a number"))?
        .as_f64();
    let view = this.get(vm.heap).view(vm.heap);
    reduced(view, axis, keepdims, vm, |view, axis, budget| {
        variance(view, axis, ddof, name == "std", budget)
    })
}

/// `a.argmax()` or `a.argmin()`.
fn arg_method<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    args: ArgValues,
    name: &'static str,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    axis_method(this, args, name, vm, |view, axis, keepdims, vm| {
        reduced(view, axis, keepdims, vm, |view, axis, budget| {
            arg_extremum(view, axis, name == "argmax", budget)
        })
    })
}

/// `np.clip`: `view` limited to `min` and `max`, either of which may be `None`.
pub(crate) fn clip_view(view: ArrayView<'_>, min: &Value, max: &Value, vm: &VM<'_>) -> RunResult<Value> {
    let bound = |value: &Value| match value {
        Value::None => Ok(None),
        value => Coerced::array_like(value, vm).map(Some),
    };
    let (min, max) = (bound(min)?, bound(max)?);
    budget!(vm, budget, raise);
    let raised = match &min {
        Some(min) => Some(binary(BinaryOp::Maximum, Operand::Array(view), min.operand(), budget).map_err(&raise)?),
        None => None,
    };
    let clipped = match (raised, &max) {
        (raised, Some(max)) => {
            let current = raised.as_ref().map_or(view, Array::view);
            binary(BinaryOp::Minimum, Operand::Array(current), max.operand(), budget).map_err(&raise)?
        }
        (Some(raised), None) => raised,
        (None, None) => view.copy(budget).map_err(&raise)?,
    };
    Ok(NdArray::finish(clipped, vm.heap))
}

/// `a.nonzero()`: a tuple with one index array per axis.
pub(crate) fn nonzero_tuple(view: ArrayView<'_>, vm: &VM<'_>) -> RunResult<Value> {
    if view.shape().is_empty() {
        return Err(ExcType::value_error(
            "Calling nonzero on 0d arrays is not allowed. Use np.atleast_1d(scalar).nonzero() instead.",
        ));
    }
    budget!(vm, budget, raise);
    let axes = nonzero(view, budget).map_err(&raise)?;
    let items = axes.into_iter().map(|indices| NdArray::allocate(indices, vm.heap));
    Ok(Tuple::allocate(items.collect(), vm.heap))
}

/// The nested lists `ndarray.tolist()` returns.
///
/// `visited` counts rows across the whole array, so that the limits are checked however the
/// rows nest; the rows built before an error go to `unfinished` for the caller to release.
fn to_list(view: ArrayView<'_>, vm: &VM<'_>, visited: &mut usize, unfinished: &mut Vec<Value>) -> RunResult<Value> {
    match view.shape() {
        [] => Ok(view.first().map_or(Value::None, scalar_value)),
        [len] => {
            vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
            let mut items = Vec::with_capacity(*len);
            view.for_each(|scalar| items.push(scalar_value(scalar)));
            Ok(List::allocate(items, vm.heap))
        }
        [len, ..] => {
            vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
            // Only an empty array has more rows than elements: those are counted as they come.
            let mut rows = Vec::with_capacity(if view.size() == 0 { 0 } else { *len });
            let filled = (0..*len).try_for_each(|index| {
                // Rows of an empty array cost no elements, so their count is not bounded by memory.
                *visited += 1;
                vm.heap.tracker().check_memory_time_every(*visited)?;
                let index = i64::try_from(index).map_err(|_| ExcType::overflow_c_ssize_t())?;
                let layout = view.layout().index(&[IndexItem::Int(index)]).map_err(nd_error)?;
                rows.push(to_list(
                    ArrayView::new(view.storage(), &layout),
                    vm,
                    visited,
                    unfinished,
                )?);
                Ok(())
            });
            match filled {
                Ok(()) => Ok(List::allocate(rows, vm.heap)),
                Err(error) => {
                    unfinished.append(&mut rows);
                    Err(error)
                }
            }
            // drop-lint: ignore drop std::vec::Vec<value::Value> -- an error moves the rows to `unfinished`, leaving this vector empty.
        }
    }
}

pub(crate) struct PyNdArrayImpl;

// drop-lint: ignore 7 call value::Value — TODO: triage generated accessor adapters.
#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyNdArrayImpl {
    type Receiver = HeapObjectRead<'heap, NdArray>;

    #[pyget(Shape)]
    fn shape<'h>(this: &HeapObjectRead<'h, NdArray>, vm: &mut VM<'h>) -> Value {
        let dims = this.get(vm.heap).layout().shape().iter();
        let items = dims
            .map(|dim| Value::Int(i64::try_from(*dim).unwrap_or(i64::MAX)))
            .collect();
        Tuple::allocate(items, vm.heap)
    }

    #[pyget(Ndim)]
    fn ndim<'h>(this: &HeapObjectRead<'h, NdArray>, vm: &mut VM<'h>) -> Value {
        Value::Int(i64::try_from(this.get(vm.heap).layout().ndim()).unwrap_or(i64::MAX))
    }

    #[pyget(Size)]
    fn size<'h>(this: &HeapObjectRead<'h, NdArray>, vm: &mut VM<'h>) -> Value {
        Value::Int(i64::try_from(this.get(vm.heap).layout().size()).unwrap_or(i64::MAX))
    }

    #[pyget(Dtype)]
    fn dtype<'h>(this: &HeapObjectRead<'h, NdArray>, vm: &mut VM<'h>) -> Value {
        Value::allocate(NdDType(this.get(vm.heap).view(vm.heap).dtype()), vm.heap)
    }

    #[pyget(Itemsize)]
    fn itemsize<'h>(this: &HeapObjectRead<'h, NdArray>, vm: &mut VM<'h>) -> Value {
        Value::Int(i64::try_from(this.get(vm.heap).view(vm.heap).dtype().itemsize()).unwrap_or(i64::MAX))
    }

    #[pyget(Nbytes)]
    fn nbytes<'h>(this: &HeapObjectRead<'h, NdArray>, vm: &mut VM<'h>) -> Value {
        let view = this.get(vm.heap).view(vm.heap);
        Value::Int(i64::try_from(view.size().saturating_mul(view.dtype().itemsize())).unwrap_or(i64::MAX))
    }

    /// `a.T`: the axes reversed, sharing the elements.
    #[pyget(AsciiT)]
    fn transpose<'h>(this: &HeapObjectRead<'h, NdArray>, vm: &mut VM<'h>) -> Value {
        this.allocate_view(this.get(vm.heap).layout().transposed(), vm)
    }

    #[pymethod(Sum)]
    pub(crate) fn sum<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        reduce_method(this, args, "sum", Reduce::Sum, vm)
    }

    #[pymethod(Mean)]
    pub(crate) fn mean<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        reduce_method(this, args, "mean", Reduce::Mean, vm)
    }

    #[pymethod(Min)]
    pub(crate) fn min<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        reduce_method(this, args, "min", Reduce::Min, vm)
    }

    #[pymethod(Max)]
    pub(crate) fn max<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        reduce_method(this, args, "max", Reduce::Max, vm)
    }

    #[pymethod(Prod)]
    pub(crate) fn prod<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        reduce_method(this, args, "prod", Reduce::Prod, vm)
    }

    #[pymethod(All)]
    pub(crate) fn all<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        reduce_method(this, args, "all", Reduce::All, vm)
    }

    #[pymethod(NumpyAny)]
    pub(crate) fn any<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        reduce_method(this, args, "any", Reduce::Any, vm)
    }

    #[pymethod(Std)]
    pub(crate) fn std<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        spread_method(this, args, "std", vm)
    }

    #[pymethod(Var)]
    pub(crate) fn var<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        spread_method(this, args, "var", vm)
    }

    #[pymethod(Argmax)]
    pub(crate) fn argmax<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        arg_method(this, args, "argmax", vm)
    }

    #[pymethod(Argmin)]
    pub(crate) fn argmin<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        arg_method(this, args, "argmin", vm)
    }

    /// `a.cumsum(axis=None)`: the running totals in C order, or along `axis`.
    #[pymethod(Cumsum)]
    pub(crate) fn cumsum<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        running(this, args, "cumsum", false, vm)
    }

    /// `a.cumprod(axis=None)`: the running products in C order, or along `axis`.
    #[pymethod(Cumprod)]
    pub(crate) fn cumprod<'h>(
        this: &HeapObjectRead<'h, NdArray>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        running(this, args, "cumprod", true, vm)
    }

    /// `a.repeat(repeats, axis=None)`.
    #[pymethod(Repeat)]
    fn repeat<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let RepeatArgs { repeats, axis } = RepeatArgs::from_args(args, vm)?;
        defer_drop!(repeats, vm);
        defer_drop!(axis, vm);
        repeated(this.get(vm.heap).view(vm.heap), repeats, axis, vm)
    }

    /// `a.take(indices, axis=None)`.
    #[pymethod(Take)]
    fn take<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let TakeArgs { indices, axis } = TakeArgs::from_args(args, vm)?;
        defer_drop!(indices, vm);
        defer_drop!(axis, vm);
        taken(this.get(vm.heap).view(vm.heap), indices, axis, vm)
    }

    /// `a.searchsorted(v, side='left')`.
    #[pymethod(Searchsorted)]
    fn searchsorted<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let SearchsortedArgs { v, side } = SearchsortedArgs::from_args(args, vm)?;
        defer_drop!(v, vm);
        defer_drop!(side, vm);
        searched(this.get(vm.heap).view(vm.heap), v, side, vm)
    }

    /// `a.swapaxes(axis1, axis2)`: a view with the two axes exchanged.
    #[pymethod(Swapaxes)]
    fn swapaxes<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (first, second) = args.get_two_args("swapaxes", vm.heap)?;
        defer_drop!(first, vm);
        defer_drop!(second, vm);
        let layout = swapped(this.get(vm.heap).layout(), first, second, vm)?;
        Ok(this.allocate_view(layout, vm))
    }

    /// `a.trace()`: the sum of the main diagonal.
    #[pymethod(Trace)]
    fn trace<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("trace", vm.heap)?;
        budget!(vm, budget, raise);
        let total = trace(this.get(vm.heap).view(vm.heap), budget).map_err(&raise)?;
        Ok(scalar_value(total))
    }

    #[pymethod(Clip)]
    pub(crate) fn clip<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let ClipArgs { min, max } = ClipArgs::from_args(args, vm)?;
        defer_drop!(min, vm);
        defer_drop!(max, vm);
        clip_view(this.get(vm.heap).view(vm.heap), min, max, vm)
    }

    #[pymethod(Round)]
    pub(crate) fn round<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let RoundArgs { decimals } = RoundArgs::from_args(args, vm)?;
        defer_drop!(decimals, vm);
        let Value::Int(decimals) = decimals else {
            return Err(ExcType::type_error(format_args!(
                "'{}' object cannot be interpreted as an integer",
                decimals.py_type_name(vm)
            )));
        };
        let decimals = i32::try_from(*decimals).map_err(|_| ExcType::overflow_c_ssize_t())?;
        budget!(vm, budget, raise);
        let rounded = round(this.get(vm.heap).view(vm.heap), decimals, budget).map_err(&raise)?;
        Ok(NdArray::finish(rounded, vm.heap))
    }

    /// `a.sort(axis=-1)`: sorts along an axis, in place.
    #[pymethod(Sort)]
    fn sort<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let sorted = sorted_along(this, args, "sort", sort, false, vm)?;
        this.store(&sorted, vm)?;
        Ok(Value::None)
    }

    /// `a.argsort(axis=-1)`.
    #[pymethod(Argsort)]
    pub(crate) fn argsort<'h>(
        this: &HeapObjectRead<'h, NdArray>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let indices = sorted_along(this, args, "argsort", argsort, true, vm)?;
        Ok(NdArray::allocate(indices, vm.heap))
    }

    #[pymethod(Nonzero)]
    pub(crate) fn nonzero<'h>(
        this: &HeapObjectRead<'h, NdArray>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        args.check_zero_args("nonzero", vm.heap)?;
        nonzero_tuple(this.get(vm.heap).view(vm.heap), vm)
    }

    /// `a.item()`: the only element of a one-element array.
    #[pymethod(Item)]
    fn item<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("item", vm.heap)?;
        let view = this.get(vm.heap).view(vm.heap);
        match (view.size(), view.first()) {
            (1, Some(only)) => Ok(scalar_value(only)),
            _ => Err(ExcType::value_error(
                "can only convert an array of size 1 to a Python scalar",
            )),
        }
    }

    /// `a.fill(value)`: sets every element.
    #[pymethod(Fill)]
    fn fill<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_one_arg("fill", vm.heap)?;
        defer_drop!(value, vm);
        let Some(scalar) = scalar_from_value(value, vm)? else {
            return Err(ExcType::value_error("setting an array element with a sequence."));
        };
        check_storable(this, value, vm)?;
        let layout = this.get(vm.heap).layout().clone();
        write_elements(this.owner(vm), vm, |storage, vm| {
            budget!(vm, budget, raise);
            assign(storage, &layout, Operand::Scalar(scalar), budget).map_err(&raise)
        })?;
        Ok(Value::None)
    }

    /// `a.ravel()`: the elements as one axis, shared when they are already in order.
    #[pymethod(Ravel)]
    pub(crate) fn ravel<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("ravel", vm.heap)?;
        let size = this.get(vm.heap).layout().size();
        reshaped(this, Dims::from_slice(&[size]), vm)
    }

    /// `a.flatten()`: a copy of the elements as one axis.
    #[pymethod(Flatten)]
    fn flatten<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("flatten", vm.heap)?;
        budget!(vm, budget, raise);
        let view = this.get(vm.heap).view(vm.heap);
        let flat = view.reshape(Dims::from_slice(&[view.size()]), budget).map_err(&raise)?;
        Ok(NdArray::allocate(flat, vm.heap))
    }

    /// `a.transpose()`, `a.transpose(1, 0)` or `a.transpose((1, 0))`: a view with the axes reordered.
    #[pymethod(Transpose)]
    pub(crate) fn transpose_axes<'h>(
        this: &HeapObjectRead<'h, NdArray>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let axes = args.into_pos_only("transpose", vm.heap)?;
        defer_drop!(axes, vm);
        let layout = this.get(vm.heap).layout();
        let ndim = layout.ndim();
        let axis = |item: &Value| axis_index(item, ndim, vm);
        let sequence = match axes.as_slice() {
            [single] => SequenceItems::from_value(single, vm.heap),
            _ => None,
        };
        let given = sequence.map_or(axes.as_slice().len(), SequenceItems::len);
        let reversed = matches!(axes.as_slice(), [] | [Value::None]);
        if !reversed && given != ndim {
            return Err(ExcType::value_error("axes don't match array"));
        }
        let order: SmallVec<[usize; 4]> = match sequence {
            _ if reversed => (0..ndim).rev().collect(),
            Some(items) => items.map(axis).collect::<RunResult<_>>()?,
            None => axes.as_slice().iter().map(axis).collect::<RunResult<_>>()?,
        };
        if (0..ndim).any(|axis| !order.contains(&axis)) {
            Err(ExcType::value_error("repeated axis in transpose"))
        } else {
            Ok(this.allocate_view(layout.permuted(&order), vm))
        }
    }

    /// `a.squeeze()`: a view without the axes of length one.
    #[pymethod(Squeeze)]
    pub(crate) fn squeeze<'h>(
        this: &HeapObjectRead<'h, NdArray>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let AxisArgs { axis } = AxisArgs::from_args(args, vm, "squeeze")?;
        defer_drop!(axis, vm);
        let layout = this.get(vm.heap).layout();
        let layout = match optional_axis(axis, layout.ndim(), vm)? {
            None => layout.squeezed(),
            Some(axis) if layout.shape()[axis] == 1 => layout.pick(axis, 0),
            Some(_) => {
                return Err(ExcType::value_error(
                    "cannot select an axis to squeeze out which has size not equal to one",
                ));
            }
        };
        Ok(this.allocate_view(layout, vm))
    }

    #[pymethod(Tolist)]
    fn tolist<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("tolist", vm.heap)?;
        let mut unfinished = vec![];
        let list = to_list(this.get(vm.heap).view(vm.heap), vm, &mut 0, &mut unfinished);
        unfinished.drop_with(vm);
        list
    }

    #[pymethod(Copy)]
    pub(crate) fn copy<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("copy", vm.heap)?;
        this.allocate_copy(vm)
    }

    #[pymethod(Astype)]
    fn astype<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let dtype = args.get_one_arg("astype", vm.heap)?;
        defer_drop!(dtype, vm);
        let dtype = dtype_from_value(dtype, vm)?.unwrap_or(DType::Float64);
        budget!(vm, budget, raise);
        let view = this.get(vm.heap).view(vm.heap);
        let converted = view.cast(dtype, budget).map_err(&raise)?;
        Ok(NdArray::allocate(converted, vm.heap))
    }

    /// `a.reshape(2, 3)` or `a.reshape((2, 3))`; one dimension may be `-1`.
    #[pymethod(Reshape)]
    pub(crate) fn reshape<'h>(
        this: &HeapObjectRead<'h, NdArray>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let dims = args.into_pos_only("reshape", vm.heap)?;
        defer_drop!(dims, vm);
        let dim = |item: &Value| match item {
            Value::Int(dim) => Some(*dim),
            _ => None,
        };
        let sequence = match dims.as_slice() {
            [single] => SequenceItems::from_value(single, vm.heap),
            _ => None,
        };
        match sequence {
            Some(items) => reshape_to(this, items.map(dim), vm),
            None => reshape_to(this, dims.as_slice().iter().map(dim), vm),
        }
    }

    #[pymethod(Dot)]
    fn dot<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("dot", vm.heap)?;
        defer_drop!(other, vm);
        let other = Coerced::array_like(other, vm)?;
        other.with_view(vm, |other| dot_values(this.get(vm.heap).view(vm.heap), other, vm))
    }
}

/// Reshapes to the `requested` dimensions, inferring one `-1`; `None` is a dimension that is not an int.
fn reshape_to<'h>(
    this: &HeapObjectRead<'h, NdArray>,
    requested: impl Iterator<Item = Option<i64>>,
    vm: &VM<'h>,
) -> RunResult<Value> {
    let array = this.get(vm.heap);
    let size = array.layout().size();
    let mut inferred = None;
    let mut known = 1_usize;
    let mut dims = Dims::new();
    for (axis, item) in requested.enumerate() {
        match item {
            // NumPy reads any negative dimension as the unknown one.
            Some(..0) if inferred.is_none() => inferred = Some(axis),
            Some(..0) => return Err(ExcType::value_error("can only specify one unknown dimension")),
            Some(dim) => {
                // A dimension past `usize` (on 32-bit targets) can match no array.
                let dim = usize::try_from(dim).unwrap_or(usize::MAX);
                known = known.saturating_mul(dim);
                dims.push(dim);
                continue;
            }
            None => {
                return Err(ExcType::type_error(
                    "expected a sequence of integers or a single integer",
                ));
            }
        }
        dims.push(0);
    }
    if let Some(axis) = inferred {
        if known == 0 || !size.is_multiple_of(known) {
            let mut requested = String::from("(");
            for (index, dim) in dims.iter().enumerate() {
                let _ = if index == axis {
                    write!(requested, "newaxis")
                } else {
                    write!(requested, "{dim}")
                };
                requested.push_str(if dims.len() == 1 || index + 1 < dims.len() {
                    ","
                } else {
                    ""
                });
            }
            requested.push(')');
            return Err(ExcType::value_error(format_args!(
                "cannot reshape array of size {size} into shape {requested}"
            )));
        }
        dims[axis] = size / known;
    }
    reshaped(this, dims, vm)
}

/// The array with shape `dims`: a view when the elements are already in order, otherwise a copy.
fn reshaped<'h>(this: &HeapObjectRead<'h, NdArray>, dims: Dims, vm: &VM<'h>) -> RunResult<Value> {
    let array = this.get(vm.heap);
    if let Some(layout) = array.layout().reshaped(dims.clone()) {
        Ok(this.allocate_view(layout, vm))
    } else {
        budget!(vm, budget, raise);
        let copy = array.view(vm.heap).reshape(dims, budget).map_err(&raise)?;
        Ok(NdArray::allocate(copy, vm.heap))
    }
}

/// A `numpy.dtype` object, as `a.dtype` returns.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct NdDType(pub(crate) DType);

impl NdDType {
    /// `np.dtype(spec)`.
    pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let spec = args.get_one_arg("dtype", vm.heap)?;
        defer_drop!(spec, vm);
        match dtype_from_value(spec, vm)? {
            Some(dtype) => Ok(Value::allocate(Self(dtype), vm.heap)),
            None => Ok(Value::allocate(Self(DType::Float64), vm.heap)),
        }
    }
}

impl HeapItem for NdDType {
    fn py_dec_ref_ids(&mut self, _: &mut Vec<HeapId>) {}
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, NdDType> {
    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::NdDType.into()
    }

    /// Equal to the same dtype however it is spelled: `np.float64`, `float` or `'float64'`.
    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let this = self.get(vm.heap).0;
        Ok(match dtype_from_value(other, vm) {
            Ok(Some(other)) => Some(this == other),
            Ok(None) => Some(false),
            Err(error) => {
                error.drop_with(vm);
                Some(false)
            }
        })
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(hash_python_str(self.get(vm.heap).0.name())))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        Ok(write!(f, "dtype('{}')", self.get(vm.heap).0.name())?)
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        Ok(Value::from_str(self.get(vm.heap).0.name(), vm.heap))
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let dtype = self.get(vm.heap).0;
        let value = match attr.static_string(vm) {
            Some(StaticStrings::Name) => Value::from_str(dtype.name(), vm.heap),
            Some(StaticStrings::Kind) => Value::from_str(dtype.kind().to_string(), vm.heap),
            Some(StaticStrings::Itemsize) => Value::Int(i64::try_from(dtype.itemsize()).unwrap_or(i64::MAX)),
            _ => return Ok(None),
        };
        Ok(Some(CallResult::Value(value)))
    }
}

/// `np.float64(x)`, `np.int64(x)` and `np.bool_(x)`: for now these return Python scalars.
pub(crate) fn scalar_type_init(ty: Type, vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let builtin = match ty {
        Type::NpFloat64 => Type::Float,
        Type::NpInt64 => Type::Int,
        _ => Type::Bool,
    };
    let value = match builtin.def().ctor {
        Constructor::Value(ctor) => ctor(vm, args),
        Constructor::Typed(ctor) => ctor(builtin, vm, args),
        _ => {
            args.drop_with(vm);
            Err(ExcType::type_error("cannot create a numpy scalar"))
        }
    }?;
    if value.as_long_int(vm).is_some() {
        value.drop_with(vm);
        Err(ExcType::overflow_error("Python int too large to convert to C long"))
    } else {
        Ok(value)
    }
}
