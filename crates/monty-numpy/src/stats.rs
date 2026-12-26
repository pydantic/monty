//! Statistics, counting and searching: nan-aware reductions, quantiles, histograms,
//! interpolation, convolution and sorted lookups.

use std::{cmp::Ordering, fmt, iter};

use smallvec::smallvec;

use crate::{
    array::{Array, ArrayView, Elem, IntoOwnedWithin},
    create::{concatenate, filled, linspace},
    dtype::{DType, Scalar},
    elementwise::{BinaryOp, CompareOp, Operand, UnaryOp, binary, compare, select, unary},
    error::{Budget, NdError, NdResult},
    index::nonzero,
    layout::Dims,
    reduce::{Reduce, dot, reduce, reduce_axis, sum},
    shape::diag,
    sort::sort_order,
};

/// `np.nansum`, `np.nanmean`, `np.nanmin` and `np.nanmax`: the reduction over the elements that are not `nan`.
///
/// A slice with none gives 0 for a sum and `nan` otherwise.
pub fn nan_reduce(kind: Reduce, view: ArrayView<'_>, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    if view.dtype() != DType::Float64 {
        return reduce(kind, view, axis, budget);
    }
    let missing = unary(UnaryOp::IsNan, view, budget)?;
    let fill = match kind {
        Reduce::Min => f64::INFINITY,
        Reduce::Max => f64::NEG_INFINITY,
        _ => 0.0,
    };
    let fill = Operand::Scalar(Scalar::Float(fill));
    let cleaned = select(Operand::Array(missing.view()), fill, Operand::Array(view), budget)?;
    let present = unary(UnaryOp::LogicalNot, missing.view(), budget)?;
    let count = reduce(Reduce::Sum, present.view(), axis, budget)?;
    let count = Operand::Array(count.view());
    match kind {
        Reduce::Mean => {
            let total = reduce(Reduce::Sum, cleaned.view(), axis, budget)?;
            binary(BinaryOp::TrueDiv, Operand::Array(total.view()), count, budget)
        }
        Reduce::Min | Reduce::Max => {
            let best = reduce(kind, cleaned.view(), axis, budget)?;
            let empty = compare(CompareOp::Eq, count, Operand::Scalar(Scalar::Int(0)), budget)?;
            let nan = Operand::Scalar(Scalar::Float(f64::NAN));
            select(Operand::Array(empty.view()), nan, Operand::Array(best.view()), budget)
        }
        _ => reduce(kind, cleaned.view(), axis, budget),
    }
}

/// `np.count_nonzero(a, axis)`: how many elements are true.
pub fn count_nonzero(view: ArrayView<'_>, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    let truths = view.cast(DType::Bool, budget)?;
    reduce(Reduce::Sum, truths.view(), axis, budget)
}

/// `np.quantile` of every element at each of `fractions`, by linear interpolation.
pub fn quantiles(view: ArrayView<'_>, fractions: &[f64], budget: Budget<'_>) -> NdResult<Vec<f64>> {
    let mut values = view.load::<f64>(budget)?.into_owned_within(budget)?;
    let Some(last) = values.len().checked_sub(1) else {
        return Err(NdError::index("index -1 is out of bounds for axis 0 with size 0"));
    };
    budget.reserve::<f64>(fractions.len())?;
    let has_nan = values.iter().any(|value| value.is_nan());
    values.sort_unstable_by(f64::total_cmp);
    let quantile = |fraction: &f64| {
        let position = last as f64 * fraction;
        let below = position.floor();
        let weight = position - below;
        // `fraction` is within 0..=1, so the position is an index.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "an index within the array"
        )]
        let index = below as usize;
        let (lower, upper) = (values[index], values[(index + 1).min(last)]);
        let step = upper - lower;
        // NumPy interpolates from the nearer end.
        match weight {
            _ if has_nan => f64::NAN,
            weight if weight >= 0.5 => upper - step * (1.0 - weight),
            weight => lower + step * weight,
        }
    };
    Ok(fractions.iter().map(quantile).collect())
}

