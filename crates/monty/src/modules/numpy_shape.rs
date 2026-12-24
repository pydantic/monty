//! The `numpy` functions that rearrange, join and split arrays.

use monty_numpy::{
    Array, ArrayView, BinaryOp, DType, Dims, IndexItem, Layout, MAX_DIMS, NdResult, Operand, Scalar, binary,
    concatenate, cross, delete, diag, diff, linspace, meshgrid, outer, pad, repeat, roll, take_along, tile, trace,
    triangle,
};
use smallvec::SmallVec;

use super::numpy::array_args;
use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::HeapObjectRead,
    types::{
        List, PyTrait, Tuple,
        ndarray::{
            ArrayArg, NdArray, as_array, axis_index, budget, dimension, nd_error, optional_axis, scalar_from_value,
            scalar_value, shape_from_value, unsupported,
        },
        sequence::SequenceItems,
    },
    value::Value,
};

/// Declares the arguments of a function NumPy defines in Python, whose argument errors read as a `def`'s.
macro_rules! arguments {
    ($name:ident, $function:literal, ($($required:ident),*) $(, $optional:ident = $default:expr)*) => {
        #[derive(FromArgs)]
        #[from_args(name = $function, style = def)]
        pub(super) struct $name {
            $(pub(super) $required: Value,)*
            $(#[from_args(default = $default)] pub(super) $optional: Value,)*
        }
    };
}
pub(super) use arguments;

/// An int argument, as NumPy's `operator.index` reads it.
pub(super) fn int_of(value: &Value, vm: &VM<'_>) -> RunResult<i64> {
    match value {
        Value::Int(value) => Ok(*value),
        Value::Bool(value) => Ok(i64::from(*value)),
        other => Err(ExcType::type_error(format_args!(
            "'{}' object cannot be interpreted as an integer",
            other.py_type_name(vm)
        ))),
    }
}

/// The slice `start:stop` of an index key.
fn slice(start: Option<i64>, stop: Option<i64>) -> IndexItem {
    IndexItem::Slice {
        start,
        stop,
        step: None,
    }
}

/// The views of `value` as an array that `layouts` selects, given its own layout.
fn views_of<'h>(
    value: &Value,
    vm: &mut VM<'h>,
    layouts: impl FnOnce(&Layout, &VM<'h>) -> RunResult<Vec<Layout>>,
) -> RunResult<Vec<Value>> {
    let array = as_array(value, vm)?;
    defer_drop!(array, vm);
    let Some(this) = array.read_as::<NdArray>(vm.heap) else {
        unreachable!("as_array returns an array");
    };
    let this: HeapObjectRead<'h, NdArray> = this;
    let layouts = layouts(this.get(vm.heap).layout(), vm)?;
    Ok(layouts
        .into_iter()
        .map(|layout| this.allocate_view(layout, vm))
        .collect())
}

/// One view of `value` as an array, through the layout `relayout` derives from its own.
fn view_of<'h>(
    value: &Value,
    vm: &mut VM<'h>,
    relayout: impl FnOnce(&Layout, &VM<'h>) -> RunResult<Layout>,
) -> RunResult<Value> {
    let array = as_array(value, vm)?;
    defer_drop!(array, vm);
    let Some(this) = array.read_as::<NdArray>(vm.heap) else {
        unreachable!("as_array returns an array");
    };
    let this: HeapObjectRead<'h, NdArray> = this;
    let layout = relayout(this.get(vm.heap).layout(), vm)?;
    Ok(this.allocate_view(layout, vm))
}

/// How `np.stack` and its relatives give each array the axis they join along.
#[derive(Clone, Copy)]
enum Stack {
    /// `np.stack`: a new axis at this position.
    New(i64),
    /// `np.column_stack`: 1-D arrays become columns.
    Columns,
    /// `np.dstack`: arrays get three axes and are joined along the last.
    Depth,
}

/// Joins `arrays` after reshaping each as `how` says.
fn stack(arrays: &Value, how: Stack, vm: &VM<'_>) -> RunResult<Value> {
    let arrays = array_args(arrays, vm)?;
    let Some(first) = arrays.first() else {
        return Err(ExcType::value_error("need at least one array to stack"));
    };
    let ndim = first.view().shape().len();
    let axis = match how {
        Stack::New(axis) => {
            if arrays.iter().any(|array| array.view().shape() != first.view().shape()) {
                return Err(ExcType::value_error("all input arrays must have the same shape"));
            }
            axis_index(&Value::Int(axis), ndim + 1, vm)?
        }
        Stack::Columns => 1,
        Stack::Depth => 2,
    };
    let key = |view: &ArrayView<'_>| -> Vec<IndexItem> {
        match (how, view.shape().len()) {
            (Stack::New(_), _) => {
                let mut key = vec![slice(None, None); axis];
                key.push(IndexItem::NewAxis);
                key
            }
            (Stack::Columns, 0) => vec![IndexItem::NewAxis, IndexItem::NewAxis],
            (Stack::Columns, 1) => vec![IndexItem::Ellipsis, IndexItem::NewAxis],
            (Stack::Depth, 0) => vec![IndexItem::NewAxis; 3],
            (Stack::Depth, 1) => vec![IndexItem::NewAxis, IndexItem::Ellipsis, IndexItem::NewAxis],
            (Stack::Depth, 2) => vec![IndexItem::Ellipsis, IndexItem::NewAxis],
            _ => vec![IndexItem::Ellipsis],
        }
    };
    let layouts: Vec<Layout> = arrays
        .iter()
        .map(|array| array.view().layout().index(&key(&array.view())))
        .collect::<NdResult<_>>()
        .map_err(nd_error)?;
    let views: Vec<ArrayView<'_>> = arrays
        .iter()
        .zip(&layouts)
        .map(|(array, layout)| ArrayView::new(array.view().storage(), layout))
        .collect();
    budget!(vm, budget, raise);
    let joined = concatenate(&views, axis, budget).map_err(&raise)?;
    Ok(NdArray::allocate(joined, vm.heap))
}

