//! Sorting: `np.sort`, `np.argsort` and `np.unique`.

use std::cmp::Ordering;

use crate::{
    array::{Array, ArrayView, Elem, IntoOwnedWithin},
    dtype::DType,
    error::{Budget, NdResult},
    layout::Dims,
    storage::Storage,
};

/// `np.sort`: a copy sorted along the last axis.
pub fn sort(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let len = view.shape().last().copied().unwrap_or(1).max(1);
    let storage = match view.dtype() {
        DType::Bool => sorted_rows::<u8>(view, len, budget)?,
        DType::Int64 => sorted_rows::<i64>(view, len, budget)?,
        DType::Float64 => sorted_rows::<f64>(view, len, budget)?,
    };
    Ok(Array::contiguous(storage, view.shape().into()))
}

fn sorted_rows<T: Elem>(view: ArrayView<'_>, len: usize, budget: Budget<'_>) -> NdResult<Storage> {
    let mut values = view.load::<T>(budget)?.into_owned_within(budget)?;
    // A stable sort also asks for scratch space of half a row.
    budget.reserve::<T>(len.min(values.len()))?;
    for row in values.chunks_exact_mut(len) {
        row.sort_by(sort_order);
    }
    Ok(T::into_storage(values))
}

/// `np.argsort`: the indices that sort each run along the last axis; equal elements keep their order.
pub fn argsort(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let len = view.shape().last().copied().unwrap_or(1).max(1);
    budget.reserve::<i64>(view.size().saturating_mul(2))?;
    let indices = match view.dtype() {
        DType::Bool => argsort_rows(&view.load::<u8>(budget)?, len),
        DType::Int64 => argsort_rows(&view.load::<i64>(budget)?, len),
        DType::Float64 => argsort_rows(&view.load::<f64>(budget)?, len),
    };
    Ok(Array::contiguous(i64::into_storage(indices), view.shape().into()))
}

fn argsort_rows<T: Elem>(values: &[T], len: usize) -> Vec<i64> {
    let mut indices = Vec::with_capacity(values.len());
    let mut order: Vec<usize> = Vec::with_capacity(len.min(values.len()));
    for row in values.chunks_exact(len) {
        order.clear();
        order.extend(0..len);
        order.sort_by(|a, b| sort_order(&row[*a], &row[*b]));
        indices.extend(order.iter().map(|index| i64::try_from(*index).unwrap_or(i64::MAX)));
    }
    indices
}

/// `np.unique`: the distinct elements in sorted order, as a 1-D array; every `nan` counts as one value.
pub fn unique(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let storage = match view.dtype() {
        DType::Bool => distinct::<u8>(view, budget)?,
        DType::Int64 => distinct::<i64>(view, budget)?,
        DType::Float64 => distinct::<f64>(view, budget)?,
    };
    let len = storage.len();
    Ok(Array::contiguous(storage, Dims::from_slice(&[len])))
}

fn distinct<T: Elem>(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Storage> {
    let mut values = view.load::<T>(budget)?.into_owned_within(budget)?;
    budget.reserve::<T>(values.len())?;
    values.sort_by(sort_order);
    values.dedup_by(|a, b| sort_order(a, b) == Ordering::Equal);
    Ok(T::into_storage(values))
}

/// Whether a value is unordered against itself, as only a float `nan` is.
pub(crate) fn is_nan<T: PartialOrd>(value: &T) -> bool {
    value.partial_cmp(value).is_none()
}

/// NumPy's sort order: ascending, with `nan` last.
pub(crate) fn sort_order<T: PartialOrd>(a: &T, b: &T) -> Ordering {
    a.partial_cmp(b).unwrap_or_else(|| is_nan(a).cmp(&is_nan(b)))
}
