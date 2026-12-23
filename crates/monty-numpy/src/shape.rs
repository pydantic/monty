//! Rearranging elements: repeating, rolling, padding, diagonals, triangles and grids.

use smallvec::smallvec;

use crate::{
    array::{Array, ArrayView, Elem},
    create::concatenate,
    dtype::{DType, Scalar},
    elementwise::{BinaryOp, CompareOp, Operand, binary, compare},
    error::{Budget, NdError, NdResult, too_big},
    index::IndexItem,
    layout::{Dims, Layout, broadcast_shapes},
    storage::Storage,
};

/// The position that stands for the fill value instead of an element.
const FILL: usize = usize::MAX;

/// A new array of `shape` holding the elements at `positions` in the C order of `view`;
/// [`FILL`] takes `fill`.
fn pick(view: ArrayView<'_>, positions: &[usize], fill: Scalar, shape: Dims, budget: Budget<'_>) -> NdResult<Array> {
    let storage = match view.dtype() {
        DType::Bool => pick_as::<u8>(view, positions, fill, budget)?,
        DType::Int64 => pick_as::<i64>(view, positions, fill, budget)?,
        DType::Float64 => pick_as::<f64>(view, positions, fill, budget)?,
    };
    Ok(Array::contiguous(storage, shape))
}

fn pick_as<T: Elem>(view: ArrayView<'_>, positions: &[usize], fill: Scalar, budget: Budget<'_>) -> NdResult<Storage> {
    let values = view.load::<T>(budget)?;
    budget.reserve::<T>(positions.len())?;
    let fill = T::from_scalar(fill);
    let element = |position: &usize| values.get(*position).copied().unwrap_or(fill);
    Ok(T::into_storage(positions.iter().map(element).collect()))
}

/// The array that takes, along each axis of `shape`, the indices listed for it in `axes`.
fn rearrange(
    view: ArrayView<'_>,
    shape: &[usize],
    axes: &[Vec<usize>],
    fill: Scalar,
    budget: Budget<'_>,
) -> NdResult<Array> {
    let dims: Dims = axes.iter().map(Vec::len).collect();
    budget.reserve::<usize>(Layout::checked_size(&dims)?.saturating_mul(2))?;
    let mut positions = vec![0_usize];
    for (dim, indices) in shape.iter().zip(axes) {
        let along = |base: &usize| {
            let base = *base;
            indices.iter().map(move |index| {
                if base == FILL || *index == FILL {
                    FILL
                } else {
                    base * dim + index
                }
            })
        };
        positions = positions.iter().flat_map(along).collect();
    }
    pick(view, &positions, fill, dims, budget)
}

/// Every index of an axis of length `dim`, in order.
fn span(dim: usize, budget: Budget<'_>) -> NdResult<Vec<usize>> {
    budget.reserve::<usize>(dim)?;
    Ok((0..dim).collect())
}

/// The index lists that leave an array of `shape` as it is, except along `axis`.
fn along(shape: &[usize], axis: usize, indices: Vec<usize>, budget: Budget<'_>) -> NdResult<Vec<Vec<usize>>> {
    let mut axes = shape
        .iter()
        .map(|dim| span(*dim, budget))
        .collect::<NdResult<Vec<_>>>()?;
    axes[axis] = indices;
    Ok(axes)
}

/// The shape and axis an operation works on: the array's own, or the flattened array's for no axis.
fn flat_or(view: ArrayView<'_>, axis: Option<usize>) -> (Dims, usize) {
    match axis {
        Some(axis) => (Dims::from_slice(view.shape()), axis),
        None => (smallvec![view.size()], 0),
    }
}

/// `np.repeat(a, count, axis)`: each element `count` times, flattened for no axis.
pub fn repeat(view: ArrayView<'_>, count: usize, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    let (shape, axis) = flat_or(view, axis);
    let dim = shape[axis];
    budget.reserve::<usize>(dim.saturating_mul(count))?;
    let indices = (0..dim).flat_map(|index| (0..count).map(move |_| index)).collect();
    rearrange(
        view,
        &shape,
        &along(&shape, axis, indices, budget)?,
        Scalar::Bool(false),
        budget,
    )
}