arguments!(StackArgs, "stack", (arrays), axis = Value::Int(0));

/// `np.stack(arrays, axis=0)`: the arrays joined along a new axis.
pub(super) fn call_stack(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let StackArgs { arrays, axis } = StackArgs::from_args(args, vm)?;
    defer_drop!(arrays, vm);
    defer_drop!(axis, vm);
    let axis = int_of(axis, vm)?;
    stack(arrays, Stack::New(axis), vm)
}

/// `np.column_stack(tup)` and, with `depth`, `np.dstack(tup)`.
pub(super) fn call_stack_as(vm: &mut VM<'_>, args: ArgValues, name: &str, depth: bool) -> RunResult<Value> {
    let arrays = args.get_one_arg(name, vm.heap)?;
    defer_drop!(arrays, vm);
    stack(arrays, if depth { Stack::Depth } else { Stack::Columns }, vm)
}

arguments!(ExpandDimsArgs, "expand_dims", (a, axis));

/// `np.expand_dims(a, axis)`: a view with a new axis of length one at `axis`.
pub(super) fn call_expand_dims(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ExpandDimsArgs { a, axis } = ExpandDimsArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(axis, vm);
    if SequenceItems::from_value(axis, vm.heap).is_some() {
        return Err(unsupported("expand_dims with several axes is not supported"));
    }
    view_of(a, vm, |layout, vm| {
        let axis = axis_index(axis, layout.ndim() + 1, vm)?;
        let mut key = vec![slice(None, None); axis];
        key.push(IndexItem::NewAxis);
        layout.index(&key).map_err(nd_error)
    })
}

arguments!(SwapaxesArgs, "swapaxes", (a, axis1, axis2));

/// `np.swapaxes(a, axis1, axis2)`: a view with the two axes exchanged.
pub(super) fn call_swapaxes(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let SwapaxesArgs { a, axis1, axis2 } = SwapaxesArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(axis1, vm);
    defer_drop!(axis2, vm);
    view_of(a, vm, |layout, vm| swapped(layout, axis1, axis2, vm))
}

/// `layout` with two of its axes exchanged.
pub(crate) fn swapped(layout: &Layout, first: &Value, second: &Value, vm: &VM<'_>) -> RunResult<Layout> {
    let ndim = layout.ndim();
    let (first, second) = (axis_index(first, ndim, vm)?, axis_index(second, ndim, vm)?);
    let mut order: SmallVec<[usize; 4]> = (0..ndim).collect();
    order.swap(first, second);
    Ok(layout.permuted(&order))
}

