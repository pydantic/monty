use smallvec::{SmallVec, smallvec};

use crate::{
    array::{Array, ArrayView, Elem},
    assign::assign,
    dtype::{DType, Scalar},
    elementwise::Operand,
    error::{Budget, NdError, NdResult, too_big},
    index::IndexItem,
    layout::{Dims, Layout},
    storage::Storage,
};

/// An array of `shape` with every element set to `value` (`zeros`, `ones`, `full`).
pub fn filled(shape: Dims, value: Scalar, budget: Budget<'_>) -> NdResult<Array> {
    let size = Layout::checked_size(&shape)?;
    budget.reserve_bytes(size, value.dtype().itemsize())?;
    let storage = match value {
        Scalar::Bool(value) => u8::into_storage(vec![u8::from(value); size]),
        Scalar::Int(value) => i64::into_storage(vec![value; size]),
        Scalar::Float(value) => f64::into_storage(vec![value; size]),
    };
    Ok(Array::contiguous(storage, shape))
}

/// `np.eye(rows, columns, k)`: zeros with ones on the `k`-th diagonal.
pub fn eye(rows: usize, columns: usize, k: i64, dtype: DType, budget: Budget<'_>) -> NdResult<Array> {
    let shape = Dims::from_slice(&[rows, columns]);
    let (mut storage, layout) = filled(shape, Scalar::Bool(false).cast(dtype), budget)?.into_parts();
    // The diagonal starts `k` columns right of the corner, or `-k` rows below it.
    let (first_row, first_column) = match usize::try_from(k) {
        Ok(right) => (0, right),
        Err(_) => (usize::try_from(k.unsigned_abs()).unwrap_or(usize::MAX), 0),
    };
    let on_diagonal = rows.saturating_sub(first_row).min(columns.saturating_sub(first_column));
    for step in 0..on_diagonal {
        storage.set((first_row + step) * columns + first_column + step, Scalar::Bool(true));
    }
    Ok(Array::new(storage, layout))
}