/// `np.tile(a, reps)`: the array laid out `reps` times along each axis, leading axes added as needed.
pub fn tile(view: ArrayView<'_>, reps: &[usize], budget: Budget<'_>) -> NdResult<Array> {
    let ndim = reps.len().max(view.shape().len());
    let mut shape: Dims = smallvec![1; ndim - view.shape().len()];
    shape.extend_from_slice(view.shape());
    let mut counts: Dims = smallvec![1; ndim - reps.len()];
    counts.extend_from_slice(reps);
    let mut axes = Vec::with_capacity(ndim);
    for (dim, count) in shape.iter().zip(&counts) {
        budget.reserve::<usize>(dim.saturating_mul(*count))?;
        axes.push((0..*count).flat_map(|_| 0..*dim).collect());
    }
    rearrange(view, &shape, &axes, Scalar::Bool(false), budget)
}

/// `np.roll(a, shift, axis)`: the elements moved `shift` places, wrapping round; flattened for no axis.
pub fn roll(view: ArrayView<'_>, shift: i64, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    let (shape, axis) = flat_or(view, axis);
    // The flattened array is rolled where it lies when that needs no copy.
    let in_place = view.layout().reshaped(shape.clone());
    let copy = match in_place {
        Some(_) => None,
        None => Some(view.reshape(shape.clone(), budget)?),
    };
    let (storage, layout) = match &copy {
        Some(copy) => (copy.view().storage(), copy.layout()),
        None => (view.storage(), in_place.as_ref().unwrap_or(view.layout())),
    };
    let dim = i64::try_from(shape[axis]).unwrap_or(i64::MAX);
    let split = dim - shift.rem_euclid(dim.max(1));
    // The last `shift` elements come first, then the rest: two block copies.
    let part = |start, stop| {
        let mut key = vec![
            IndexItem::Slice {
                start: None,
                stop: None,
                step: None
            };
            axis
        ];
        key.push(IndexItem::Slice {
            start,
            stop,
            step: None,
        });
        layout.index(&key)
    };
    let (tail, head) = (part(Some(split), None)?, part(None, Some(split))?);
    let rolled = concatenate(
        &[ArrayView::new(storage, &tail), ArrayView::new(storage, &head)],
        axis,
        budget,
    )?;
    let (storage, _) = rolled.into_parts();
    Ok(Array::contiguous(storage, Dims::from_slice(view.shape())))
}

/// `np.pad(a, widths)`: `fill` before and after each axis, or the edge element when `edge`.
pub fn pad(
    view: ArrayView<'_>,
    widths: &[(usize, usize)],
    fill: Option<Scalar>,
    budget: Budget<'_>,
) -> NdResult<Array> {
    let mut axes = Vec::with_capacity(widths.len());
    for (dim, (before, after)) in view.shape().iter().zip(widths) {
        let len = dim.checked_add(*before).and_then(|len| len.checked_add(*after));
        budget.reserve::<usize>(len.unwrap_or(usize::MAX))?;
        if fill.is_none() && *dim == 0 {
            return Err(NdError::value(
                "can't extend empty axis 0 using modes other than 'constant' or 'empty'",
            ));
        }
        let (first, last) = if fill.is_some() { (FILL, FILL) } else { (0, dim - 1) };
        let before = (0..*before).map(|_| first);
        let after = (0..*after).map(|_| last);
        axes.push(before.chain(0..*dim).chain(after).collect());
    }
    rearrange(view, view.shape(), &axes, fill.unwrap_or(Scalar::Bool(false)), budget)
}

/// `np.delete(a, indices, axis)`: the array without those positions along `axis`, flattened for no axis.
pub fn delete(view: ArrayView<'_>, indices: &[usize], axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    let (shape, axis) = flat_or(view, axis);
    budget.reserve::<u8>(shape[axis])?;
    let mut kept = vec![true; shape[axis]];
    for index in indices {
        kept[*index] = false;
    }
    let indices = kept
        .iter()
        .enumerate()
        .filter(|(_, keep)| **keep)
        .map(|(index, _)| index)
        .collect();
    rearrange(
        view,
        &shape,
        &along(&shape, axis, indices, budget)?,
        Scalar::Bool(false),
        budget,
    )
}

/// `np.take(a, indices, axis)` for a 1-D list of indices: those positions along `axis`.
pub fn take_along(
    view: ArrayView<'_>,
    indices: Vec<usize>,
    axis: Option<usize>,
    budget: Budget<'_>,
) -> NdResult<Array> {
    let (shape, axis) = flat_or(view, axis);
    rearrange(
        view,
        &shape,
        &along(&shape, axis, indices, budget)?,
        Scalar::Bool(false),
        budget,
    )
}

