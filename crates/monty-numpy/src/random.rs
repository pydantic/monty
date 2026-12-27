//! Random arrays, drawn from the caller's generator with the algorithms of NumPy's legacy
//! `RandomState`, so the same stream of bits gives the values NumPy would.

use crate::{
    array::{Array, ArrayView, Elem},
    error::{Budget, NdError, NdResult},
    index::take_at,
    layout::{Dims, Layout},
};

/// A stream of uniformly random 32-bit words.
pub trait BitSource {
    fn next_u32(&mut self) -> u32;

    /// A float in `[0, 1)` with 53 random bits, from two words.
    fn next_f64(&mut self) -> f64 {
        let (a, b) = (self.next_u32() >> 5, self.next_u32() >> 6);
        (f64::from(a) * 67_108_864.0 + f64::from(b)) / 9_007_199_254_740_992.0
    }

    /// An integer in `0..=max`, by rejecting masked draws above `max`.
    fn next_bounded(&mut self, max: u64) -> u64 {
        if max == 0 {
            return 0;
        }
        let mask = u64::MAX >> max.leading_zeros();
        loop {
            let low = u64::from(self.next_u32());
            let word = if u32::try_from(max).is_ok() {
                low
            } else {
                low << 32 | u64::from(self.next_u32())
            };
            if word & mask <= max {
                return word & mask;
            }
        }
    }
}

/// Floats drawn uniformly from `[low, high)`.
pub fn uniform(shape: Dims, low: f64, high: f64, bits: &mut impl BitSource, budget: Budget<'_>) -> NdResult<Array> {
    let span = high - low;
    draw(shape, budget, || low + span * bits.next_f64())
}

/// Floats drawn from the normal distribution with mean `loc` and standard deviation `scale`.
///
/// `spare` holds the second deviate of the last pair drawn, which the next draw returns.
pub fn normal(
    shape: Dims,
    (loc, scale): (f64, f64),
    bits: &mut impl BitSource,
    spare: &mut Option<f64>,
    budget: Budget<'_>,
) -> NdResult<Array> {
    if scale < 0.0 {
        return Err(NdError::value("scale < 0"));
    }
    draw(shape, budget, || loc + scale * standard_normal(bits, spare))
}

/// Integers drawn uniformly from `low..=low + span`.
pub fn integers(shape: Dims, low: i64, span: u64, bits: &mut impl BitSource, budget: Budget<'_>) -> NdResult<Array> {
    draw(shape, budget, || low.wrapping_add_unsigned(bits.next_bounded(span)))
}

/// Shuffles `len` items through `swap`, by Fisher-Yates from the last position down.
pub fn shuffle(len: usize, bits: &mut impl BitSource, mut swap: impl FnMut(usize, usize)) {
    for last in (1..len).rev() {
        let other = bits.next_bounded(u64::try_from(last).unwrap_or(u64::MAX));
        swap(last, usize::try_from(other).unwrap_or(last));
    }
}

/// `np.random.permutation(len)`: `0..len` in a random order.
pub fn permutation(len: usize, bits: &mut impl BitSource, budget: Budget<'_>) -> NdResult<Array> {
    let order = order(len, bits, budget)?;
    positions_array(&order, Dims::from_slice(&[len]), budget)
}

/// A copy of `view` with its sub-arrays along the first axis in a random order.
pub fn shuffled(view: ArrayView<'_>, bits: &mut impl BitSource, budget: Budget<'_>) -> NdResult<Array> {
    let Some(len) = view.shape().first() else {
        return Err(NdError::type_("len() of unsized object"));
    };
    let order = order(*len, bits, budget)?;
    take_at(view, &order, &[*len], budget)
}

