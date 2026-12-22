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
    Array, ArrayBuilder, ArrayView, BinaryOp, Budget, CompareOp, DType, Dims, FormatStyle, IndexItem, Layout, NdError,
    Operand, Reduce, Scalar, Storage, UnaryOp, assign, assign_where, binary, binary_in_place, compare, dot, filter,
    format_array, max, mean, min, reduce_axis, sum, unary,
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
    py_attrs::PyAttrs,
    string_builder::StringBuilder,
    types::{
        LazyHeapSet, List, PyTrait, Slice, Tuple, Type, TypeRef, iter::SequenceIterator, native::Constructor,
        sequence::SequenceItems, str::PyStr,
    },
    value::{VALUE_SIZE, Value},
};

/// Nesting deeper than this is rejected when building an array, as NumPy does.
const MAX_DIMS: usize = 64;

/// Binds `$budget` to an engine [`Budget`] backed by the VM's resource tracker, and
/// `$raise` to the conversion of an engine error into the Python exception to raise.
///
/// The tracker's error is kept when it refuses an allocation: by the time the engine has
/// unwound, its temporaries are freed and asking again could succeed.
macro_rules! budget {
    ($vm:expr, $budget:ident, $raise:ident) => {
        let tracker = $vm.heap.tracker();
        let refused = std::cell::Cell::new(None);
        let allow = |bytes: usize| match tracker.check_allocation(bytes) {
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
    fn allocate_view(&self, layout: Layout, vm: &VM<'h>) -> Value {
        let base = self.owner(vm);
        vm.heap.inc_ref(base);
        let data = Data::Base(base);
        Value::allocate(NdArray { data, layout }, vm.heap)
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
        } else if SequenceItems::from_value(value, vm.heap).is_some() {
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

/// `np.array(value, dtype)`: builds an array from numbers and nested lists, tuples or arrays.
pub(crate) fn array_from_value(value: &Value, dtype: Option<DType>, vm: &VM<'_>) -> RunResult<Array> {
    budget!(vm, budget, raise);
    if let Some(existing) = value.get_as::<NdArray>(vm.heap) {
        let view = existing.view(vm.heap);
        return view.cast(dtype.unwrap_or(view.dtype()), budget).map_err(&raise);
    }
    let mut shape = Dims::new();
    discover_shape(value, &mut shape, vm)?;
    let mut builder = ArrayBuilder::default();
    collect_elements(value, &shape, &mut builder, budget, &raise, vm)?;
    builder.finish(shape, dtype, budget).map_err(&raise)
}

/// Follows first elements down the nesting to find the shape `value` should have.
fn discover_shape(value: &Value, shape: &mut Dims, vm: &VM<'_>) -> RunResult<()> {
    if let Some(array) = value.get_as::<NdArray>(vm.heap) {
        shape.extend_from_slice(array.layout().shape());
        Ok(())
    } else if let Some(items) = SequenceItems::from_value(value, vm.heap) {
        if shape.len() == MAX_DIMS {
            return Err(ExcType::value_error("too many dimensions 'array'"));
        }
        shape.push(items.len());
        if items.len() == 0 {
            Ok(())
        } else {
            items.map_item(0, |first| discover_shape(first, shape, vm))
        }
    } else {
        Ok(())
    }
}

/// Appends the elements under `value`, which must match the remaining `shape`.
fn collect_elements(
    value: &Value,
    shape: &[usize],
    builder: &mut ArrayBuilder,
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
    } else if let Some(items) = SequenceItems::from_value(value, vm.heap) {
        let Some((len, rest)) = shape.split_first() else {
            return Err(inhomogeneous());
        };
        if items.len() != *len {
            return Err(inhomogeneous());
        }
        (0..items.len()).try_for_each(|index| {
            items.map_item(index, |item| collect_elements(item, rest, builder, budget, raise, vm))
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
    let dim = |value: &Value| match value {
        Value::Int(len) => {
            usize::try_from(*len).map_err(|_| ExcType::value_error("negative dimensions are not allowed"))
        }
        other => Err(ExcType::type_error(format_args!(
            "'{}' object cannot be interpreted as an integer",
            other.py_type_name(vm)
        ))),
    };
    match SequenceItems::from_value(value, vm.heap) {
        Some(items) => items.map(dim).collect(),
        None => dim(value).map(|len| Dims::from_slice(&[len])),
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
        let array = self.get(vm.heap);
        if let Value::Int(index) = key
            && let Some(position) = array.layout().element(*index).map_err(nd_error)?
        {
            return Ok(scalar_value(array.storage(vm.heap).get(position)));
        }
        if let Some(mask) = mask_key(key, vm)? {
            budget!(vm, budget, raise);
            let selected = filter(array.view(vm.heap), mask.view(vm.heap), budget).map_err(&raise)?;
            Ok(NdArray::allocate(selected, vm.heap))
        } else {
            let layout = array.layout().index(&basic_key(key, vm)?).map_err(nd_error)?;
            // An index that leaves no axes selects one element.
            Ok(match ArrayView::new(array.storage(vm.heap), &layout).first() {
                Some(only) if layout.ndim() == 0 => scalar_value(only),
                _ => self.allocate_view(layout, vm),
            })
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

/// The array of a boolean-mask index such as `a[a > 0]`; `None` for a basic index.
fn mask_key<'a>(key: &Value, vm: &'a VM<'_>) -> RunResult<Option<&'a NdArray>> {
    match key.get_as::<NdArray>(vm.heap) {
        Some(mask) if mask.view(vm.heap).dtype() == DType::Bool => Ok(Some(mask)),
        Some(_) => Err(unsupported("indexing with an integer array is not supported")),
        None if key.get_as::<List>(vm.heap).is_some() => Err(unsupported("indexing with a list is not supported")),
        None => Ok(None),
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
    let owner = this.owner(vm);
    // One number into one element of a 1-D array is the body of a loop over indices.
    if let (Value::Int(index), Value::Int(_) | Value::Float(_) | Value::Bool(_)) = (key, value)
        && let Some(position) = this.get(vm.heap).layout().element(*index).map_err(nd_error)?
        && let Some(scalar) = scalar_from_value(value, vm)?
    {
        store_element(owner, position, scalar, vm);
        return Ok(());
    }
    if mask_key(key, vm)?.is_some() {
        let layout = this.get(vm.heap).layout().clone();
        let (mask, source) = (Detached::new(key, owner, vm)?, Detached::new(value, owner, vm)?);
        write_elements(owner, vm, |storage, vm| {
            budget!(vm, budget, raise);
            match mask.operand(key, vm) {
                Operand::Array(mask) => assign_where(storage, &layout, mask, source.operand(value, vm), budget),
                Operand::Scalar(_) => unreachable!("a mask is an array"),
            }
            .map_err(&raise)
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
        } else if SequenceItems::from_value(value, vm.heap).is_some() {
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
        let Some(other) = Coerced::new(other, vm)? else {
            return Ok(false);
        };
        budget!(vm, budget, raise);
        let current = this.get(vm.heap).view(vm.heap);
        let result = binary(op, Operand::Array(current), other.operand(), budget).map_err(&raise)?;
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

/// `np.dot(lhs, rhs)` for two 1-D arrays.
pub(crate) fn dot_values(lhs: ArrayView<'_>, rhs: ArrayView<'_>, vm: &VM<'_>) -> RunResult<Value> {
    budget!(vm, budget, raise);
    let product = dot(lhs, rhs, budget).map_err(&raise)?;
    Ok(scalar_value(product))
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

/// A whole-array reduction, shared by the `ndarray` methods and the module functions.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Reduction {
    Sum,
    Mean,
    Min,
    Max,
}

impl Reduction {
    fn kind(self) -> Reduce {
        match self {
            Self::Sum => Reduce::Sum,
            Self::Mean => Reduce::Mean,
            Self::Min => Reduce::Min,
            Self::Max => Reduce::Max,
        }
    }

    pub(crate) fn apply(self, view: ArrayView<'_>, vm: &VM<'_>) -> RunResult<Value> {
        budget!(vm, budget, raise);
        let reduced = match self {
            Self::Sum => sum(view, budget),
            Self::Mean => mean(view, budget).map(Scalar::Float),
            Self::Min => min(view, budget),
            Self::Max => max(view, budget),
        };
        Ok(scalar_value(reduced.map_err(&raise)?))
    }
}

/// Declares the `FromArgs` struct of one reduction method, so an argument error names it.
macro_rules! reduction_args {
    ($name:ident, $method:literal) => {
        #[doc = concat!("The arguments of `ndarray.", $method, "(axis=None)`.")]
        #[derive(FromArgs)]
        #[from_args(name = $method, style = c_named)]
        struct $name {
            #[from_args(default = Value::None)]
            axis: Value,
        }
    };
}

reduction_args!(SumArgs, "sum");
reduction_args!(MeanArgs, "mean");
reduction_args!(MinArgs, "min");
reduction_args!(MaxArgs, "max");

/// Applies `reduction` to the whole array, or along `axis` when it is an int.
pub(crate) fn reduce_whole(view: ArrayView<'_>, axis: &Value, reduction: Reduction, vm: &VM<'_>) -> RunResult<Value> {
    let ndim = view.shape().len();
    match axis {
        Value::None => reduction.apply(view, vm),
        // A 0-d array has no axes, yet NumPy lets its only element be reduced along axis 0.
        Value::Int(0 | -1) if ndim == 0 => reduction.apply(view, vm),
        Value::Int(axis) => {
            let wrapped = if *axis < 0 {
                *axis + i64::try_from(ndim).unwrap_or(i64::MAX)
            } else {
                *axis
            };
            let Some(axis) = usize::try_from(wrapped).ok().filter(|axis| *axis < ndim) else {
                return Err(ExcType::value_error(format_args!(
                    "axis {axis} is out of bounds for array of dimension {ndim}"
                )));
            };
            budget!(vm, budget, raise);
            let reduced = reduce_axis(reduction.kind(), view, axis, budget).map_err(&raise)?;
            Ok(NdArray::finish(reduced, vm.heap))
        }
        _ if SequenceItems::from_value(axis, vm.heap).is_some() => {
            Err(unsupported("reducing over several axes is not supported"))
        }
        other => Err(ExcType::type_error(format_args!(
            "'{}' object cannot be interpreted as an integer",
            other.py_type_name(vm)
        ))),
    }
}

/// The nested lists `ndarray.tolist()` returns.
fn to_list(view: ArrayView<'_>, vm: &VM<'_>) -> RunResult<Value> {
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
            let mut rows = Vec::with_capacity(*len);
            for index in 0..*len {
                let index = i64::try_from(index).map_err(|_| ExcType::overflow_c_ssize_t())?;
                let layout = view.layout().index(&[IndexItem::Int(index)]).map_err(nd_error)?;
                rows.push(to_list(ArrayView::new(view.storage(), &layout), vm)?);
            }
            Ok(List::allocate(rows, vm.heap))
            // drop-lint: ignore drop std::vec::Vec<value::Value> -- only a resource error, which is terminal, leaves rows unreleased.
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
    fn sum<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let SumArgs { axis } = SumArgs::from_args(args, vm)?;
        defer_drop!(axis, vm);
        reduce_whole(this.get(vm.heap).view(vm.heap), axis, Reduction::Sum, vm)
    }

    #[pymethod(Mean)]
    fn mean<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let MeanArgs { axis } = MeanArgs::from_args(args, vm)?;
        defer_drop!(axis, vm);
        reduce_whole(this.get(vm.heap).view(vm.heap), axis, Reduction::Mean, vm)
    }

    #[pymethod(Min)]
    fn min<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let MinArgs { axis } = MinArgs::from_args(args, vm)?;
        defer_drop!(axis, vm);
        reduce_whole(this.get(vm.heap).view(vm.heap), axis, Reduction::Min, vm)
    }

    #[pymethod(Max)]
    fn max<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let MaxArgs { axis } = MaxArgs::from_args(args, vm)?;
        defer_drop!(axis, vm);
        reduce_whole(this.get(vm.heap).view(vm.heap), axis, Reduction::Max, vm)
    }

    #[pymethod(Tolist)]
    fn tolist<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("tolist", vm.heap)?;
        to_list(this.get(vm.heap).view(vm.heap), vm)
    }

    #[pymethod(Copy)]
    fn copy<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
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
    fn reshape<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let dims = args.into_pos_only("reshape", vm.heap)?;
        defer_drop!(dims, vm);
        let requested: &[Value] = match dims.as_slice() {
            [single] => match SequenceItems::from_value(single, vm.heap) {
                Some(_) => return reshape_to(this, single, vm),
                None => dims.as_slice(),
            },
            all => all,
        };
        let shape = Tuple::allocate(
            requested.iter().map(|dim| dim.clone_with_heap(vm.heap)).collect(),
            vm.heap,
        );
        defer_drop!(shape, vm);
        reshape_to(this, shape, vm)
    }

    #[pymethod(Dot)]
    fn dot<'h>(this: &HeapObjectRead<'h, NdArray>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let other = args.get_one_arg("dot", vm.heap)?;
        defer_drop!(other, vm);
        let other = Coerced::array_like(other, vm)?;
        other.with_view(vm, |other| dot_values(this.get(vm.heap).view(vm.heap), other, vm))
    }
}

/// Reshapes to the tuple or list `shape`, inferring one `-1` dimension.
fn reshape_to<'h>(this: &HeapObjectRead<'h, NdArray>, shape: &Value, vm: &VM<'h>) -> RunResult<Value> {
    let array = this.get(vm.heap);
    let size = array.layout().size();
    let mut inferred = None;
    let mut known = 1_usize;
    let mut dims = Dims::new();
    let items = SequenceItems::from_value(shape, vm.heap)
        .ok_or_else(|| ExcType::type_error("expected a sequence of integers"))?;
    let dim = |item: &Value| match item {
        Value::Int(dim) => Some(*dim),
        _ => None,
    };
    for (axis, item) in items.map(dim).enumerate() {
        match item {
            Some(-1) if inferred.is_none() => inferred = Some(axis),
            Some(-1) => return Err(ExcType::value_error("can only specify one unknown dimension")),
            Some(dim) => {
                let dim = usize::try_from(dim).map_err(|_| ExcType::value_error("negative dimensions not allowed"))?;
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
    budget!(vm, budget, raise);
    // Elements that are already in order are shared; otherwise the result is a copy.
    let shared = match Layout::checked_size(&dims) {
        Ok(requested) if requested == size => array.layout().reshaped(dims.clone()),
        _ => None,
    };
    if let Some(layout) = shared {
        Ok(this.allocate_view(layout, vm))
    } else {
        let reshaped = array.view(vm.heap).reshape(dims, budget).map_err(&raise)?;
        Ok(NdArray::allocate(reshaped, vm.heap))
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
    match builtin.def().ctor {
        Constructor::Value(ctor) => ctor(vm, args),
        Constructor::Typed(ctor) => ctor(builtin, vm, args),
        _ => {
            args.drop_with(vm);
            Err(ExcType::type_error("cannot create a numpy scalar"))
        }
    }
}