/// `np.average(a, weights=w)` over every element: the sum of the products over the sum of the weights.
pub fn weighted_average(view: ArrayView<'_>, weights: ArrayView<'_>, budget: Budget<'_>) -> NdResult<f64> {
    if view.shape() != weights.shape() {
        return Err(NdError::type_(
            "Axis must be specified when shapes of a and weights differ.",
        ));
    }
    // As floats, so that the products of large ints do not wrap.
    let (view, weights) = (
        view.cast(DType::Float64, budget)?,
        weights.cast(DType::Float64, budget)?,
    );
    let (view, weights) = (view.view(), weights.view());
    let scale = sum(weights, budget)?.as_f64();
    if scale == 0.0 {
        return Err(NdError::ZeroDivision("Weights sum to zero, can't be normalized".into()));
    }
    let products = binary(BinaryOp::Mul, Operand::Array(view), Operand::Array(weights), budget)?;
    Ok(sum(products.view(), budget)?.as_f64() / scale)
}

/// `np.bincount(x, weights, minlength)`: how often each non-negative integer occurs, or the
/// sum of its weights.
pub fn bincount(
    view: ArrayView<'_>,
    weights: Option<ArrayView<'_>>,
    minlength: usize,
    budget: Budget<'_>,
) -> NdResult<Array> {
    match view.shape().len() {
        1 => {}
        0 => return Err(NdError::value("object of too small depth for desired array")),
        _ => return Err(NdError::value("object too deep for desired array")),
    }
    // An empty list arrives as an empty float array.
    if view.dtype() == DType::Float64 && view.size() > 0 {
        return Err(NdError::type_(
            "Cannot cast array data from dtype('float64') to dtype('int64') according to the rule 'safe'",
        ));
    }
    let values = view.load::<i64>(budget)?;
    if values.iter().any(|value| *value < 0) {
        return Err(NdError::value("'list' argument must have no negative elements"));
    }
    let largest = values
        .iter()
        .copied()
        .max()
        .map_or(0, |largest| largest.cast_unsigned() + 1);
    let len = usize::try_from(largest).unwrap_or(usize::MAX).max(minlength);
    budget.reserve::<i64>(len)?;
    let bin = |value: &i64| usize::try_from(*value).unwrap_or(0);
    let storage = if let Some(weights) = weights {
        if weights.shape() != view.shape() {
            return Err(NdError::value("The weights and list don't have the same length."));
        }
        let weights = weights.load::<f64>(budget)?;
        let mut totals = vec![0.0_f64; len];
        for (value, weight) in values.iter().zip(weights.iter()) {
            totals[bin(value)] += weight;
        }
        f64::into_storage(totals)
    } else {
        let mut counts = vec![0_i64; len];
        for value in values.iter() {
            counts[bin(value)] += 1;
        }
        i64::into_storage(counts)
    };
    Ok(Array::contiguous(storage, smallvec![len]))
}

/// `np.histogram(a, bins, range)` with `bins` equal-width bins: the counts and the bin edges.
#[expect(clippy::float_cmp, reason = "exact equality is part of NumPy's definition")]
pub fn histogram(
    view: ArrayView<'_>,
    bins: usize,
    range: Option<(f64, f64)>,
    budget: Budget<'_>,
) -> NdResult<(Array, Array)> {
    if bins == 0 {
        return Err(NdError::value("`bins` must be positive, when an integer"));
    }
    let values = view.load::<f64>(budget)?;
    let (mut first, mut last) = match range {
        Some((first, last)) if first > last => {
            return Err(NdError::value("max must be larger than min in range parameter."));
        }
        Some(range) => range,
        None if values.is_empty() => (0.0, 1.0),
        None => {
            let low = values.iter().copied().fold(f64::INFINITY, f64::min);
            let high = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            // `f64::min` skips a `nan`, which NumPy's range would be.
            if values.iter().any(|value| value.is_nan()) {
                (f64::NAN, f64::NAN)
            } else {
                (low, high)
            }
        }
    };
    if !(first.is_finite() && last.is_finite()) {
        let kind = if range.is_some() { "supplied" } else { "autodetected" };
        return Err(NdError::value(format!(
            "{kind} range of [{}, {}] is not finite",
            NumpyFloat(first),
            NumpyFloat(last)
        )));
    }
    if first == last {
        (first, last) = (first - 0.5, last + 0.5);
    }
    let width = last - first;
    if !width.is_finite() {
        return Err(NdError::value(format!(
            "Too many bins for data range. Cannot create {bins} finite-sized bins."
        )));
    }
    let edges = linspace(first, last, bins + 1, true, budget)?;
    let bounds = edges.view().load::<f64>(budget)?;
    budget.reserve::<i64>(bins)?;
    let mut counts = vec![0_i64; bins];
    for value in values.iter().filter(|value| **value >= first && **value <= last) {
        // The bin by arithmetic, then moved if rounding put the value across an edge.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "between 0 and `bins`"
        )]
        let mut bin = (((value - first) / width) * bins as f64) as usize;
        bin = bin.min(bins - 1);
        if *value < bounds[bin] {
            bin -= 1;
        } else if *value >= bounds[bin + 1] && bin != bins - 1 {
            bin += 1;
        }
        counts[bin] += 1;
    }
    Ok((Array::contiguous(i64::into_storage(counts), smallvec![bins]), edges))
}