arguments!(FlipArgs, "flip", (m), axis = Value::None);

/// `np.flip(m, axis=None)`: a view reversed along `axis`, or along every axis.
pub(super) fn call_flip(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let FlipArgs { m, axis } = FlipArgs::from_args(args, vm)?;
    defer_drop!(m, vm);
    defer_drop!(axis, vm);
    view_of(m, vm, |layout, vm| {
        let axis = optional_axis(axis, layout.ndim(), vm)?;
        Ok(flipped(layout, axis))
    })
}

/// `np.flipud(m)` and `np.fliplr(m)`: a view reversed along the first or second axis.
pub(super) fn call_flip_axis(vm: &mut VM<'_>, args: ArgValues, name: &str, axis: usize) -> RunResult<Value> {
    let m = args.get_one_arg(name, vm.heap)?;
    defer_drop!(m, vm);
    view_of(m, vm, |layout, _| {
        if layout.ndim() > axis {
            Ok(flipped(layout, Some(axis)))
        } else {
            Err(ExcType::value_error(format_args!("Input must be >= {}-d.", axis + 1)))
        }
    })
}

/// `layout` reversed along `axis`, or along every axis.
fn flipped(layout: &Layout, axis: Option<usize>) -> Layout {
    let reversed = IndexItem::Slice {
        start: None,
        stop: None,
        step: Some(-1),
    };
    let key: Vec<IndexItem> = (0..layout.ndim())
        .map(|index| {
            if axis.is_none_or(|axis| axis == index) {
                reversed
            } else {
                slice(None, None)
            }
        })
        .collect();
    layout.index(&key).unwrap_or_else(|_| layout.clone())
}

arguments!(RepeatArgs, "repeat", (a, repeats), axis = Value::None);

/// `np.repeat(a, repeats, axis=None)` for an int `repeats`.
pub(super) fn call_repeat(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let RepeatArgs { a, repeats, axis } = RepeatArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(repeats, vm);
    defer_drop!(axis, vm);
    repeated(ArrayArg::new(a, vm)?.view(), repeats, axis, vm)
}

/// `view` with each element repeated `repeats` times.
pub(crate) fn repeated(view: ArrayView<'_>, repeats: &Value, axis: &Value, vm: &VM<'_>) -> RunResult<Value> {
    if SequenceItems::from_value(repeats, vm.heap).is_some() || repeats.get_as::<NdArray>(vm.heap).is_some() {
        return Err(unsupported("repeat with a count for each element is not supported"));
    }
    let count = usize::try_from(int_of(repeats, vm)?)
        .map_err(|_| ExcType::value_error("negative dimensions are not allowed"))?;
    let axis = optional_axis(axis, view.shape().len(), vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(
        repeat(view, count, axis, budget).map_err(&raise)?,
        vm.heap,
    ))
}

/// `np.tile(A, reps)`: the array laid out `reps` times.
pub(super) fn call_tile(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (a, reps) = args.get_two_args("tile", vm.heap)?;
    defer_drop!(a, vm);
    defer_drop!(reps, vm);
    let reps = shape_from_value(reps, vm)?;
    let array = ArrayArg::new(a, vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(
        tile(array.view(), &reps, budget).map_err(&raise)?,
        vm.heap,
    ))
}

arguments!(RollArgs, "roll", (a, shift), axis = Value::None);

/// `np.roll(a, shift, axis=None)` for an int `shift`.
pub(super) fn call_roll(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let RollArgs { a, shift, axis } = RollArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(shift, vm);
    defer_drop!(axis, vm);
    if SequenceItems::from_value(shift, vm.heap).is_some() {
        return Err(unsupported("roll along several axes at once is not supported"));
    }
    let shift = int_of(shift, vm)?;
    let array = ArrayArg::new(a, vm)?;
    let axis = optional_axis(axis, array.view().shape().len(), vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(
        roll(array.view(), shift, axis, budget).map_err(&raise)?,
        vm.heap,
    ))
}

arguments!(
    PadArgs,
    "pad",
    (array, pad_width),
    mode = Value::None,
    constant_values = Value::Int(0)
);

