use crate::{
    array::{Array, Elem},
    dtype::{DType, Scalar},
    error::{Budget, NdError, NdResult, too_big},
    layout::{Dims, Layout},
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

/// `numpy.arange`: `int64` when every argument is an integer, `float64` otherwise.
pub fn arange(start: Scalar, stop: Scalar, step: Scalar, budget: Budget<'_>) -> NdResult<Array> {
    let dtype = start.dtype().promote(stop.dtype()).promote(step.dtype());
    let storage = if dtype == DType::Float64 {
        let (start, stop, step) = (start.as_f64(), stop.as_f64(), step.as_f64());
        let len = float_arange_len(start, stop, step)?;
        budget.reserve::<f64>(len)?;
        // NumPy fills the first two elements and extrapolates from their difference.
        let delta = (start + step) - start;
        f64::into_storage((0..len).map(|i| start + i as f64 * delta).collect())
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
    };
    let len = storage.len();
    Ok(Array::new(storage, Layout::vector(len)))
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
    let len = ((stop - start) / step).ceil();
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