/// How NumPy prints a float in a message: `nan`, `inf` or the number.
struct NumpyFloat(f64);

impl fmt::Display for NumpyFloat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            value if value.is_nan() => f.write_str("nan"),
            value if value.is_infinite() => f.write_str(if value > 0.0 { "inf" } else { "-inf" }),
            value => write!(f, "{value:?}"),
        }
    }
}

/// `np.histogram(a, bins)` with the bin edges given: the count in each, the last one closed.
pub fn histogram_edges(view: ArrayView<'_>, edges: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let bounds = edges.load::<f64>(budget)?;
    if edges.shape().len() != 1 {
        return Err(NdError::value("`bins` must be 1d, when an array"));
    }
    if bounds.windows(2).any(|pair| pair[0] > pair[1]) {
        return Err(NdError::value("`bins` must increase monotonically, when an array"));
    }
    let bins = bounds.len().saturating_sub(1);
    budget.reserve::<i64>(bins)?;
    let mut counts = vec![0_i64; bins];
    let values = view.load::<f64>(budget)?;
    for value in values
        .iter()
        .filter(|value| bins > 0 && **value >= bounds[0] && **value <= bounds[bins])
    {
        let above = bounds.partition_point(|edge| edge <= value);
        counts[(above - 1).min(bins - 1)] += 1;
    }
    Ok(Array::contiguous(i64::into_storage(counts), smallvec![bins]))
}

/// `np.interp(x, xp, fp)`: the piecewise-linear function through the points, at each `x`.
///
/// `xp` must be increasing; outside it the first or last `fp` is returned.
#[expect(clippy::float_cmp, reason = "exact equality is part of NumPy's definition")]
pub fn interp(x: ArrayView<'_>, xp: ArrayView<'_>, fp: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let (points, values) = (xp.load::<f64>(budget)?, fp.load::<f64>(budget)?);
    let Some(last) = points.len().checked_sub(1) else {
        return Err(NdError::value("array of sample points is empty"));
    };
    if points.len() != values.len() || xp.shape().len() != 1 || fp.shape().len() != 1 {
        return Err(NdError::value("fp and xp are not of the same length."));
    }
    let at = |x: &f64| {
        let x = *x;
        if x.is_nan() {
            x
        } else if x >= points[last] {
            values[last]
        } else if x < points[0] {
            values[0]
        } else {
            // Points that are not increasing, or `nan`, can put the search anywhere: keep it inside.
            let below = points.partition_point(|point| *point <= x).clamp(1, last.max(1)) - 1;
            if last == 0 || points[below] == x {
                values[below]
            } else {
                let slope = (values[below + 1] - values[below]) / (points[below + 1] - points[below]);
                let mut result = slope * (x - points[below]) + values[below];
                // An infinite step can make the product `nan`; NumPy then tries from the other end.
                if result.is_nan() {
                    result = slope * (x - points[below + 1]) + values[below + 1];
                    if result.is_nan() && values[below] == values[below + 1] {
                        result = values[below];
                    }
                }
                result
            }
        }
    };
    let inputs = x.load::<f64>(budget)?;
    budget.reserve::<f64>(inputs.len())?;
    let results = inputs.iter().map(at).collect();
    Ok(Array::contiguous(
        f64::into_storage(results),
        Dims::from_slice(x.shape()),
    ))
}

/// Which part of the full convolution `np.convolve` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvolveMode {
    /// Every point where the inputs overlap.
    Full,
    /// The middle, as long as the longer input.
    Same,
    /// Only the points where the shorter input lies wholly inside the longer.
    Valid,
}