/// `np.pad(array, pad_width, mode='constant', constant_values=0)`, also with `mode='edge'`.
pub(super) fn call_pad(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let PadArgs {
        array,
        pad_width,
        mode,
        constant_values,
    } = PadArgs::from_args(args, vm)?;
    defer_drop!(array, vm);
    defer_drop!(pad_width, vm);
    defer_drop!(mode, vm);
    defer_drop!(constant_values, vm);
    let fill = match mode.as_str(vm) {
        None if matches!(mode, Value::None) => Some(constant_values),
        Some("constant") => Some(constant_values),
        Some("edge") => None,
        _ => return Err(unsupported("pad is only supported with mode 'constant' or 'edge'")),
    };
    let fill = match fill {
        Some(value) => {
            Some(scalar_from_value(value, vm)?.ok_or_else(|| unsupported("constant_values must be one number"))?)
        }
        None => None,
    };
    let array = ArrayArg::new(array, vm)?;
    let widths = pad_widths(pad_width, array.view().shape().len(), vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(
        pad(array.view(), &widths, fill, budget).map_err(&raise)?,
        vm.heap,
    ))
}

/// `pad_width` as the widths before and after each of `ndim` axes: an int, a pair, or a pair per axis.
fn pad_widths(pad_width: &Value, ndim: usize, vm: &VM<'_>) -> RunResult<Vec<(usize, usize)>> {
    let width = |value: &Value| {
        usize::try_from(int_of(value, vm)?).map_err(|_| ExcType::value_error("index can't contain negative values"))
    };
    let pair = |value: &Value| -> RunResult<Option<(usize, usize)>> {
        let Some(items) = SequenceItems::from_value(value, vm.heap) else {
            return width(value).map(|width| Some((width, width)));
        };
        let numbers = items.len() > 0 && items.map_item(0, |item| SequenceItems::from_value(item, vm.heap).is_none());
        match items.len() {
            1 if numbers => {
                let both = items.map_item(0, width)?;
                Ok(Some((both, both)))
            }
            2 if numbers => Ok(Some((items.map_item(0, width)?, items.map_item(1, width)?))),
            _ => Ok(None),
        }
    };
    let mismatch = || ExcType::value_error("pad_width must have one pair of widths for each axis");
    if let Some(same) = pair(pad_width)? {
        Ok(vec![same; ndim])
    } else {
        let items = SequenceItems::from_value(pad_width, vm.heap).ok_or_else(mismatch)?;
        let widths = items
            .map(|item| pair(item)?.ok_or_else(mismatch))
            .collect::<RunResult<Vec<_>>>()?;
        match widths.as_slice() {
            [same] => Ok(vec![*same; ndim]),
            _ if widths.len() == ndim => Ok(widths),
            _ => Err(mismatch()),
        }
    }
}

/// The positions along `axis`, of length `len`, that `view` names: ints or, with `mask`, a boolean mask.
fn positions(view: ArrayView<'_>, axis: Option<usize>, len: usize, mask: bool, vm: &VM<'_>) -> RunResult<Vec<usize>> {
    vm.heap
        .tracker()
        .check_allocation(view.size().saturating_mul(size_of::<usize>()))?;
    if view.dtype() == DType::Float64 && view.size() > 0 {
        return Err(ExcType::index_error(
            "arrays used as indices must be of integer (or boolean) type",
        ));
    }
    if view.shape().len() > 1 {
        return Err(unsupported(
            "an index array with more than one dimension is not supported here",
        ));
    }
    if mask && view.dtype() == DType::Bool {
        if view.shape() != [len] {
            return Err(ExcType::value_error(format_args!(
                "boolean array argument obj to delete must be one dimensional and match the axis length of {len}"
            )));
        }
        let mut kept = Vec::new();
        let mut index = 0;
        view.for_each(|keep| {
            kept.extend(keep.as_bool().then_some(index));
            index += 1;
        });
        return Ok(kept);
    }
    let mut positions = Vec::new();
    let mut error = None;
    view.for_each(|index| {
        let index = index.as_i64();
        let wrapped = if index < 0 {
            index + i64::try_from(len).unwrap_or(i64::MAX)
        } else {
            index
        };
        match usize::try_from(wrapped).ok().filter(|position| *position < len) {
            Some(position) => positions.push(position),
            None => error = error.take().or(Some(index)),
        }
    });
    match error {
        Some(index) => Err(ExcType::index_error(format_args!(
            "index {index} is out of bounds for axis {} with size {len}",
            axis.unwrap_or(0)
        ))),
        None => Ok(positions),
    }
}

