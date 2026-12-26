use std::borrow::Cow;

use crate::{
    array::{Array, ArrayView, Elem, IntoOwnedWithin},
    create::filled,
    dtype::{DType, Scalar},
    elementwise::{BinaryOp, Operand, UnaryOp, binary, float_maximum, float_minimum, unary},
    error::{Budget, NdError, NdResult},
    layout::{Dims, Layout},
    sort::is_nan,
};

/// A reduction [`reduce_axis`] can apply along one axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reduce {
    Sum,
    Mean,
    Min,
    Max,
    Prod,
    /// Whether every element is true.
    All,
    /// Whether any element is true.
    Any,
}

/// Reduces `view` along `axis`, which must be one of its axes; the result has the other axes.
pub fn reduce_axis(kind: Reduce, view: ArrayView<'_>, axis: usize, budget: Budget<'_>) -> NdResult<Array> {
    let len = view.shape()[axis];
    let mut shape = Dims::from_slice(view.shape());
    shape.remove(axis);
    let storage = match (kind, view.dtype()) {
        (Reduce::Min | Reduce::Max, _) if len == 0 => return Err(no_identity(kind == Reduce::Min)),
        (Reduce::Sum, DType::Float64) => f64::into_storage(float_sums(view, axis, budget)?),
        (Reduce::Sum, _) => i64::into_storage(fold_axis(view, axis, budget, 0, i64::wrapping_add)?),
        (Reduce::Prod, DType::Float64) => f64::into_storage(fold_axis(view, axis, budget, 1.0, |a: f64, b| a * b)?),
        (Reduce::Prod, _) => i64::into_storage(fold_axis(view, axis, budget, 1, i64::wrapping_mul)?),
        // Loading as `bool` gives the truth of an element of any dtype.
        (Reduce::All, _) => u8::into_storage(fold_axis(view, axis, budget, 1, |a: u8, b| a & b)?),
        (Reduce::Any, _) => u8::into_storage(fold_axis(view, axis, budget, 0, |a: u8, b| a | b)?),
        (Reduce::Mean, _) => {
            let mut sums = float_sums(view, axis, budget)?;
            for total in &mut sums {
                *total /= len as f64;
            }
            f64::into_storage(sums)
        }
        (Reduce::Min, DType::Bool) => u8::into_storage(fold_axis(view, axis, budget, 0, |a: u8, b| a & b)?),
        (Reduce::Max, DType::Bool) => u8::into_storage(fold_axis(view, axis, budget, 0, |a: u8, b| a | b)?),
        (Reduce::Min, DType::Int64) => i64::into_storage(fold_axis(view, axis, budget, 0, i64::min)?),
        (Reduce::Max, DType::Int64) => i64::into_storage(fold_axis(view, axis, budget, 0, i64::max)?),
        (Reduce::Min, DType::Float64) => f64::into_storage(float_extrema(view, axis, budget, Extremum::Min)?),
        (Reduce::Max, DType::Float64) => f64::into_storage(float_extrema(view, axis, budget, Extremum::Max)?),
    };
    Ok(Array::contiguous(storage, shape))
}

/// Float sums along `axis`, added in the order NumPy adds them so results match bit for bit:
/// pairwise when its inner loop runs along the axis, slice by slice otherwise.
fn float_sums(view: ArrayView<'_>, axis: usize, budget: Budget<'_>) -> NdResult<Vec<f64>> {
    if let Some(rows) = rows_along::<f64>(view, axis, budget)? {
        let len = view.shape()[axis];
        budget.reserve::<f64>(rows.len() / len)?;
        let exact = view.dtype() == DType::Float64;
        Ok(rows.chunks_exact(len).map(|row| row_sum(row, exact)).collect())
    } else {
        let mut sums = fold_axis(view, axis, budget, 0.0, |total: f64, value| total + value)?;
        // NumPy starts from zero, so a sum of negative zeros is positive.
        for total in &mut sums {
            *total += 0.0;
        }
        Ok(sums)
    }
}