/// `np.diag(v, k)`: the `k`-th diagonal of a 2-D array, or a 2-D array with a 1-D one on that diagonal.
pub fn diag(view: ArrayView<'_>, k: i64, budget: Budget<'_>) -> NdResult<Array> {
    let offset = usize::try_from(k.unsigned_abs()).unwrap_or(usize::MAX);
    // The row and column the diagonal starts at.
    let (row, column) = if k >= 0 { (0, offset) } else { (offset, 0) };
    match view.shape() {
        [len] => {
            let side = len.checked_add(offset).ok_or_else(too_big)?;
            let size = Layout::checked_size(&[side, side])?;
            budget.reserve::<usize>(size)?;
            let mut positions = vec![FILL; size];
            for index in 0..*len {
                positions[(row + index) * side + column + index] = index;
            }
            pick(view, &positions, Scalar::Bool(false), smallvec![side, side], budget)
        }
        [rows, columns] => {
            let len = rows.saturating_sub(row).min(columns.saturating_sub(column));
            budget.reserve::<usize>(len)?;
            let positions: Vec<usize> = (0..len).map(|index| (row + index) * columns + column + index).collect();
            pick(view, &positions, Scalar::Bool(false), smallvec![len], budget)
        }
        _ => Err(NdError::value("Input must be 1- or 2-d.")),
    }
}

/// `np.triu(m, k)` or, with `lower`, `np.tril(m, k)`: the array with the other triangle of its
/// last two axes zeroed.
pub fn triangle(view: ArrayView<'_>, k: i64, lower: bool, budget: Budget<'_>) -> NdResult<Array> {
    let [.., rows, columns] = *view.shape() else {
        return Err(NdError::unsupported(
            "triu and tril need an array with at least two dimensions",
        ));
    };
    budget.reserve::<usize>(view.size())?;
    let kept = |position: usize| {
        let (row, column) = ((position / columns.max(1)) % rows.max(1), position % columns.max(1));
        let above = i64::try_from(column).unwrap_or(i64::MAX) - i64::try_from(row).unwrap_or(i64::MAX);
        if lower { above <= k } else { above >= k }
    };
    let positions: Vec<usize> = (0..view.size())
        .map(|position| if kept(position) { position } else { FILL })
        .collect();
    pick(
        view,
        &positions,
        Scalar::Bool(false),
        Dims::from_slice(view.shape()),
        budget,
    )
}

/// `np.fill_diagonal(a, value)`: stores `value` on the main diagonal of a 2-D array.
pub fn fill_diagonal(storage: &mut Storage, layout: &Layout, value: Scalar) -> NdResult<()> {
    let [rows, columns] = *layout.shape() else {
        return Err(NdError::unsupported("fill_diagonal is only supported for 2-D arrays"));
    };
    let value = value.cast(storage.dtype());
    if rows == 0 || columns == 0 {
        // An empty array's strides are of its shape alone, and need not sum.
        return Ok(());
    }
    let step = layout.stride(0) + layout.stride(1);
    for index in 0..rows.min(columns) {
        let position = layout.offset().cast_signed() + index.cast_signed() * step;
        storage.set(position.cast_unsigned(), value);
    }
    Ok(())
}