arguments!(DeleteArgs, "delete", (arr, obj), axis = Value::None);

/// `np.delete(arr, obj, axis=None)` for an int, a sequence of ints or a boolean mask.
pub(super) fn call_delete(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let DeleteArgs { arr, obj, axis } = DeleteArgs::from_args(args, vm)?;
    defer_drop!(arr, vm);
    defer_drop!(obj, vm);
    defer_drop!(axis, vm);
    let array = ArrayArg::new(arr, vm)?;
    let view = array.view();
    let axis = optional_axis(axis, view.shape().len(), vm)?;
    let len = axis.map_or(view.size(), |axis| view.shape()[axis]);
    let positions = positions(ArrayArg::new(obj, vm)?.view(), axis, len, true, vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(
        delete(view, &positions, axis, budget).map_err(&raise)?,
        vm.heap,
    ))
}

arguments!(InsertArgs, "insert", (arr, obj, values), axis = Value::None);

/// `np.insert(arr, obj, values)` into the flattened array before the int index `obj`.
pub(super) fn call_insert(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let InsertArgs { arr, obj, values, axis } = InsertArgs::from_args(args, vm)?;
    defer_drop!(arr, vm);
    defer_drop!(obj, vm);
    defer_drop!(values, vm);
    defer_drop!(axis, vm);
    let (array, values) = (ArrayArg::new(arr, vm)?, ArrayArg::new(values, vm)?);
    let view = array.view();
    if !matches!(axis, Value::None) {
        if view.shape().len() != 1 {
            return Err(unsupported(
                "insert along an axis of a multi-dimensional array is not supported",
            ));
        }
        axis_index(axis, 1, vm)?;
    }
    let Value::Int(index) = obj else {
        return Err(unsupported("insert is only supported before one int index"));
    };
    let len = i64::try_from(view.size()).unwrap_or(i64::MAX);
    let at = if *index < 0 { index + len } else { *index };
    if !(0..=len).contains(&at) {
        return Err(ExcType::index_error(format_args!(
            "index {index} is out of bounds for axis 0 with size {len}"
        )));
    }
    budget!(vm, budget, raise);
    let flat = view.reshape(Dims::from_slice(&[view.size()]), budget).map_err(&raise)?;
    let values = values.view();
    if values.shape().len() > 1 && values.size() != 1 {
        // NumPy inserts as many elements as the first axis is long, which the other axes cannot fill.
        let kept = values.shape().iter().skip_while(|dim| **dim == 1);
        let kept = Layout::contiguous(kept.copied().collect());
        return Err(ExcType::value_error(format_args!(
            "could not broadcast input array from shape {} into shape ({},)",
            kept.compact_shape(),
            values.shape()[0]
        )));
    }
    // The new values take the array's dtype.
    let values = values.cast(view.dtype(), budget).map_err(&raise)?;
    let values = values
        .view()
        .reshape(Dims::from_slice(&[values.view().size()]), budget)
        .map_err(&raise)?;
    let before = flat.layout().index(&[slice(None, Some(at))]).map_err(nd_error)?;
    let after = flat.layout().index(&[slice(Some(at), None)]).map_err(nd_error)?;
    let storage = flat.view().storage();
    let parts = [
        ArrayView::new(storage, &before),
        values.view(),
        ArrayView::new(storage, &after),
    ];
    Ok(NdArray::allocate(
        concatenate(&parts, 0, budget).map_err(&raise)?,
        vm.heap,
    ))
}

arguments!(TakeArgs, "take", (a, indices), axis = Value::None);

/// `np.take(a, indices, axis=None)` for an int or a 1-D sequence of ints.
pub(super) fn call_take(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let TakeArgs { a, indices, axis } = TakeArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(indices, vm);
    defer_drop!(axis, vm);
    taken(ArrayArg::new(a, vm)?.view(), indices, axis, vm)
}