/// Float extrema along `axis`, a non-empty one: each run is reduced as a whole array is when
/// the axis is the inner loop, slice by slice otherwise.
fn float_extrema(view: ArrayView<'_>, axis: usize, budget: Budget<'_>, which: Extremum) -> NdResult<Vec<f64>> {
    if let Some(rows) = rows_along::<f64>(view, axis, budget)? {
        let len = view.shape()[axis];
        budget.reserve::<f64>(rows.len() / len)?;
        Ok(rows
            .chunks_exact(len)
            .filter_map(|row| float_extremum(row, which))
            .collect())
    } else {
        match which {
            Extremum::Min => fold_axis(view, axis, budget, 0.0, float_minimum),
            Extremum::Max => fold_axis(view, axis, budget, 0.0, float_maximum),
        }
    }
}

/// The elements as one run per slice along `axis`, when NumPy's inner loop runs along that
/// axis and it is not empty.
fn rows_along<'a, T: Elem>(view: ArrayView<'a>, axis: usize, budget: Budget<'_>) -> NdResult<Option<Cow<'a, [T]>>> {
    let layout = view.layout();
    if layout.shape()[axis] > 0 && layout.inner_axis() == Some(axis) {
        view.load_as(&layout.axis_last(axis), budget).map(Some)
    } else {
        Ok(None)
    }
}

/// Folds the slices along `axis` into one, in index order; `identity` when the axis is empty.
fn fold_axis<T: Elem>(
    view: ArrayView<'_>,
    axis: usize,
    budget: Budget<'_>,
    identity: T,
    fold: impl Fn(T, T) -> T,
) -> NdResult<Vec<T>> {
    let layout = view.layout();
    let len = layout.shape()[axis];
    let first = layout.pick(axis, 0);
    let size = Layout::checked_size(first.shape())?;
    if size == 0 {
        Ok(Vec::new())
    } else if len == 0 {
        budget.reserve::<T>(size)?;
        Ok(vec![identity; size])
    } else if let Some(rows) = rows_along::<T>(view, axis, budget)? {
        // The elements along the axis lie together, so each run is folded where it is.
        budget.reserve::<T>(size)?;
        let fold_row = |row: &[T]| row[1..].iter().fold(row[0], |total, value| fold(total, *value));
        Ok(rows.chunks_exact(len).map(fold_row).collect())
    } else {
        let mut totals = view.load_as::<T>(&first, budget)?.into_owned_within(budget)?;
        for index in 1..len {
            let slice = view.load_as::<T>(&layout.pick(axis, index), budget)?;
            for (total, value) in totals.iter_mut().zip(slice.iter()) {
                *total = fold(*total, *value);
            }
        }
        Ok(totals)
    }
}

/// The elements NumPy's iterator buffer holds.
const BUFFER: usize = 8192;

