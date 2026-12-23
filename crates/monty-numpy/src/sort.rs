//! Sorting: `np.sort`, `np.argsort` and `np.unique`.

use std::cmp::Ordering;

use smallvec::smallvec;

use crate::{
    array::{Array, ArrayView, Elem, IntoOwnedWithin},
    dtype::DType,
    error::{Budget, NdResult},
    layout::Dims,
    storage::Storage,
};

/// `np.sort`: a copy sorted along `axis`, or the flattened array sorted for no axis.
pub fn sort(view: ArrayView<'_>, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    along(view, axis, budget, |rows, len| match rows.dtype() {
        DType::Bool => sorted_rows::<u8>(rows, len, budget),
        DType::Int64 => sorted_rows::<i64>(rows, len, budget),
        DType::Float64 => sorted_rows::<f64>(rows, len, budget),
    })
}

/// Sorts runs of `len` elements of `view` with `sort_rows`, `axis` being moved last for it and back after.
fn along(
    view: ArrayView<'_>,
    axis: Option<usize>,
    budget: Budget<'_>,
    sort_rows: impl FnOnce(ArrayView<'_>, usize) -> NdResult<Storage>,
) -> NdResult<Array> {
    let Some(axis) = axis else {
        // In C order the flattened array is one run.
        let storage = sort_rows(view, view.size().max(1))?;
        let len = storage.len();
        return Ok(Array::contiguous(storage, smallvec![len]));
    };
    let moved = view.layout().axis_last(axis);
    let storage = sort_rows(ArrayView::new(view.storage(), &moved), view.shape()[axis].max(1))?;
    let sorted = Array::contiguous(storage, moved.shape().into());
    let last = view.shape().len() - 1;
    if axis == last {
        Ok(sorted)
    } else {
        let mut order: Dims = (0..last).collect();
        order.insert(axis, last);
        let back = sorted.layout().permuted(&order);
        ArrayView::new(sorted.view().storage(), &back).copy(budget)
    }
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

/// `np.argsort`: the indices that sort each run along `axis`, or the flattened array for no axis;
/// equal elements keep their order.
pub fn argsort(view: ArrayView<'_>, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    along(view, axis, budget, |rows, len| {
        budget.reserve::<i64>(rows.size().saturating_mul(2))?;
        Ok(i64::into_storage(match rows.dtype() {
            DType::Bool => argsort_rows(&rows.load::<u8>(budget)?, len),
            DType::Int64 => argsort_rows(&rows.load::<i64>(budget)?, len),
            DType::Float64 => argsort_rows(&rows.load::<f64>(budget)?, len),
        }))
    })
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