/// The elements of `view` at `indices` along `axis`, or of the flattened array.
pub(crate) fn taken(view: ArrayView<'_>, indices: &Value, axis: &Value, vm: &VM<'_>) -> RunResult<Value> {
    let axis = optional_axis(axis, view.shape().len(), vm)?;
    let len = axis.map_or(view.size(), |axis| view.shape()[axis]);
    let indices = ArrayArg::new(indices, vm)?;
    let single = indices.view().shape().is_empty();
    let positions = positions(indices.view(), axis, len, false, vm)?;
    budget!(vm, budget, raise);
    let taken = take_along(view, positions, axis, budget).map_err(&raise)?;
    if single {
        // One index removes the axis.
        let mut shape = Dims::from_slice(taken.view().shape());
        shape.remove(axis.unwrap_or(0));
        Ok(NdArray::finish(
            taken.view().reshape(shape, budget).map_err(&raise)?,
            vm.heap,
        ))
    } else {
        Ok(NdArray::allocate(taken, vm.heap))
    }
}

arguments!(DiagArgs, "diag", (v), k = Value::Int(0));
arguments!(TriuArgs, "triu", (m), k = Value::Int(0));
arguments!(TrilArgs, "tril", (m), k = Value::Int(0));

/// `np.diag(v, k=0)`: a diagonal of a 2-D array, or a 2-D array from a diagonal.
pub(super) fn call_diag(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let DiagArgs { v, k } = DiagArgs::from_args(args, vm)?;
    diagonal(vm, v, k, diag)
}

/// `np.triu(m, k=0)` and, with `lower`, `np.tril(m, k=0)`.
pub(super) fn call_triangle(vm: &mut VM<'_>, args: ArgValues, lower: bool) -> RunResult<Value> {
    let (m, k) = if lower {
        let TrilArgs { m, k } = TrilArgs::from_args(args, vm)?;
        (m, k)
    } else {
        let TriuArgs { m, k } = TriuArgs::from_args(args, vm)?;
        (m, k)
    };
    diagonal(vm, m, k, |view, k, budget| triangle(view, k, lower, budget))
}

/// Builds an array from `value` and the diagonal offset `k`.
fn diagonal(
    vm: &mut VM<'_>,
    value: Value,
    k: Value,
    build: impl FnOnce(ArrayView<'_>, i64, monty_numpy::Budget<'_>) -> NdResult<Array>,
) -> RunResult<Value> {
    defer_drop!(value, vm);
    defer_drop!(k, vm);
    let k = int_of(k, vm)?;
    let array = ArrayArg::new(value, vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(
        build(array.view(), k, budget).map_err(&raise)?,
        vm.heap,
    ))
}

/// `np.trace(a)`: the sum of the main diagonal.
pub(super) fn call_trace(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let a = args.get_one_arg("trace", vm.heap)?;
    defer_drop!(a, vm);
    let array = ArrayArg::new(a, vm)?;
    budget!(vm, budget, raise);
    Ok(scalar_value(trace(array.view(), budget).map_err(&raise)?))
}

/// `np.broadcast_to(array, shape)`: a new array of `shape`; NumPy returns a read-only view.
pub(super) fn call_broadcast_to(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (array, shape) = args.get_two_args("broadcast_to", vm.heap)?;
    defer_drop!(array, vm);
    defer_drop!(shape, vm);
    let shape = shape_from_value(shape, vm)?;
    let array = ArrayArg::new(array, vm)?;
    let view = array.view();
    let layout = view.layout().broadcast_to(&shape).map_err(|error| {
        if shape.len() > MAX_DIMS {
            return nd_error(error);
        }
        ExcType::value_error(format_args!(
            "operands could not be broadcast together with remapped shapes [original->remapped]: {}  and requested shape {}",
            view.layout().compact_shape(),
            Layout::contiguous(shape.clone()).compact_shape()
        ))
    })?;
    budget!(vm, budget, raise);
    let copy = ArrayView::new(view.storage(), &layout).copy(budget).map_err(&raise)?;
    Ok(NdArray::allocate(copy, vm.heap))
}

/// The arguments of `numpy.meshgrid(*xi, indexing='xy')`.
#[derive(FromArgs)]
#[from_args(name = "meshgrid", style = def)]
struct MeshgridArgs {
    #[from_args(varargs)]
    xi: Vec<Value>,
    #[from_args(kw_only, default = Value::None)]
    indexing: Value,
}