/// `np.concatenate`: joins arrays along `axis`, which they all have; the other axes must match.
pub fn concatenate(views: &[ArrayView<'_>], axis: usize, budget: Budget<'_>) -> NdResult<Array> {
    let Some(first) = views.first() else {
        return Err(NdError::value("need at least one array to concatenate"));
    };
    if first.shape().is_empty() {
        return Err(NdError::value("zero-dimensional arrays cannot be concatenated"));
    }
    let ndim = first.shape().len();
    if axis >= ndim {
        return Err(NdError::value(format!(
            "axis {axis} is out of bounds for array of dimension {ndim}"
        )));
    }
    let mut shape = Dims::from_slice(first.shape());
    let mut dtype = first.dtype();
    for (index, view) in views.iter().enumerate().skip(1) {
        if view.shape().len() != ndim {
            return Err(NdError::value(format!(
                "all the input arrays must have same number of dimensions, but the array at index 0 has {ndim} dimension(s) and the array at index {index} has {} dimension(s)",
                view.shape().len()
            )));
        }
        for (dim, (have, want)) in view.shape().iter().zip(first.shape()).enumerate() {
            if dim != axis && have != want {
                return Err(NdError::value(format!(
                    "all the input array dimensions except for the concatenation axis must match exactly, but along dimension {dim}, the array at index 0 has size {want} and the array at index {index} has size {have}"
                )));
            }
        }
        shape[axis] = shape[axis].checked_add(view.shape()[axis]).ok_or_else(too_big)?;
        dtype = dtype.promote(view.dtype());
    }
    let (mut storage, layout) = filled(shape, Scalar::Bool(false).cast(dtype), budget)?.into_parts();
    let whole = IndexItem::Slice {
        start: None,
        stop: None,
        step: None,
    };
    let mut key: SmallVec<[IndexItem; 4]> = smallvec![whole; axis + 1];
    let mut start = 0_i64;
    for view in views {
        let len = i64::try_from(view.shape()[axis]).map_err(|_| too_big())?;
        let stop = start.checked_add(len).ok_or_else(too_big)?;
        key[axis] = IndexItem::Slice {
            start: Some(start),
            stop: Some(stop),
            step: None,
        };
        assign(&mut storage, &layout.index(&key)?, Operand::Array(*view), budget)?;
        start = stop;
    }
    Ok(Array::new(storage, layout))
}

/// `numpy.arange`: `int64` when every argument is an integer, `float64` otherwise, then cast to `dtype`.
///
/// NumPy fills the first two elements in the result dtype and extrapolates from their difference.
pub fn arange(start: Scalar, stop: Scalar, step: Scalar, dtype: Option<DType>, budget: Budget<'_>) -> NdResult<Array> {
    let native = start.dtype().promote(stop.dtype()).promote(step.dtype());
    let storage = if native == DType::Float64 {
        let (start, stop, step) = (start.as_f64(), stop.as_f64(), step.as_f64());
        let len = float_arange_len(start, stop, step)?;
        if dtype == Some(DType::Int64) {
            budget.reserve::<i64>(len)?;
            let first = Scalar::Float(start).as_i64();
            let delta = Scalar::Float(start + step).as_i64().wrapping_sub(first);
            int_sequence(first, delta, len)
        } else {
            budget.reserve::<f64>(len)?;
            let delta = (start + step) - start;
            let mut values: Vec<f64> = (0..len).map(|i| start + i as f64 * delta).collect();
            if let Some(first) = values.first_mut() {
                *first = start;
            }
            if let Some(second) = values.get_mut(1) {
                *second = start + step;
            }
            f64::into_storage(values)
        }
    } else {
        let (start, stop, step) = (start.as_i64(), stop.as_i64(), step.as_i64());
        if step == 0 {
            return Err(NdError::ZeroDivision("division by zero".into()));
        }
        let span = i128::from(stop) - i128::from(start);
        let wide_step = i128::from(step);
        let len = if (span > 0) == (wide_step > 0) && span != 0 {
            (span.abs() - 1) / wide_step.abs() + 1
        } else {
            0
        };
        let len = usize::try_from(len).map_err(|_| too_big())?;
        budget.reserve::<i64>(len)?;
        int_sequence(start, step, len)
    };
    let len = storage.len();
    let array = Array::new(storage, Layout::vector(len));
    match dtype.filter(|dtype| *dtype != array.view().dtype()) {
        Some(dtype) => array.view().cast(dtype, budget),
        None => Ok(array),
    }
}

/// `len` integers from `start`, `step` apart, wrapping on overflow.
fn int_sequence(start: i64, step: i64, len: usize) -> Storage {
    let mut value = start;
    i64::into_storage(
        (0..len)
            .map(|_| {
                let current = value;
                value = value.wrapping_add(step);
                current
            })
            .collect(),
    )
}

/// The length of a float `arange`: `ceil((stop - start) / step)`, at least 0.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is checked to be a small non-negative integer"
)]
fn float_arange_len(start: f64, stop: f64, step: f64) -> NdResult<usize> {
    if step == 0.0 {
        return Err(NdError::ZeroDivision("division by zero".into()));
    }
    let quotient = (stop - start) / step;
    // A quotient that underflows to zero still has the start in range, unless the step points away.
    let len = if quotient == 0.0 && stop - start != 0.0 {
        if quotient.is_sign_negative() { 0.0 } else { 1.0 }
    } else {
        quotient.ceil()
    };
    if len.is_nan() {
        Err(NdError::value("arange: cannot compute length"))
    } else if len <= 0.0 {
        Ok(0)
    } else if len >= isize::MAX as f64 {
        Err(NdError::value("Maximum allowed size exceeded"))
    } else {
        Ok(len as usize)
    }
}

/// `numpy.linspace`: `num` evenly spaced `float64` samples from `start` to `stop`.
pub fn linspace(start: f64, stop: f64, num: usize, endpoint: bool, budget: Budget<'_>) -> NdResult<Array> {
    budget.reserve::<f64>(num)?;
    let div = if endpoint { num.saturating_sub(1) } else { num };
    let delta = stop - start;
    let mut values: Vec<f64> = (0..num).map(|i| i as f64).collect();
    // NumPy scales by the step, or divides first when the step underflows to zero.
    let step = if div > 0 { delta / div as f64 } else { delta };
    for value in &mut values {
        *value = if div > 0 && step == 0.0 {
            *value / div as f64 * delta
        } else {
            *value * step
        } + start;
    }
    if endpoint && num > 1 {
        values[num - 1] = stop;
    }
    Ok(Array::new(f64::into_storage(values), Layout::vector(num)))
}