/// `np.convolve(a, v, mode)` of two 1-D arrays.
pub fn convolve(a: ArrayView<'_>, v: ArrayView<'_>, mode: ConvolveMode, budget: Budget<'_>) -> NdResult<Array> {
    if a.shape().len() > 1 || v.shape().len() > 1 {
        return Err(NdError::value("object too deep for desired array"));
    }
    if a.size() == 0 {
        return Err(NdError::value("a cannot be empty"));
    }
    if v.size() == 0 {
        return Err(NdError::value("v cannot be empty"));
    }
    let (long, short) = (a.size().max(v.size()), a.size().min(v.size()));
    let keep = match mode {
        ConvolveMode::Full => 0..long + short - 1,
        ConvolveMode::Same => (short - 1) / 2..(short - 1) / 2 + long,
        ConvolveMode::Valid => short - 1..long,
    };
    budget.reserve::<f64>(long + short - 1)?;
    let storage = match a.dtype().promote(v.dtype()) {
        DType::Float64 => {
            let full = convolve_full(&a.load::<f64>(budget)?, &v.load::<f64>(budget)?, budget, |t, a, b| {
                t + a * b
            })?;
            f64::into_storage(full[keep].to_vec())
        }
        DType::Int64 => {
            let fused = |total: i64, a: i64, b: i64| total.wrapping_add(a.wrapping_mul(b));
            let full = convolve_full(&a.load::<i64>(budget)?, &v.load::<i64>(budget)?, budget, fused)?;
            i64::into_storage(full[keep].to_vec())
        }
        DType::Bool => return Err(NdError::unsupported("convolve of two bool arrays is not supported")),
    };
    let len = storage.len();
    Ok(Array::contiguous(storage, smallvec![len]))
}

/// Every overlap of `a` with `v` reversed: each element of `a` scales and adds `v`.
fn convolve_full<T: Elem>(a: &[T], v: &[T], budget: Budget<'_>, fused: impl Fn(T, T, T) -> T) -> NdResult<Vec<T>> {
    // How many multiplications run between two checks that the caller still allows the work.
    const POLL: usize = 1 << 20;
    let mut out = vec![T::default(); a.len() + v.len() - 1];
    let mut work = 0;
    for (start, scale) in a.iter().enumerate() {
        for (total, value) in out[start..].iter_mut().zip(v) {
            *total = fused(*total, *scale, *value);
        }
        work += v.len();
        if work >= POLL {
            work = 0;
            budget.checkpoint()?;
        }
    }
    Ok(out)
}

/// `np.searchsorted(a, v, side)`: where each of `v` goes in sorted `a`, after equal elements when `right`.
pub fn searchsorted(a: ArrayView<'_>, v: ArrayView<'_>, right: bool, budget: Budget<'_>) -> NdResult<Array> {
    if a.shape().len() != 1 {
        return Err(NdError::value("object too deep for desired array"));
    }
    budget.reserve::<i64>(v.size())?;
    let places = if a.dtype().promote(v.dtype()) == DType::Float64 {
        places(&a.load::<f64>(budget)?, &v.load::<f64>(budget)?, right)
    } else {
        places(&a.load::<i64>(budget)?, &v.load::<i64>(budget)?, right)
    };
    Ok(Array::contiguous(
        i64::into_storage(places),
        Dims::from_slice(v.shape()),
    ))
}

fn places<T: Elem>(sorted: &[T], values: &[T], right: bool) -> Vec<i64> {
    let place = |value: &T| {
        let before = |probe: &T| match sort_order(probe, value) {
            Ordering::Less => true,
            Ordering::Equal => right,
            Ordering::Greater => false,
        };
        i64::try_from(sorted.partition_point(before)).unwrap_or(i64::MAX)
    };
    values.iter().map(place).collect()
}