/// `np.meshgrid(*xi, indexing='xy')`: a tuple of coordinate arrays.
pub(super) fn call_meshgrid(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let MeshgridArgs { xi, indexing } = MeshgridArgs::from_args(args, vm)?;
    defer_drop!(xi, vm);
    defer_drop!(indexing, vm);
    let xy = match indexing.as_str(vm) {
        None if matches!(indexing, Value::None) => true,
        Some("xy") => true,
        Some("ij") => false,
        _ => return Err(ExcType::value_error("Valid values for `indexing` are 'xy' and 'ij'.")),
    };
    let arrays = xi
        .iter()
        .map(|value| ArrayArg::new(value, vm))
        .collect::<RunResult<Vec<_>>>()?;
    let views: Vec<ArrayView<'_>> = arrays.iter().map(ArrayArg::view).collect();
    budget!(vm, budget, raise);
    let grids = meshgrid(&views, xy, budget).map_err(&raise)?;
    let grids = grids.into_iter().map(|grid| NdArray::allocate(grid, vm.heap));
    Ok(Tuple::allocate(grids.collect(), vm.heap))
}

arguments!(SplitArgs, "split", (ary, indices_or_sections), axis = Value::Int(0));
arguments!(
    ArraySplitArgs,
    "array_split",
    (ary, indices_or_sections),
    axis = Value::Int(0)
);

/// `np.split` and, when `uneven`, `np.array_split`: a list of views along `axis`.
pub(super) fn call_split(vm: &mut VM<'_>, args: ArgValues, uneven: bool) -> RunResult<Value> {
    let (ary, sections, axis) = if uneven {
        let ArraySplitArgs {
            ary,
            indices_or_sections,
            axis,
        } = ArraySplitArgs::from_args(args, vm)?;
        (ary, indices_or_sections, axis)
    } else {
        let SplitArgs {
            ary,
            indices_or_sections,
            axis,
        } = SplitArgs::from_args(args, vm)?;
        (ary, indices_or_sections, axis)
    };
    defer_drop!(ary, vm);
    defer_drop!(sections, vm);
    defer_drop!(axis, vm);
    let parts = views_of(ary, vm, |layout, vm| {
        let axis = axis_index(axis, layout.ndim(), vm)?;
        let len = layout.shape()[axis];
        let cuts = cuts(sections, len, uneven, vm)?;
        let bounds = [0]
            .into_iter()
            .chain(cuts.iter().copied())
            .zip(cuts.iter().copied().chain([len]));
        let part = |(start, stop): (usize, usize)| {
            let mut key = vec![slice(None, None); axis];
            let bound = |index: usize| i64::try_from(index.min(len)).ok();
            key.push(slice(bound(start), bound(stop.max(start))));
            layout.index(&key).map_err(nd_error)
        };
        bounds.map(part).collect()
    })?;
    Ok(List::allocate(parts, vm.heap))
}

/// Where a split cuts an axis of length `len`: at the given indices, or into that many sections.
fn cuts(sections: &Value, len: usize, uneven: bool, vm: &VM<'_>) -> RunResult<Vec<usize>> {
    if let Some(items) = SequenceItems::from_value(sections, vm.heap) {
        let cut = |item: &Value| {
            let index = int_of(item, vm)?;
            let wrapped = if index < 0 {
                index + i64::try_from(len).unwrap_or(i64::MAX)
            } else {
                index
            };
            Ok(usize::try_from(wrapped.max(0)).unwrap_or(0))
        };
        return items.map(cut).collect();
    }
    let count = int_of(sections, vm)?;
    if count == 0 && !uneven {
        return Err(ExcType::zero_division().into());
    }
    let count = usize::try_from(count)
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(|| ExcType::value_error("number sections must be larger than 0."))?;
    if !uneven && !len.is_multiple_of(count) {
        return Err(ExcType::value_error("array split does not result in an equal division"));
    }
    vm.heap
        .tracker()
        .check_allocation(count.saturating_mul(size_of::<Layout>() + size_of::<usize>()))?;
    // The first `len % count` sections are one longer.
    let (each, longer) = (len / count, len % count);
    Ok((1..count).map(|section| section * each + section.min(longer)).collect())
}

arguments!(
    LogspaceArgs,
    "logspace",
    (start, stop),
    num = Value::Int(50),
    endpoint = Value::Bool(true),
    base = Value::Float(10.0)
);

