use crate::{
    array::ArrayView,
    dtype::{DType, Scalar},
    error::{Budget, NdError, NdResult},
};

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
    let total = if view.dtype() == DType::Float64 {
        0.0 + pairwise_sum(&values)
    } else {
        // NumPy casts other dtypes through a buffer of this many elements, summing each fill pairwise.
        values
            .chunks(8192)
            .fold(0.0, |total, chunk| total + pairwise_sum(chunk))
    };
    Ok(total / values.len() as f64)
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
    best.ok_or_else(|| {
        let name = if which == Extremum::Min { "minimum" } else { "maximum" };
        NdError::value(format!(
            "zero-size array to reduction operation {name} which has no identity"
        ))
    })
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