/// `np.digitize(x, bins, right)`: the bin of each element, for increasing or decreasing `bins`.
pub fn digitize(x: ArrayView<'_>, bins: ArrayView<'_>, right: bool, budget: Budget<'_>) -> NdResult<Array> {
    if bins.shape().len() != 1 {
        return Err(NdError::value("object too deep for desired array"));
    }
    let edges = bins.load::<f64>(budget)?;
    let values = x.load::<f64>(budget)?;
    budget.reserve::<i64>(values.len())?;
    let indices = if edges.windows(2).all(|pair| pair[0] <= pair[1]) {
        places(&edges, &values, !right)
    } else if edges.windows(2).all(|pair| pair[0] >= pair[1]) {
        let mut reversed = edges.into_owned_within(budget)?;
        reversed.reverse();
        let len = i64::try_from(reversed.len()).unwrap_or(i64::MAX);
        places(&reversed, &values, !right)
            .iter()
            .map(|place| len - place)
            .collect()
    } else {
        return Err(NdError::value("bins must be monotonically increasing or decreasing"));
    };
    Ok(Array::contiguous(
        i64::into_storage(indices),
        Dims::from_slice(x.shape()),
    ))
}

/// `np.isin(element, test_elements)`: whether each element equals one of `test`.
pub fn isin(element: ArrayView<'_>, test: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    budget.reserve::<u8>(element.size())?;
    let found = if element.dtype().promote(test.dtype()) == DType::Float64 {
        members(
            &element.load::<f64>(budget)?,
            test.load::<f64>(budget)?.into_owned_within(budget)?,
        )
    } else {
        members(
            &element.load::<i64>(budget)?,
            test.load::<i64>(budget)?.into_owned_within(budget)?,
        )
    };
    Ok(Array::contiguous(
        u8::into_storage(found),
        Dims::from_slice(element.shape()),
    ))
}

fn members<T: Elem>(values: &[T], mut among: Vec<T>) -> Vec<u8> {
    among.sort_unstable_by(sort_order);
    let member = |value: &T| {
        let at = among.partition_point(|probe| probe < value);
        u8::from(among.get(at).is_some_and(|found| found == value))
    };
    values.iter().map(member).collect()
}

