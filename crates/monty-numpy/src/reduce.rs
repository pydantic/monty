use std::borrow::Cow;

use crate::{
    array::{Array, ArrayView, Elem, IntoOwnedWithin},
    dtype::{DType, Scalar},
    elementwise::{float_maximum, float_minimum},
    error::{Budget, NdError, NdResult},
    layout::{Dims, Layout},
};

/// A reduction [`reduce_axis`] can apply along one axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reduce {
    Sum,
    Mean,
    Min,
    Max,
}

/// Reduces `view` along `axis`, which must be one of its axes; the result has the other axes.
pub fn reduce_axis(kind: Reduce, view: ArrayView<'_>, axis: usize, budget: Budget<'_>) -> NdResult<Array> {
    let len = view.shape()[axis];
    let mut shape = Dims::from_slice(view.shape());
    shape.remove(axis);
    let storage = match (kind, view.dtype()) {
        (Reduce::Min | Reduce::Max, _) if len == 0 => return Err(no_identity(kind == Reduce::Min)),
        (Reduce::Sum, DType::Float64) => f64::into_storage(float_sums(view, axis, budget)?),
        (Reduce::Sum, _) => i64::into_storage(fold_axis(view, axis, budget, i64::wrapping_add)?),
        (Reduce::Mean, _) => {
            let mut sums = float_sums(view, axis, budget)?;
            for total in &mut sums {
                *total /= len as f64;
            }
            f64::into_storage(sums)
        }
        (Reduce::Min, DType::Bool) => u8::into_storage(fold_axis(view, axis, budget, |a: u8, b| a & b)?),
        (Reduce::Max, DType::Bool) => u8::into_storage(fold_axis(view, axis, budget, |a: u8, b| a | b)?),
        (Reduce::Min, DType::Int64) => i64::into_storage(fold_axis(view, axis, budget, i64::min)?),
        (Reduce::Max, DType::Int64) => i64::into_storage(fold_axis(view, axis, budget, i64::max)?),
        (Reduce::Min, DType::Float64) => f64::into_storage(float_extrema(view, axis, budget, Extremum::Min)?),
        (Reduce::Max, DType::Float64) => f64::into_storage(float_extrema(view, axis, budget, Extremum::Max)?),
    };
    Ok(Array::new(storage, Layout::contiguous(shape)))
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
        let mut sums = fold_axis(view, axis, budget, |total: f64, value| total + value)?;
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
            Extremum::Min => fold_axis(view, axis, budget, float_minimum),
            Extremum::Max => fold_axis(view, axis, budget, float_maximum),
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

/// Folds the slices along `axis` into one, in index order; zeros when the axis is empty.
fn fold_axis<T: Elem>(
    view: ArrayView<'_>,
    axis: usize,
    budget: Budget<'_>,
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
        Ok(vec![T::default(); size])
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

/// The sum of one run of floats; `exact` is false for values converted from another dtype,
/// which NumPy sums one conversion buffer at a time.
fn row_sum(row: &[f64], exact: bool) -> f64 {
    if exact {
        0.0 + pairwise_sum(row)
    } else {
        row.chunks(8192).fold(0.0, |total, chunk| total + pairwise_sum(chunk))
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
        DType::Float64 => Scalar::Float(0.0 + pairwise_sum(&view.load::<f64>(budget)?)),
    })
}

/// The arithmetic mean of every element as a float; `nan` for an empty array.
pub fn mean(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<f64> {
    let values = view.load::<f64>(budget)?;
    Ok(row_sum(&values, view.dtype() == DType::Float64) / values.len() as f64)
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
    /// Whichever of `best` and `value` this extremum keeps.
    #[inline]
    fn pick<T: PartialOrd>(self, best: T, value: T) -> T {
        let replace = match self {
            Self::Min => value < best,
            Self::Max => value > best,
        };
        if replace { value } else { best }
    }
}

fn extremum(view: ArrayView<'_>, budget: Budget<'_>, which: Extremum) -> NdResult<Scalar> {
    let best = match view.dtype() {
        DType::Bool => {
            let values = view.load::<u8>(budget)?;
            values
                .iter()
                .copied()
                .reduce(|best, value| which.pick(best, value))
                .map(|best| Scalar::Bool(best != 0))
        }
        DType::Int64 => {
            let values = view.load::<i64>(budget)?;
            values
                .iter()
                .copied()
                .reduce(|best, value| which.pick(best, value))
                .map(Scalar::Int)
        }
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

/// The inner product of two 1-D arrays.
pub fn dot(lhs: ArrayView<'_>, rhs: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Scalar> {
    if lhs.shape().len() != 1 || rhs.shape().len() != 1 {
        return Err(NdError::unsupported("dot is only supported for 1-D arrays"));
    }
    if lhs.size() != rhs.size() {
        return Err(NdError::value(format!(
            "shapes ({},) and ({},) not aligned: {} (dim 0) != {} (dim 0)",
            lhs.size(),
            rhs.size(),
            lhs.size(),
            rhs.size()
        )));
    }
    Ok(match lhs.dtype().promote(rhs.dtype()) {
        DType::Bool => {
            let (a, b) = (lhs.load::<u8>(budget)?, rhs.load::<u8>(budget)?);
            Scalar::Bool(a.iter().zip(b.iter()).any(|(a, b)| a & b != 0))
        }
        DType::Int64 => {
            let (a, b) = (lhs.load::<i64>(budget)?, rhs.load::<i64>(budget)?);
            let total = a
                .iter()
                .zip(b.iter())
                .fold(0_i64, |total, (a, b)| total.wrapping_add(a.wrapping_mul(*b)));
            Scalar::Int(total)
        }
        DType::Float64 => {
            let (a, b) = (lhs.load::<f64>(budget)?, rhs.load::<f64>(budget)?);
            Scalar::Float(float_dot(&a, &b))
        }
    })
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