/// `np.random.choice`'s positions: `shape` draws from `0..len`, with the probabilities `p`
/// when given, and all distinct when `replace` is false.
pub fn choice(
    shape: Dims,
    len: usize,
    replace: bool,
    p: Option<ArrayView<'_>>,
    bits: &mut impl BitSource,
    budget: Budget<'_>,
) -> NdResult<Array> {
    match (p, replace) {
        (Some(p), true) => weighted(shape, len, p, bits, budget),
        (Some(_), false) => Err(NdError::unsupported(
            "choice without replacement is not supported with probabilities",
        )),
        (None, true) => integers(
            shape,
            0,
            u64::try_from(len).unwrap_or(u64::MAX).saturating_sub(1),
            bits,
            budget,
        ),
        (None, false) => {
            let count = Layout::checked_size(&shape)?;
            if count > len {
                return Err(NdError::value(
                    "Cannot take a larger sample than population when 'replace=False'",
                ));
            }
            let order = order(len, bits, budget)?;
            positions_array(&order[..count], shape, budget)
        }
    }
}

/// Positions drawn with the probabilities `p`: one per position, non-negative and summing to one.
fn weighted(
    shape: Dims,
    len: usize,
    p: ArrayView<'_>,
    bits: &mut impl BitSource,
    budget: Budget<'_>,
) -> NdResult<Array> {
    if p.shape() != [len] {
        return Err(NdError::value("'a' and 'p' must have same size"));
    }
    let weights = p.load_as::<f64>(p.layout(), budget)?;
    if weights.iter().any(|weight| weight.is_nan()) {
        return Err(NdError::value("probabilities contain NaN"));
    }
    if weights.iter().any(|weight| *weight < 0.0) {
        return Err(NdError::value("probabilities are not non-negative"));
    }
    budget.reserve::<f64>(len)?;
    let mut total = 0.0;
    let mut cumulative: Vec<f64> = weights
        .iter()
        .map(|weight| {
            total += weight;
            total
        })
        .collect();
    // NumPy's tolerance: the square root of the float64 epsilon.
    if (total - 1.0).abs() > f64::EPSILON.sqrt() {
        return Err(NdError::value("probabilities do not sum to 1"));
    }
    for bound in &mut cumulative {
        *bound /= total;
    }
    draw(shape, budget, || {
        let sample = bits.next_f64();
        i64::try_from(cumulative.partition_point(|bound| *bound <= sample)).unwrap_or(i64::MAX)
    })
}

/// `0..len` in a random order.
fn order(len: usize, bits: &mut impl BitSource, budget: Budget<'_>) -> NdResult<Vec<usize>> {
    budget.reserve::<usize>(len)?;
    let mut order: Vec<usize> = (0..len).collect();
    shuffle(len, bits, |a, b| order.swap(a, b));
    Ok(order)
}

/// An `int64` array of `shape` holding `positions`.
fn positions_array(positions: &[usize], shape: Dims, budget: Budget<'_>) -> NdResult<Array> {
    budget.reserve::<i64>(positions.len())?;
    let values: Vec<i64> = positions
        .iter()
        .map(|position| i64::try_from(*position).unwrap_or(i64::MAX))
        .collect();
    Ok(Array::contiguous(i64::into_storage(values), shape))
}

/// One deviate of the standard normal distribution, by the polar method: each pair of
/// uniform draws inside the unit circle gives two deviates, the first kept in `spare`.
pub fn standard_normal(bits: &mut impl BitSource, spare: &mut Option<f64>) -> f64 {
    spare.take().unwrap_or_else(|| {
        loop {
            let (x1, x2) = (2.0 * bits.next_f64() - 1.0, 2.0 * bits.next_f64() - 1.0);
            let r2 = x1 * x1 + x2 * x2;
            if r2 < 1.0 && r2 != 0.0 {
                let factor = (-2.0 * r2.ln() / r2).sqrt();
                *spare = Some(factor * x1);
                break factor * x2;
            }
        }
    })
}

/// An array of `shape` with each element drawn by `next`, in C order.
fn draw<T: Elem>(shape: Dims, budget: Budget<'_>, mut next: impl FnMut() -> T) -> NdResult<Array> {
    let size = Layout::checked_size(&shape)?;
    budget.reserve::<T>(size)?;
    let values: Vec<T> = (0..size).map(|_| next()).collect();
    Ok(Array::contiguous(T::into_storage(values), shape))
}