/// `np.logspace(start, stop, num=50, endpoint=True, base=10.0)`: `base` raised to evenly spaced powers.
pub(super) fn call_logspace(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let LogspaceArgs {
        start,
        stop,
        num,
        endpoint,
        base,
    } = LogspaceArgs::from_args(args, vm)?;
    defer_drop!(start, vm);
    defer_drop!(stop, vm);
    defer_drop!(num, vm);
    defer_drop!(endpoint, vm);
    defer_drop!(base, vm);
    let number = |value: &Value, vm: &VM<'_>| {
        scalar_from_value(value, vm)?
            .map(Scalar::as_f64)
            .ok_or_else(|| unsupported("logspace needs numeric start, stop and base"))
    };
    let (start, stop, base) = (number(start, vm)?, number(stop, vm)?, number(base, vm)?);
    let num = dimension(num, vm)?;
    let endpoint = endpoint.py_bool_sync(vm)?;
    budget!(vm, budget, raise);
    let powers = linspace(start, stop, num, endpoint, budget).map_err(&raise)?;
    let base = Operand::Scalar(Scalar::Float(base));
    let result = binary(BinaryOp::Pow, base, Operand::Array(powers.view()), budget).map_err(&raise)?;
    Ok(NdArray::allocate(result, vm.heap))
}

/// `np.outer(a, b)` and `np.cross(a, b)`.
pub(super) fn call_product(vm: &mut VM<'_>, args: ArgValues, name: &str) -> RunResult<Value> {
    let (a, b) = args.get_two_args(name, vm.heap)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    let (a, b) = (ArrayArg::new(a, vm)?, ArrayArg::new(b, vm)?);
    budget!(vm, budget, raise);
    let product = if name == "outer" {
        outer(a.view(), b.view(), budget)
    } else {
        cross(a.view(), b.view(), budget)
    };
    Ok(NdArray::allocate(product.map_err(&raise)?, vm.heap))
}

arguments!(DiffArgs, "diff", (a), n = Value::Int(1), axis = Value::Int(-1));

/// `np.diff(a, n=1, axis=-1)`: the differences of neighbours.
pub(super) fn call_diff(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let DiffArgs { a, n, axis } = DiffArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(n, vm);
    defer_drop!(axis, vm);
    let order = int_of(n, vm)?;
    let n = usize::try_from(order)
        .map_err(|_| ExcType::value_error(format_args!("order must be non-negative but got {order}")))?;
    let array = ArrayArg::new(a, vm)?;
    let view = array.view();
    if view.shape().is_empty() {
        return Err(ExcType::value_error(
            "diff requires input that is at least one dimensional",
        ));
    }
    let axis = axis_index(axis, view.shape().len(), vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(diff(view, n, axis, budget).map_err(&raise)?, vm.heap))
}

/// `np.unravel_index(indices, shape)`: the index along each axis of a flat index, or of an array of them.
pub(super) fn call_unravel_index(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (indices, shape) = args.get_two_args("unravel_index", vm.heap)?;
    defer_drop!(indices, vm);
    defer_drop!(shape, vm);
    let shape = shape_from_value(shape, vm)?;
    let array = ArrayArg::new(indices, vm)?;
    let view = array.view();
    if view.dtype() == DType::Float64 {
        return Err(ExcType::type_error("only int indices permitted"));
    }
    let size = Layout::contiguous(shape.clone()).size();
    let mut bad = None;
    view.for_each(|index| {
        if usize::try_from(index.as_i64()).ok().is_none_or(|index| index >= size) {
            bad = bad.or(Some(index.as_i64()));
        }
    });
    if let Some(index) = bad {
        return Err(ExcType::value_error(format_args!(
            "index {index} is out of bounds for array with size {size}"
        )));
    }
    budget!(vm, budget, raise);
    let mut rest = view.copy(budget).map_err(&raise)?;
    let mut parts = Vec::with_capacity(shape.len());
    for dim in shape.iter().rev() {
        let dim = Operand::Scalar(Scalar::Int(i64::try_from(*dim).unwrap_or(i64::MAX)));
        parts.push(binary(BinaryOp::Mod, Operand::Array(rest.view()), dim, budget).map_err(&raise)?);
        rest = binary(BinaryOp::FloorDiv, Operand::Array(rest.view()), dim, budget).map_err(&raise)?;
    }
    let parts = parts.into_iter().rev().map(|part| NdArray::finish(part, vm.heap));
    Ok(Tuple::allocate(parts.collect(), vm.heap))
}