/// `np.lexsort(keys)`: the indices that sort by the last key, then the one before it, and so on.
pub fn lexsort(keys: &[ArrayView<'_>], budget: Budget<'_>) -> NdResult<Array> {
    let Some(len) = keys.first().map(|key| key.size()) else {
        return Err(NdError::type_("need sequence of keys with len > 0 in lexsort"));
    };
    if keys.iter().any(|key| key.shape() != [len]) {
        return Err(if keys.iter().any(|key| key.shape().len() != 1) {
            NdError::unsupported("lexsort is only supported for 1-D keys")
        } else {
            NdError::value("all keys need to be the same shape")
        });
    }
    budget.reserve::<usize>(len.saturating_mul(3))?;
    let mut order: Vec<usize> = (0..len).collect();
    // A stable sort by each key in turn leaves the last key as the primary one.
    for key in keys {
        if key.dtype() == DType::Float64 {
            let values = key.load::<f64>(budget)?;
            order.sort_by(|a, b| sort_order(&values[*a], &values[*b]));
        } else {
            let values = key.load::<i64>(budget)?;
            order.sort_by_key(|index| values[*index]);
        }
    }
    let indices = order
        .iter()
        .map(|index| i64::try_from(*index).unwrap_or(i64::MAX))
        .collect();
    Ok(Array::contiguous(i64::into_storage(indices), smallvec![len]))
}

/// What `np.unique` can return beside the distinct values.
pub struct Uniques {
    /// The distinct values in sorted order.
    pub values: Array,
    /// Where each first occurs in the flattened input.
    pub index: Array,
    /// For each input element, the position of its value among the distinct ones.
    pub inverse: Array,
    /// How often each occurs.
    pub counts: Array,
}

/// `np.unique` of the flattened array with its optional outputs; every `nan` counts as one value.
pub fn unique_parts(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Uniques> {
    match view.dtype() {
        DType::Bool => uniques::<u8>(view, budget),
        DType::Int64 => uniques::<i64>(view, budget),
        DType::Float64 => uniques::<f64>(view, budget),
    }
}

fn uniques<T: Elem>(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Uniques> {
    let values = view.load::<T>(budget)?;
    budget.reserve::<i64>(values.len().saturating_mul(5))?;
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|a, b| sort_order(&values[*a], &values[*b]));
    let (mut distinct, mut index, mut counts) = (Vec::new(), Vec::new(), Vec::<i64>::new());
    let mut inverse = vec![0_i64; values.len()];
    for (place, position) in order.iter().enumerate() {
        let value = values[*position];
        let repeated = place > 0 && sort_order(&values[order[place - 1]], &value).is_eq();
        if repeated {
            *counts.last_mut().unwrap_or(&mut 0) += 1;
        } else {
            distinct.push(value);
            index.push(i64::try_from(*position).unwrap_or(i64::MAX));
            counts.push(1);
        }
        inverse[*position] = i64::try_from(distinct.len() - 1).unwrap_or(i64::MAX);
    }
    let len = distinct.len();
    Ok(Uniques {
        values: Array::contiguous(T::into_storage(distinct), smallvec![len]),
        index: Array::contiguous(i64::into_storage(index), smallvec![len]),
        inverse: Array::contiguous(i64::into_storage(inverse), Dims::from_slice(view.shape())),
        counts: Array::contiguous(i64::into_storage(counts), smallvec![len]),
    })
}

/// `np.argwhere(a)`: one row of indices per true element.
pub fn argwhere(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let axes = nonzero(view, budget)?;
    // A 0-d array has no axes: it gives one row without columns when it is true.
    let scalar = usize::from(view.first().is_some_and(Scalar::as_bool));
    let (count, ndim) = (axes.first().map_or(scalar, |axis| axis.view().size()), axes.len());
    budget.reserve::<i64>(count.saturating_mul(ndim))?;
    let mut rows = vec![0_i64; count * ndim];
    for (axis, indices) in axes.iter().enumerate() {
        let indices = indices.view().load::<i64>(budget)?;
        for (row, index) in indices.iter().enumerate() {
            rows[row * ndim + axis] = *index;
        }
    }
    Ok(Array::contiguous(i64::into_storage(rows), smallvec![count, ndim]))
}

/// `np.nan_to_num(x, nan, posinf, neginf)`: `nan` and the infinities replaced by numbers.
pub fn nan_to_num(view: ArrayView<'_>, nan: f64, infinities: (f64, f64), budget: Budget<'_>) -> NdResult<Array> {
    if view.dtype() != DType::Float64 {
        return view.copy(budget);
    }
    let mut values = view.load::<f64>(budget)?.into_owned_within(budget)?;
    for value in &mut values {
        *value = match *value {
            value if value.is_nan() => nan,
            f64::INFINITY => infinities.0,
            f64::NEG_INFINITY => infinities.1,
            value => value,
        };
    }
    Ok(Array::contiguous(
        f64::into_storage(values),
        Dims::from_slice(view.shape()),
    ))
}

/// `np.cov(m, y)`: the covariance of the variables in the rows of `m`, and of `y` when given.
///
/// One variable gives a 0-d array. The matrix product can differ from NumPy's in the last bit.
pub fn cov(m: ArrayView<'_>, y: Option<ArrayView<'_>>, budget: Budget<'_>) -> NdResult<Array> {
    if m.shape().len() > 2 || y.is_some_and(|y| y.shape().len() > 2) {
        return Err(NdError::value("m has more than 2 dimensions"));
    }
    // Each operand becomes rows of observations: its own, or one row for a 1-D array.
    let rows = |view: ArrayView<'_>| {
        let shape = if view.shape().len() == 2 {
            Dims::from_slice(view.shape())
        } else {
            smallvec![1, view.size()]
        };
        view.reshape(shape, budget)
    };
    let (m, y) = (rows(m)?, y.map(rows).transpose()?);
    let views: Vec<ArrayView<'_>> = iter::once(&m).chain(&y).map(Array::view).collect();
    let table = concatenate(&views, 0, budget)?.view().cast(DType::Float64, budget)?;
    let [variables, observations] = *table.view().shape() else {
        unreachable!("the rows are 2-D");
    };
    let means = reduce_axis(Reduce::Mean, table.view(), 1, budget)?;
    let means = means.view().reshape(smallvec![variables, 1], budget)?;
    let centred = binary(
        BinaryOp::Sub,
        Operand::Array(table.view()),
        Operand::Array(means.view()),
        budget,
    )?;
    let transposed = centred.layout().transposed();
    let products = dot(
        centred.view(),
        ArrayView::new(centred.view().storage(), &transposed),
        budget,
    )?;
    // NumPy multiplies by the reciprocal of `N - 1`.
    let scale = Scalar::Float(1.0 / (observations as f64 - 1.0).max(0.0));
    let scaled = binary(
        BinaryOp::Mul,
        Operand::Array(products.view()),
        Operand::Scalar(scale),
        budget,
    )?;
    if variables == 1 {
        scaled.view().reshape(Dims::new(), budget)
    } else {
        Ok(scaled)
    }
}

/// `np.corrcoef(x, y)`: the covariance scaled so every variable has unit variance.
pub fn corrcoef(x: ArrayView<'_>, y: Option<ArrayView<'_>>, budget: Budget<'_>) -> NdResult<Array> {
    let covariance = cov(x, y, budget)?;
    let whole = Operand::Array(covariance.view());
    if covariance.view().shape().is_empty() {
        return binary(BinaryOp::TrueDiv, whole, whole, budget);
    }
    let deviations = unary(UnaryOp::Sqrt, diag(covariance.view(), 0, budget)?.view(), budget)?;
    let column = deviations
        .view()
        .reshape(smallvec![deviations.view().size(), 1], budget)?;
    let by_rows = binary(BinaryOp::TrueDiv, whole, Operand::Array(column.view()), budget)?;
    let by_both = binary(
        BinaryOp::TrueDiv,
        Operand::Array(by_rows.view()),
        Operand::Array(deviations.view()),
        budget,
    )?;
    let bounded = binary(
        BinaryOp::Maximum,
        Operand::Array(by_both.view()),
        Operand::Scalar(Scalar::Float(-1.0)),
        budget,
    )?;
    binary(
        BinaryOp::Minimum,
        Operand::Array(bounded.view()),
        Operand::Scalar(Scalar::Float(1.0)),
        budget,
    )
}

/// The order of a vector norm.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Norm {
    /// `ord=None`: the 2-norm of the flattened array when there is no axis.
    Default,
    /// `ord=2`.
    Two,
    /// `ord=1`: the sum of the absolute values.
    One,
    /// `ord=inf`: the largest absolute value.
    Max,
    /// `ord=-inf`: the smallest absolute value.
    Min,
}