/// The float total of every element, added in NumPy's order, and their number.
///
/// Its iterator follows memory, so the axes are taken by decreasing step, and each piece it
/// hands over is summed pairwise and added to the total.
fn float_total(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<(f64, usize)> {
    let layout = view.layout();
    let walk = layout.permuted(&layout.memory_order());
    let values = view.load_as::<f64>(&walk, budget)?;
    let runs = walk.runs();
    let direct = view.dtype() == DType::Float64;
    let (mut total, mut position) = (0.0, 0);
    while position < values.len() {
        let len = piece_len(&runs, position, direct);
        total += pairwise_sum(&values[position..position + len]);
        position += len;
    }
    Ok((total, values.len()))
}

/// The length of the piece NumPy's iterator hands over at `position` of a walk over `runs`.
///
/// A run of `float64` as long as the buffer is read where it is, whole. Otherwise elements
/// are copied to the buffer: as many whole inner blocks as fit, never past the end of an
/// outer block that was entered part way.
fn piece_len(runs: &[usize], position: usize, direct: bool) -> usize {
    let run = runs.last().copied().unwrap_or(1);
    if direct && run >= BUFFER {
        return run - position % run;
    }
    let (mut block, mut len) = (1, 1);
    for dim in runs.iter().rev() {
        let coord = (position / block) % dim;
        let available = (dim - coord) * block;
        if available >= BUFFER {
            return (BUFFER / block * block).max(len);
        }
        len = available;
        if coord != 0 {
            break;
        }
        block *= dim;
    }
    len
}

/// The sum of one run of floats; `exact` is false for values NumPy copies to its buffer
/// first (converted from another dtype, or not one run), which it sums a buffer at a time.
fn row_sum(row: &[f64], exact: bool) -> f64 {
    if exact {
        0.0 + pairwise_sum(row)
    } else {
        row.chunks(BUFFER).fold(0.0, |total, chunk| total + pairwise_sum(chunk))
    }
}

fn no_identity(minimum: bool) -> NdError {
    let name = if minimum { "minimum" } else { "maximum" };
    NdError::value(format!(
        "zero-size array to reduction operation {name} which has no identity"
    ))
}

/// The sum of every element: a count for `bool`, wrapping for `int64`, pairwise for `float64`.
pub fn sum(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Scalar> {
    Ok(match view.dtype() {
        DType::Bool => {
            let values = view.load::<u8>(budget)?;
            Scalar::Int(values.iter().map(|value| i64::from(*value)).sum())
        }
        DType::Int64 => {
            let values = view.load::<i64>(budget)?;
            Scalar::Int(values.iter().fold(0_i64, |total, value| total.wrapping_add(*value)))
        }
        DType::Float64 => Scalar::Float(float_total(view, budget)?.0),
    })
}

/// The arithmetic mean of every element as a float; `nan` for an empty array.
pub fn mean(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<f64> {
    let (total, count) = float_total(view, budget)?;
    Ok(total / count as f64)
}

/// The smallest element; `nan` if any element is `nan`.
pub fn min(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Scalar> {
    extremum(view, budget, Extremum::Min)
}

/// The largest element; `nan` if any element is `nan`.
pub fn max(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Scalar> {
    extremum(view, budget, Extremum::Max)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Extremum {
    Min,
    Max,
}

impl Extremum {
    /// This extremum of `values`; `None` when there are none.
    fn of<T: Copy + Ord>(self, values: &[T]) -> Option<T> {
        match self {
            Self::Min => values.iter().copied().min(),
            Self::Max => values.iter().copied().max(),
        }
    }
}

fn extremum(view: ArrayView<'_>, budget: Budget<'_>, which: Extremum) -> NdResult<Scalar> {
    let best = match view.dtype() {
        DType::Bool => which.of(&view.load::<u8>(budget)?).map(|best| Scalar::Bool(best != 0)),
        DType::Int64 => which.of(&view.load::<i64>(budget)?).map(Scalar::Int),
        DType::Float64 => float_extremum(&view.load::<f64>(budget)?, which).map(Scalar::Float),
    };
    best.ok_or_else(|| no_identity(which == Extremum::Min))
}

/// A float extremum; `nan` wins, as in NumPy.
///
/// Each cache-sized block is folded twice, once for the extremum and once for a nan
/// probe, because the two reductions only vectorise apart.
fn float_extremum(values: &[f64], which: Extremum) -> Option<f64> {
    const BLOCK: usize = 2048;
    let mut best = *values.first()?;
    let mut suspect = false;
    for block in values.chunks(BLOCK) {
        best = match which {
            Extremum::Min => lanes_fold(block, best, |best, value| if value < best { value } else { best }),
            Extremum::Max => lanes_fold(block, best, |best, value| if value > best { value } else { best }),
        };
        // `x * 0.0` is nan, rather than zero, only for nan and the infinities.
        suspect |= lanes_fold(block, 0.0, |total, x| total + x * 0.0) != 0.0;
    }
    Some(if suspect && values.iter().any(|value| value.is_nan()) {
        f64::NAN
    } else {
        best
    })
}

/// Folds `values` with an associative, commutative `pick` over independent lanes: enough
/// of them that the loop vectorises without waiting on one accumulator.
#[inline]
fn lanes_fold(values: &[f64], first: f64, pick: impl Fn(f64, f64) -> f64) -> f64 {
    const LANES: usize = 16;
    let (chunks, rest) = values.as_chunks::<LANES>();
    let mut lanes = [first; LANES];
    for chunk in chunks {
        for lane in 0..LANES {
            lanes[lane] = pick(lanes[lane], chunk[lane]);
        }
    }
    lanes.iter().chain(rest).fold(first, |best, value| pick(best, *value))
}

/// The product of every element: wrapping for `bool` and `int64`, in index order for `float64`.
pub fn prod(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Scalar> {
    Ok(if view.dtype() == DType::Float64 {
        Scalar::Float(view.load::<f64>(budget)?.iter().product())
    } else {
        let values = view.load::<i64>(budget)?;
        Scalar::Int(values.iter().fold(1_i64, |total, value| total.wrapping_mul(*value)))
    })
}

/// `np.array_equal`: whether two arrays have the same shape and equal elements.
#[expect(clippy::float_cmp, reason = "exact equality is part of NumPy's definition")]
pub fn equal(lhs: ArrayView<'_>, rhs: ArrayView<'_>, budget: Budget<'_>) -> NdResult<bool> {
    if lhs.shape() != rhs.shape() {
        return Ok(false);
    }
    let contiguous = |view: ArrayView<'_>| view.layout().contiguous_range().is_some();
    if lhs.dtype() == rhs.dtype() && contiguous(lhs) && contiguous(rhs) {
        // Both are borrowed as they are stored, and compared as slices.
        return Ok(match lhs.dtype() {
            DType::Bool => lhs.load::<u8>(budget)? == rhs.load::<u8>(budget)?,
            DType::Int64 => lhs.load::<i64>(budget)? == rhs.load::<i64>(budget)?,
            DType::Float64 => lhs.load::<f64>(budget)? == rhs.load::<f64>(budget)?,
        });
    }
    // Otherwise element by element where they lie, so that a view is not copied to be compared.
    budget.checkpoint()?;
    let float = lhs.dtype().promote(rhs.dtype()) == DType::Float64;
    let mut equal = true;
    lhs.layout().for_each_run_with(rhs.layout(), |left, right, len| {
        let (mut left_at, mut right_at) = (left.0.cast_signed(), right.0.cast_signed());
        for _ in 0..len {
            let (a, b) = (
                lhs.scalar_at(left_at.cast_unsigned()),
                rhs.scalar_at(right_at.cast_unsigned()),
            );
            equal &= if float {
                a.as_f64() == b.as_f64()
            } else {
                a.as_i64() == b.as_i64()
            };
            left_at += left.1;
            right_at += right.1;
        }
    });
    Ok(equal)
}

/// How many truth values `all` and `any` test before they may stop.
const TRUTHS: usize = 4096;

/// Whether every element is true; true for an empty array.
pub fn all(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<bool> {
    let truths = view.load::<u8>(budget)?;
    Ok(truths.chunks(TRUTHS).all(|block| block.iter().all(|truth| *truth != 0)))
}

/// Whether any element is true.
pub fn any(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<bool> {
    let truths = view.load::<u8>(budget)?;
    // A block is folded whole, which vectorises; the search still stops at the first true one.
    Ok(truths
        .chunks(TRUTHS)
        .any(|block| block.iter().fold(0, |seen, truth| seen | truth) != 0))
}

/// `np.var` or, with `std`, `np.std`: over the whole array or along `axis`, dividing by `N - ddof`.
///
/// Follows NumPy step for step, so the result matches it exactly.
pub fn variance(view: ArrayView<'_>, axis: Option<usize>, ddof: f64, std: bool, budget: Budget<'_>) -> NdResult<Array> {
    let count = axis.map_or(view.size(), |axis| view.shape()[axis]);
    let means = match axis {
        None => Array::contiguous(f64::into_storage(vec![mean(view, budget)?]), Dims::new()),
        Some(axis) => {
            // The means keep the axis with length one, so they broadcast against the array.
            let (storage, _) = reduce_axis(Reduce::Mean, view, axis, budget)?.into_parts();
            let mut shape = Dims::from_slice(view.shape());
            shape[axis] = 1;
            Array::contiguous(storage, shape)
        }
    };
    // NumPy lays the deviations out as the array lies in memory, which decides the order they are
    // added in: they are computed with the axes in that order and then seen with them put back.
    let order = view.layout().memory_order();
    let walk = view.layout().permuted(&order);
    let means_walk = match axis {
        None => means.layout().clone(),
        Some(_) => means.layout().permuted(&order),
    };
    let source = Operand::Array(ArrayView::new(view.storage(), &walk));
    let means = Operand::Array(ArrayView::new(means.view().storage(), &means_walk));
    let deviations = binary(BinaryOp::Sub, source, means, budget)?;
    let deviations = Operand::Array(deviations.view());
    let squares = binary(BinaryOp::Mul, deviations, deviations, budget)?;
    let mut inverse = order.clone();
    for (position, axis) in order.iter().enumerate() {
        inverse[*axis] = position;
    }
    let restored = squares.layout().permuted(&inverse);
    let squares = ArrayView::new(squares.view().storage(), &restored);
    let total = match axis {
        None => Array::contiguous(f64::into_storage(vec![sum(squares, budget)?.as_f64()]), Dims::new()),
        Some(axis) => reduce_axis(Reduce::Sum, squares, axis, budget)?,
    };
    // Not `f64::max`, which would turn a `nan` from `ddof` into zero.
    let freedom = count as f64 - ddof;
    let divisor = Scalar::Float(if freedom < 0.0 { 0.0 } else { freedom });
    let variance = binary(
        BinaryOp::TrueDiv,
        Operand::Array(total.view()),
        Operand::Scalar(divisor),
        budget,
    )?;
    if std {
        unary(UnaryOp::Sqrt, variance.view(), budget)
    } else {
        Ok(variance)
    }
}

/// A copy of `view` with the distinct `axes` merged into one last axis, for a reduction over them.
pub fn merge_axes(view: ArrayView<'_>, axes: &[usize], budget: Budget<'_>) -> NdResult<Array> {
    let ndim = view.shape().len();
    let kept = (0..ndim).filter(|axis| !axes.contains(axis));
    let order: Dims = kept.chain(axes.iter().copied()).collect();
    let layout = view.layout().permuted(&order);
    let (outer, merged) = layout.shape().split_at(ndim - axes.len());
    let mut shape = Dims::from_slice(outer);
    shape.push(Layout::contiguous(merged.into()).size());
    ArrayView::new(view.storage(), &layout).reshape(shape, budget)
}

/// `np.cumsum` or, with `product`, `np.cumprod`: the running totals in C order, or along `axis`.
pub fn cumulative(view: ArrayView<'_>, axis: Option<usize>, product: bool, budget: Budget<'_>) -> NdResult<Array> {
    // In C order the elements along an axis are `step` apart, in blocks of the axis length times that.
    let (shape, step, block) = match axis {
        None => (Dims::from_slice(&[view.size()]), 1, view.size()),
        Some(axis) => {
            let step = Layout::contiguous(Dims::from_slice(&view.shape()[axis + 1..])).size();
            (
                Dims::from_slice(view.shape()),
                step,
                step.saturating_mul(view.shape()[axis]),
            )
        }
    };
    let storage = if view.dtype() == DType::Float64 {
        let mut values = view.load::<f64>(budget)?.into_owned_within(budget)?;
        if product {
            accumulate(&mut values, block, step, |total, value| total * value);
        } else {
            accumulate(&mut values, block, step, |total, value| total + value);
        }
        f64::into_storage(values)
    } else {
        let mut values = view.load::<i64>(budget)?.into_owned_within(budget)?;
        if product {
            accumulate(&mut values, block, step, i64::wrapping_mul);
        } else {
            accumulate(&mut values, block, step, i64::wrapping_add);
        }
        i64::into_storage(values)
    };
    Ok(Array::contiguous(storage, shape))
}

/// Folds each element into the one `step` after it, within every run of `block` values.
fn accumulate<T: Copy>(values: &mut [T], block: usize, step: usize, fold: impl Fn(T, T) -> T) {
    if !values.is_empty() {
        for block in values.chunks_exact_mut(block) {
            for index in step..block.len() {
                block[index] = fold(block[index - step], block[index]);
            }
        }
    }
}

/// `np.median` of every element, or along `axis`; `nan` for no elements or any `nan`.
pub fn median(view: ArrayView<'_>, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    let (layout, len, shape) = match axis {
        None => (None, view.size(), Dims::new()),
        Some(axis) => {
            let mut shape = Dims::from_slice(view.shape());
            (Some(view.layout().axis_last(axis)), shape.remove(axis), shape)
        }
    };
    let layout = layout.as_ref().unwrap_or(view.layout());
    let mut values = view.load_as::<f64>(layout, budget)?.into_owned_within(budget)?;
    let size = Layout::checked_size(&shape)?;
    budget.reserve::<f64>(size)?;
    let medians = if len == 0 {
        vec![f64::NAN; size]
    } else {
        values.chunks_exact_mut(len).map(median_of).collect()
    };
    Ok(Array::contiguous(f64::into_storage(medians), shape))
}

/// The median of `values`, which it reorders.
#[expect(
    clippy::manual_midpoint,
    reason = "NumPy adds the two middle values and halves, overflow included"
)]
fn median_of(values: &mut [f64]) -> f64 {
    if values.is_empty() || values.iter().any(|value| value.is_nan()) {
        f64::NAN
    } else {
        // Only the middle is put in place: everything before it is no larger.
        let (middle, even) = (values.len() / 2, values.len().is_multiple_of(2));
        let (below, upper, _) = values.select_nth_unstable_by(middle, f64::total_cmp);
        if even {
            // The lower of the two middle values is the largest of those below.
            let lower = below.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            (lower + *upper) / 2.0
        } else {
            *upper
        }
    }
}

/// A reduction over the whole array, as a 0-d array, or along `axis`.
pub fn reduce(kind: Reduce, view: ArrayView<'_>, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    let Some(axis) = axis else {
        let whole = match kind {
            Reduce::Sum => sum(view, budget)?,
            Reduce::Mean => Scalar::Float(mean(view, budget)?),
            Reduce::Min => min(view, budget)?,
            Reduce::Max => max(view, budget)?,
            Reduce::Prod => prod(view, budget)?,
            Reduce::All => Scalar::Bool(all(view, budget)?),
            Reduce::Any => Scalar::Bool(any(view, budget)?),
        };
        return filled(Dims::new(), whole, budget);
    };
    reduce_axis(kind, view, axis, budget)
}

/// `np.argmax` (or `np.argmin`): the index of the first largest element in C order, or along
/// `axis`; the first `nan` wins.
pub fn arg_extremum(view: ArrayView<'_>, axis: Option<usize>, largest: bool, budget: Budget<'_>) -> NdResult<Array> {
    let (layout, len, shape) = match axis {
        None => (None, view.size(), Dims::new()),
        Some(axis) => {
            let mut shape = Dims::from_slice(view.shape());
            (Some(view.layout().axis_last(axis)), shape.remove(axis), shape)
        }
    };
    if len == 0 {
        let name = if largest { "argmax" } else { "argmin" };
        return Err(NdError::value(format!("attempt to get {name} of an empty sequence")));
    }
    let layout = layout.as_ref().unwrap_or(view.layout());
    budget.reserve::<i64>(view.size() / len)?;
    let indices = match view.dtype() {
        DType::Bool => arg_rows(&view.load_as::<u8>(layout, budget)?, len, largest),
        DType::Int64 => arg_rows(&view.load_as::<i64>(layout, budget)?, len, largest),
        DType::Float64 => arg_rows(&view.load_as::<f64>(layout, budget)?, len, largest),
    };
    Ok(Array::contiguous(i64::into_storage(indices), shape))
}

/// The index of the extremum of each run of `len` values.
fn arg_rows<T: Elem>(values: &[T], len: usize, largest: bool) -> Vec<i64> {
    let arg = |row: &[T]| {
        let (mut best, mut top) = (0, row[0]);
        for (index, value) in row.iter().enumerate() {
            if is_nan(&top) {
                break;
            }
            let better = if largest { *value > top } else { *value < top };
            if better || is_nan(value) {
                (best, top) = (index, *value);
            }
        }
        i64::try_from(best).unwrap_or(i64::MAX)
    };
    values.chunks_exact(len).map(arg).collect()
}

/// `np.dot` of operands with up to two axes: the inner, matrix-vector or matrix product, or with a
/// 0-d operand the elementwise one.
pub fn dot(lhs: ArrayView<'_>, rhs: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let (left, right) = (lhs.shape(), rhs.shape());
    if left.is_empty() || right.is_empty() {
        return binary(BinaryOp::Mul, Operand::Array(lhs), Operand::Array(rhs), budget);
    }
    if !(1..=2).contains(&left.len()) || !(1..=2).contains(&right.len()) {
        return Err(NdError::unsupported(
            "dot is only supported for operands with one or two dimensions",
        ));
    }
    // A 1-D operand is a row on the left and a column on the right.
    let (rows, inner) = if left.len() == 2 {
        (left[0], left[1])
    } else {
        (1, left[0])
    };
    let (matched, columns) = if right.len() == 2 {
        (right[0], right[1])
    } else {
        (right[0], 1)
    };
    if inner != matched {
        return Err(NdError::value(format!(
            "shapes {} and {} not aligned: {inner} (dim {}) != {matched} (dim 0)",
            lhs.layout().compact_shape(),
            rhs.layout().compact_shape(),
            left.len() - 1
        )));
    }
    let mut shape = Dims::new();
    shape.extend(left[..left.len() - 1].iter().chain(&right[1..]).copied());
    let sizes = (rows, inner, columns);
    budget.reserve::<i64>(Layout::checked_size(&shape)?)?;
    let storage = match lhs.dtype().promote(rhs.dtype()) {
        DType::Float64 => {
            let (a, b) = (lhs.load::<f64>(budget)?, rhs.load::<f64>(budget)?);
            f64::into_storage(if columns == 1 && inner > 0 {
                a.chunks_exact(inner).map(|row| float_dot(row, &b)).collect()
            } else {
                product(&a, &b, sizes, budget, |total, a, b| total + a * b)?
            })
        }
        dtype => {
            let (a, b) = (lhs.load::<i64>(budget)?, rhs.load::<i64>(budget)?);
            let totals = product(&a, &b, sizes, budget, |total: i64, a, b| {
                total.wrapping_add(a.wrapping_mul(b))
            })?;
            if dtype == DType::Bool {
                budget.reserve::<u8>(totals.len())?;
                u8::into_storage(totals.iter().map(|total| u8::from(*total != 0)).collect())
            } else {
                i64::into_storage(totals)
            }
        }
    };
    Ok(Array::contiguous(storage, shape))
}

/// The matrix product of `a`, `rows` by `inner`, and `b`, `inner` by `columns`, in C order.
///
/// Each row of `a` scales and adds the rows of `b`, a loop that vectorises.
fn product<T: Elem>(
    a: &[T],
    b: &[T],
    (rows, inner, columns): (usize, usize, usize),
    budget: Budget<'_>,
    fused: impl Fn(T, T, T) -> T,
) -> NdResult<Vec<T>> {
    // How many multiplications run between two checks that the caller still allows the work.
    const POLL: usize = 1 << 20;
    let mut out = vec![T::default(); rows * columns];
    if inner > 0 && columns > 0 {
        let mut work = 0;
        for (a_row, out_row) in a.chunks_exact(inner).zip(out.chunks_exact_mut(columns)) {
            for (scale, b_row) in a_row.iter().zip(b.chunks_exact(columns)) {
                for (total, value) in out_row.iter_mut().zip(b_row) {
                    *total = fused(*total, *scale, *value);
                }
            }
            work += inner * columns;
            if work >= POLL {
                work = 0;
                budget.checkpoint()?;
            }
        }
    }
    Ok(out)
}

/// A dot product with eight independent accumulators so the loop vectorises.
fn float_dot(a: &[f64], b: &[f64]) -> f64 {
    let (a_chunks, a_rest) = a.as_chunks::<8>();
    let (b_chunks, b_rest) = b.as_chunks::<8>();
    let mut lanes = [0.0_f64; 8];
    for (a, b) in a_chunks.iter().zip(b_chunks) {
        for lane in 0..8 {
            lanes[lane] += a[lane] * b[lane];
        }
    }
    let head = ((lanes[0] + lanes[1]) + (lanes[2] + lanes[3])) + ((lanes[4] + lanes[5]) + (lanes[6] + lanes[7]));
    a_rest.iter().zip(b_rest).fold(head, |total, (a, b)| total + a * b)
}

/// NumPy's pairwise summation, reproduced step for step so sums match it bit for bit.
fn pairwise_sum(values: &[f64]) -> f64 {
    const BLOCK: usize = 128;
    let len = values.len();
    if len < 8 {
        // Starting from -0.0 keeps the sum of negative zeros negative.
        values.iter().fold(-0.0, |total, value| total + value)
    } else if len <= BLOCK {
        let (chunks, rest) = values.as_chunks::<8>();
        let mut lanes = chunks[0];
        for chunk in &chunks[1..] {
            for lane in 0..8 {
                lanes[lane] += chunk[lane];
            }
        }
        let head = ((lanes[0] + lanes[1]) + (lanes[2] + lanes[3])) + ((lanes[4] + lanes[5]) + (lanes[6] + lanes[7]));
        rest.iter().fold(head, |total, value| total + value)
    } else {
        let mut half = len / 2;
        half -= half % 8;
        pairwise_sum(&values[..half]) + pairwise_sum(&values[half..])
    }
}