/// `np.meshgrid(*xi)`: one array per input, each the input repeated over the grid of them all.
///
/// With `xy` the first two axes are swapped, as for `indexing='xy'`.
pub fn meshgrid(views: &[ArrayView<'_>], xy: bool, budget: Budget<'_>) -> NdResult<Vec<Array>> {
    let axis_of = |input: usize| {
        if xy && input < 2 && views.len() > 1 {
            1 - input
        } else {
            input
        }
    };
    let mut shape: Dims = smallvec![0; views.len()];
    for (input, view) in views.iter().enumerate() {
        shape[axis_of(input)] = view.size();
    }
    let size = Layout::checked_size(&shape)?;
    let mut grids = Vec::with_capacity(views.len());
    for (input, view) in views.iter().enumerate() {
        let flat = view.reshape(smallvec![view.size()], budget)?;
        // The input lies along its own axis and is repeated along the others.
        let mut strides = smallvec![0; views.len()];
        strides[axis_of(input)] = 1;
        let layout = Layout::from_parts(shape.clone(), strides, 0);
        budget.reserve_bytes(size, view.dtype().itemsize())?;
        grids.push(ArrayView::new(flat.view().storage(), &layout).copy(budget)?);
    }
    Ok(grids)
}

/// `np.diff(a, n, axis)`: the differences of neighbours along `axis`, taken `n` times.
pub fn diff(view: ArrayView<'_>, n: usize, axis: usize, budget: Budget<'_>) -> NdResult<Array> {
    let mut current = view.copy(budget)?;
    if view.size() == 0 {
        // Nothing to subtract, and the axis may be far longer than any loop should run.
        let mut shape = Dims::from_slice(view.shape());
        shape[axis] = shape[axis].saturating_sub(n);
        return Ok(Array::new(current.into_parts().0, Layout::contiguous(shape)));
    }
    let slice = |start, stop| IndexItem::Slice {
        start,
        stop,
        step: None,
    };
    // Each pass shortens the axis by one, so no more than its length do anything.
    for _ in 0..n.min(view.shape()[axis]) {
        let mut key = vec![slice(None, None); axis];
        key.push(slice(Some(1), None));
        let later = current.layout().index(&key)?;
        key[axis] = slice(None, Some(-1));
        let earlier = current.layout().index(&key)?;
        let storage = current.view().storage();
        let (later, earlier) = (ArrayView::new(storage, &later), ArrayView::new(storage, &earlier));
        let (later, earlier) = (Operand::Array(later), Operand::Array(earlier));
        current = if storage.dtype() == DType::Bool {
            compare(CompareOp::Ne, later, earlier, budget)?
        } else {
            binary(BinaryOp::Sub, later, earlier, budget)?
        };
    }
    Ok(current)
}

/// `np.outer(a, b)`: every product of an element of `a` with one of `b`, both flattened.
pub fn outer(a: ArrayView<'_>, b: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let column = a.reshape(smallvec![a.size(), 1], budget)?;
    let row = b.reshape(smallvec![1, b.size()], budget)?;
    binary(
        BinaryOp::Mul,
        Operand::Array(column.view()),
        Operand::Array(row.view()),
        budget,
    )
}

/// `np.cross(a, b)` of vectors with three components along the last axis.
pub fn cross(a: ArrayView<'_>, b: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let (a_len, b_len) = (
        a.shape().last().copied().unwrap_or(0),
        b.shape().last().copied().unwrap_or(0),
    );
    if a_len == 2 && b_len == 2 {
        return Err(NdError::unsupported(
            "cross is only supported for vectors with 3 components",
        ));
    }
    if a_len != 3 || b_len != 3 {
        return Err(NdError::value(format!(
            "Both input arrays must be (arrays of) 3-dimensional vectors, but they are {a_len} and {b_len} dimensional instead."
        )));
    }
    let shape = broadcast_shapes(a.shape(), b.shape())?;
    let (a_layout, b_layout) = (a.layout().broadcast_to(&shape)?, b.layout().broadcast_to(&shape)?);
    budget.reserve::<f64>(Layout::checked_size(&shape)?)?;
    let storage = if a.dtype().promote(b.dtype()) == DType::Float64 {
        let (a, b) = (
            a.load_as::<f64>(&a_layout, budget)?,
            b.load_as::<f64>(&b_layout, budget)?,
        );
        f64::into_storage(cross_rows(&a, &b, |a, b, c, d| a * b - c * d))
    } else {
        let (a, b) = (
            a.load_as::<i64>(&a_layout, budget)?,
            b.load_as::<i64>(&b_layout, budget)?,
        );
        let minor = |a: i64, b: i64, c: i64, d: i64| a.wrapping_mul(b).wrapping_sub(c.wrapping_mul(d));
        i64::into_storage(cross_rows(&a, &b, minor))
    };
    Ok(Array::contiguous(storage, shape))
}

/// The cross product of each pair of 3-vectors; `minor(a, b, c, d)` is `a * b - c * d`.
fn cross_rows<T: Elem>(a: &[T], b: &[T], minor: impl Fn(T, T, T, T) -> T) -> Vec<T> {
    let (a, _) = a.as_chunks::<3>();
    let (b, _) = b.as_chunks::<3>();
    let rows = a.iter().zip(b);
    rows.flat_map(|(a, b)| {
        [
            minor(a[1], b[2], a[2], b[1]),
            minor(a[2], b[0], a[0], b[2]),
            minor(a[0], b[1], a[1], b[0]),
        ]
    })
    .collect()
}