/// `np.linalg.norm(x, ord, axis)`: a vector norm over the whole array or along `axis`.
pub fn norm(view: ArrayView<'_>, ord: Norm, axis: Option<usize>, budget: Budget<'_>) -> NdResult<Array> {
    let floats = view.cast(DType::Float64, budget)?;
    let floats = floats.view();
    if ord != Norm::Default && axis.is_none() && floats.shape().len() != 1 {
        return Err(NdError::unsupported(
            "a matrix norm is not supported: give an axis, or no ord for the Frobenius norm",
        ));
    }
    let root = |total: Array| unary(UnaryOp::Sqrt, total.view(), budget);
    match (ord, axis) {
        // NumPy takes this one as a dot product of the flattened array with itself.
        (Norm::Default, None) => {
            let flat = floats.reshape(smallvec![floats.size()], budget)?;
            root(dot(flat.view(), flat.view(), budget)?)
        }
        (Norm::Default | Norm::Two, axis) => {
            let squares = binary(BinaryOp::Mul, Operand::Array(floats), Operand::Array(floats), budget)?;
            root(reduce(Reduce::Sum, squares.view(), axis, budget)?)
        }
        // NumPy starts the largest absolute value from zero, so that of no elements is zero.
        (Norm::Max, axis) if axis.map_or(floats.size(), |axis| floats.shape()[axis]) == 0 => {
            let kept = (0..floats.shape().len()).filter(|kept| axis.is_some_and(|axis| axis != *kept));
            let shape = kept.map(|kept| floats.shape()[kept]).collect();
            filled(shape, Scalar::Float(0.0), budget)
        }
        (ord, axis) => {
            let sizes = unary(UnaryOp::Abs, floats, budget)?;
            let kind = match ord {
                Norm::One => Reduce::Sum,
                Norm::Max => Reduce::Max,
                _ => Reduce::Min,
            };
            reduce(kind, sizes.view(), axis, budget)
        }
    }
}

/// `np.trace(a)`: the sum of the main diagonal of a 2-D array.
pub fn trace(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Scalar> {
    if view.shape().len() != 2 {
        return Err(NdError::unsupported("trace is only supported for 2-D arrays"));
    }
    sum(diag(view, 0, budget)?.view(), budget)
}
