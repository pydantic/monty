//! The `numpy` functions for statistics, counting and searching.

use monty_numpy::{
    Array, ArrayView, ConvolveMode, Dims, Norm, Reduce, Scalar, argwhere, bincount, convolve, corrcoef, count_nonzero,
    cov, digitize, histogram, histogram_edges, interp, isin, lexsort, median, nan_reduce, nan_to_num, norm, quantiles,
    reduce, searchsorted, unique, unique_parts, weighted_average,
};

use super::{
    numpy::array_args,
    numpy_shape::{arguments, int_of},
};
use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    types::{
        PyTrait, Tuple,
        ndarray::{ArrayArg, NdArray, budget, optional_axis, reduced, scalar_from_value, unsupported},
        sequence::SequenceItems,
    },
    value::Value,
};

/// A float argument.
fn float_of(value: &Value, what: &str, vm: &VM<'_>) -> RunResult<f64> {
    scalar_from_value(value, vm)?
        .map(Scalar::as_f64)
        .ok_or_else(|| ExcType::type_error(format_args!("{what} must be a number")))
}

/// Whether `value` is a number rather than an array or a sequence.
fn is_number(value: &Value) -> bool {
    matches!(value, Value::Int(_) | Value::Float(_) | Value::Bool(_))
}

/// Declares a function of `(a, axis=None, *, keepdims=False)` that reduces with the engine function `reducer`.
macro_rules! axis_reduction {
    ($function:ident, $args:ident, $name:literal, $reducer:expr) => {
        #[doc = concat!("The arguments of `numpy.", $name, "(a, axis=None, *, keepdims=False)`.")]
        #[derive(FromArgs)]
        #[from_args(name = $name, style = def)]
        pub(super) struct $args {
            a: Value,
            #[from_args(default = Value::None)]
            axis: Value,
            #[from_args(kw_only, default = Value::Bool(false))]
            keepdims: Value,
        }

        #[doc = concat!("`np.", $name, "(a, axis=None, *, keepdims=False)`.")]
        pub(super) fn $function(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
            let $args { a, axis, keepdims } = $args::from_args(args, vm)?;
            defer_drop!(a, vm);
            defer_drop!(axis, vm);
            defer_drop!(keepdims, vm);
            let keepdims = keepdims.py_bool_sync(vm)?;
            let array = ArrayArg::new(a, vm)?;
            let reducer: fn(ArrayView<'_>, Option<usize>, monty_numpy::Budget<'_>) -> monty_numpy::NdResult<Array> =
                $reducer;
            reduced(array.view(), axis, keepdims, vm, reducer)
        }
    };
}

axis_reduction!(call_nansum, NansumArgs, "nansum", |view, axis, budget| nan_reduce(
    Reduce::Sum,
    view,
    axis,
    budget
));
axis_reduction!(call_nanmean, NanmeanArgs, "nanmean", |view, axis, budget| nan_reduce(
    Reduce::Mean,
    view,
    axis,
    budget
));
axis_reduction!(call_nanmin, NanminArgs, "nanmin", |view, axis, budget| nan_reduce(
    Reduce::Min,
    view,
    axis,
    budget
));
axis_reduction!(call_nanmax, NanmaxArgs, "nanmax", |view, axis, budget| nan_reduce(
    Reduce::Max,
    view,
    axis,
    budget
));
axis_reduction!(call_count_nonzero, CountNonzeroArgs, "count_nonzero", count_nonzero);
axis_reduction!(call_median, MedianArgs, "median", median);

arguments!(PercentileArgs, "percentile", (a, q), axis = Value::None);
arguments!(QuantileArgs, "quantile", (a, q), axis = Value::None);

/// `np.quantile(a, q)` and, when `percent`, `np.percentile(a, q)`, over every element.
pub(super) fn call_quantile(vm: &mut VM<'_>, args: ArgValues, percent: bool) -> RunResult<Value> {
    let scale = if percent { 100.0 } else { 1.0 };
    let (a, q, axis) = if percent {
        let PercentileArgs { a, q, axis } = PercentileArgs::from_args(args, vm)?;
        (a, q, axis)
    } else {
        let QuantileArgs { a, q, axis } = QuantileArgs::from_args(args, vm)?;
        (a, q, axis)
    };
    defer_drop!(a, vm);
    defer_drop!(q, vm);
    defer_drop!(axis, vm);
    if !matches!(axis, Value::None) {
        return Err(unsupported("percentile and quantile along an axis are not supported"));
    }
    let (array, wanted) = (ArrayArg::new(a, vm)?, ArrayArg::new(q, vm)?);
    let mut fractions = Vec::new();
    wanted.view().for_each(|q| fractions.push(q.as_f64() / scale));
    if fractions.iter().any(|fraction| !(0.0..=1.0).contains(fraction)) {
        return Err(ExcType::value_error(if percent {
            "Percentiles must be in the range [0, 100]"
        } else {
            "Quantiles must be in the range [0, 1]"
        }));
    }
    budget!(vm, budget, raise);
    let found = quantiles(array.view(), &fractions, budget).map_err(&raise)?;
    let shape = Dims::from_slice(wanted.view().shape());
    let found = Array::new(found.into(), monty_numpy::Layout::contiguous(shape));
    Ok(NdArray::finish(found, vm.heap))
}

arguments!(AverageArgs, "average", (a), axis = Value::None, weights = Value::None);

/// `np.average(a, axis=None, weights=None)`; weights need the array's shape and no axis.
pub(super) fn call_average(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let AverageArgs { a, axis, weights } = AverageArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(axis, vm);
    defer_drop!(weights, vm);
    let array = ArrayArg::new(a, vm)?;
    let view = array.view();
    let axis = optional_axis(axis, view.shape().len(), vm)?;
    budget!(vm, budget, raise);
    if matches!(weights, Value::None) {
        Ok(NdArray::finish(
            reduce(Reduce::Mean, view, axis, budget).map_err(&raise)?,
            vm.heap,
        ))
    } else if axis.is_some() && view.shape().len() > 1 {
        Err(unsupported("a weighted average along an axis is not supported"))
    } else {
        let weights = ArrayArg::new(weights, vm)?;
        let average = weighted_average(view, weights.view(), budget).map_err(&raise)?;
        Ok(Value::Float(average))
    }
}

arguments!(
    BincountArgs,
    "bincount",
    (x),
    weights = Value::None,
    minlength = Value::Int(0)
);

/// `np.bincount(x, weights=None, minlength=0)`.
pub(super) fn call_bincount(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let BincountArgs { x, weights, minlength } = BincountArgs::from_args(args, vm)?;
    defer_drop!(x, vm);
    defer_drop!(weights, vm);
    defer_drop!(minlength, vm);
    let minlength = usize::try_from(int_of(minlength, vm)?)
        .map_err(|_| ExcType::value_error("'minlength' must not be negative"))?;
    let array = ArrayArg::new(x, vm)?;
    let weights = match weights {
        Value::None => None,
        weights => Some(ArrayArg::new(weights, vm)?),
    };
    budget!(vm, budget, raise);
    let weights = weights.as_ref().map(ArrayArg::view);
    let counts = bincount(array.view(), weights, minlength, budget).map_err(&raise)?;
    Ok(NdArray::allocate(counts, vm.heap))
}

arguments!(
    HistogramArgs,
    "histogram",
    (a),
    bins = Value::Int(10),
    range = Value::None
);

/// `np.histogram(a, bins=10, range=None)`: the counts and the bin edges.
pub(super) fn call_histogram(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let HistogramArgs { a, bins, range } = HistogramArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(bins, vm);
    defer_drop!(range, vm);
    let array = ArrayArg::new(a, vm)?;
    budget!(vm, budget, raise);
    let (counts, edges) = if is_number(bins) {
        let bins = usize::try_from(int_of(bins, vm)?).unwrap_or(0);
        let bound = |value: &Value| float_of(value, "range", vm);
        let range = match SequenceItems::from_value(range, vm.heap) {
            None if matches!(range, Value::None) => None,
            Some(pair) if pair.len() == 2 => Some((pair.map_item(0, bound)?, pair.map_item(1, bound)?)),
            _ => return Err(ExcType::type_error("range must be a pair of numbers")),
        };
        histogram(array.view(), bins, range, budget).map_err(&raise)?
    } else if bins.as_str(vm).is_some() {
        return Err(unsupported("histogram with a named bin rule is not supported"));
    } else {
        let edges = ArrayArg::new(bins, vm)?;
        let counts = histogram_edges(array.view(), edges.view(), budget).map_err(&raise)?;
        (counts, edges.view().copy(budget).map_err(&raise)?)
    };
    let parts = [counts, edges].into_iter().map(|part| NdArray::allocate(part, vm.heap));
    Ok(Tuple::allocate(parts.collect(), vm.heap))
}

arguments!(InterpArgs, "interp", (x, xp, fp));

/// `np.interp(x, xp, fp)`: linear interpolation through the points.
pub(super) fn call_interp(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let InterpArgs { x, xp, fp } = InterpArgs::from_args(args, vm)?;
    defer_drop!(x, vm);
    defer_drop!(xp, vm);
    defer_drop!(fp, vm);
    let (x, xp, fp) = (ArrayArg::new(x, vm)?, ArrayArg::new(xp, vm)?, ArrayArg::new(fp, vm)?);
    budget!(vm, budget, raise);
    let result = interp(x.view(), xp.view(), fp.view(), budget).map_err(&raise)?;
    Ok(NdArray::finish(result, vm.heap))
}

arguments!(ConvolveArgs, "convolve", (a, v), mode = Value::None);

/// `np.convolve(a, v, mode='full')`.
pub(super) fn call_convolve(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ConvolveArgs { a, v, mode } = ConvolveArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(v, vm);
    defer_drop!(mode, vm);
    let mode = match mode.as_str(vm) {
        None if matches!(mode, Value::None) => ConvolveMode::Full,
        Some("full") => ConvolveMode::Full,
        Some("same") => ConvolveMode::Same,
        Some("valid") => ConvolveMode::Valid,
        other => {
            return Err(ExcType::value_error(format_args!(
                "mode must be one of 'valid', 'same', or 'full' (got '{}')",
                other.unwrap_or_default()
            )));
        }
    };
    let (a, v) = (ArrayArg::new(a, vm)?, ArrayArg::new(v, vm)?);
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(
        convolve(a.view(), v.view(), mode, budget).map_err(&raise)?,
        vm.heap,
    ))
}

arguments!(SearchsortedArgs, "searchsorted", (a, v), side = Value::None);

/// `np.searchsorted(a, v, side='left')`.
pub(super) fn call_searchsorted(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let SearchsortedArgs { a, v, side } = SearchsortedArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(v, vm);
    defer_drop!(side, vm);
    searched(ArrayArg::new(a, vm)?.view(), v, side, vm)
}

/// Where `v` goes in the sorted `view`.
pub(crate) fn searched(view: ArrayView<'_>, v: &Value, side: &Value, vm: &VM<'_>) -> RunResult<Value> {
    let right = match side.as_str(vm) {
        None if matches!(side, Value::None) => false,
        Some("left") => false,
        Some("right") => true,
        None => {
            return Err(ExcType::type_error(format_args!(
                "search side must be str, not {}",
                side.py_type_name(vm)
            )));
        }
        other => {
            return Err(ExcType::value_error(format_args!(
                "search side must be 'left' or 'right' (got '{}')",
                other.unwrap_or_default()
            )));
        }
    };
    let v = ArrayArg::new(v, vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::finish(
        searchsorted(view, v.view(), right, budget).map_err(&raise)?,
        vm.heap,
    ))
}

arguments!(IsinArgs, "isin", (element, test_elements));

/// `np.isin(element, test_elements)`.
pub(super) fn call_isin(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let IsinArgs { element, test_elements } = IsinArgs::from_args(args, vm)?;
    defer_drop!(element, vm);
    defer_drop!(test_elements, vm);
    let (element, test) = (ArrayArg::new(element, vm)?, ArrayArg::new(test_elements, vm)?);
    budget!(vm, budget, raise);
    Ok(NdArray::finish(
        isin(element.view(), test.view(), budget).map_err(&raise)?,
        vm.heap,
    ))
}

arguments!(DigitizeArgs, "digitize", (x, bins), right = Value::Bool(false));

/// `np.digitize(x, bins, right=False)`.
pub(super) fn call_digitize(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let DigitizeArgs { x, bins, right } = DigitizeArgs::from_args(args, vm)?;
    defer_drop!(x, vm);
    defer_drop!(bins, vm);
    defer_drop!(right, vm);
    let right = right.py_bool_sync(vm)?;
    let (x, bins) = (ArrayArg::new(x, vm)?, ArrayArg::new(bins, vm)?);
    budget!(vm, budget, raise);
    Ok(NdArray::finish(
        digitize(x.view(), bins.view(), right, budget).map_err(&raise)?,
        vm.heap,
    ))
}

/// `np.lexsort(keys)`: the order that sorts by the last key first.
pub(super) fn call_lexsort(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let keys = args.get_one_arg("lexsort", vm.heap)?;
    defer_drop!(keys, vm);
    let keys = array_args(keys, vm)?;
    let views: Vec<ArrayView<'_>> = keys.iter().map(ArrayArg::view).collect();
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(lexsort(&views, budget).map_err(&raise)?, vm.heap))
}

/// `np.argwhere(a)`: one row of indices per true element.
pub(super) fn call_argwhere(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let a = args.get_one_arg("argwhere", vm.heap)?;
    defer_drop!(a, vm);
    let array = ArrayArg::new(a, vm)?;
    budget!(vm, budget, raise);
    Ok(NdArray::allocate(
        argwhere(array.view(), budget).map_err(&raise)?,
        vm.heap,
    ))
}

/// The arguments of `numpy.nan_to_num(x, copy=True, nan=0.0, posinf=None, neginf=None)`.
#[derive(FromArgs)]
#[from_args(name = "nan_to_num", style = def)]
struct NanToNumArgs {
    x: Value,
    #[from_args(default = Value::Bool(true))]
    copy: Value,
    #[from_args(static_string = "MathNan", default = Value::Float(0.0))]
    nan: Value,
    #[from_args(default = Value::None)]
    posinf: Value,
    #[from_args(default = Value::None)]
    neginf: Value,
}

/// `np.nan_to_num(x, copy=True, nan=0.0, posinf=None, neginf=None)`: always a new array.
pub(super) fn call_nan_to_num(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let NanToNumArgs {
        x,
        copy,
        nan,
        posinf,
        neginf,
    } = NanToNumArgs::from_args(args, vm)?;
    defer_drop!(x, vm);
    defer_drop!(copy, vm);
    defer_drop!(nan, vm);
    defer_drop!(posinf, vm);
    defer_drop!(neginf, vm);
    let limit = |value: &Value, default: f64, vm: &VM<'_>| match value {
        Value::None => Ok(default),
        value => float_of(value, "posinf and neginf", vm),
    };
    let nan = float_of(nan, "nan", vm)?;
    let infinities = (limit(posinf, f64::MAX, vm)?, limit(neginf, f64::MIN, vm)?);
    let array = ArrayArg::new(x, vm)?;
    budget!(vm, budget, raise);
    let cleaned = nan_to_num(array.view(), nan, infinities, budget).map_err(&raise)?;
    Ok(NdArray::finish(cleaned, vm.heap))
}

arguments!(CovArgs, "cov", (m), y = Value::None);
arguments!(CorrcoefArgs, "corrcoef", (x), y = Value::None);

/// `np.cov(m, y=None)` and, when `scaled`, `np.corrcoef(x, y=None)`, with a variable in each row.
pub(super) fn call_cov(vm: &mut VM<'_>, args: ArgValues, scaled: bool) -> RunResult<Value> {
    let (x, y) = if scaled {
        let CorrcoefArgs { x, y } = CorrcoefArgs::from_args(args, vm)?;
        (x, y)
    } else {
        let CovArgs { m, y } = CovArgs::from_args(args, vm)?;
        (m, y)
    };
    defer_drop!(x, vm);
    defer_drop!(y, vm);
    let x = ArrayArg::new(x, vm)?;
    let y = match y {
        Value::None => None,
        y => Some(ArrayArg::new(y, vm)?),
    };
    budget!(vm, budget, raise);
    let y = y.as_ref().map(ArrayArg::view);
    let result = if scaled {
        corrcoef(x.view(), y, budget)
    } else {
        cov(x.view(), y, budget)
    };
    Ok(NdArray::finish(result.map_err(&raise)?, vm.heap))
}

arguments!(
    UniqueArgs,
    "unique",
    (ar),
    return_index = Value::Bool(false),
    return_inverse = Value::Bool(false),
    return_counts = Value::Bool(false)
);

/// `np.unique(ar, return_index=False, return_inverse=False, return_counts=False)` of the flattened array.
pub(super) fn call_unique(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let UniqueArgs {
        ar,
        return_index,
        return_inverse,
        return_counts,
    } = UniqueArgs::from_args(args, vm)?;
    defer_drop!(ar, vm);
    defer_drop!(return_index, vm);
    defer_drop!(return_inverse, vm);
    defer_drop!(return_counts, vm);
    let wanted = [
        return_index.py_bool_sync(vm)?,
        return_inverse.py_bool_sync(vm)?,
        return_counts.py_bool_sync(vm)?,
    ];
    let array = ArrayArg::new(ar, vm)?;
    budget!(vm, budget, raise);
    if wanted.contains(&true) {
        let parts = unique_parts(array.view(), budget).map_err(&raise)?;
        let extras = [parts.index, parts.inverse, parts.counts].into_iter().zip(wanted);
        let mut results = vec![parts.values];
        results.extend(extras.filter(|(_, wanted)| *wanted).map(|(extra, _)| extra));
        let results = results.into_iter().map(|part| NdArray::allocate(part, vm.heap));
        Ok(Tuple::allocate(results.collect(), vm.heap))
    } else {
        // The values alone need no record of where each came from.
        Ok(NdArray::allocate(
            unique(array.view(), budget).map_err(&raise)?,
            vm.heap,
        ))
    }
}

arguments!(
    NormArgs,
    "norm",
    (x),
    ord = Value::None,
    axis = Value::None,
    keepdims = Value::Bool(false)
);

/// `np.linalg.norm(x, ord=None, axis=None, keepdims=False)` for vector norms and the Frobenius norm.
#[expect(clippy::float_cmp, reason = "`ord` names a norm by its exact value")]
pub(super) fn call_norm(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let NormArgs { x, ord, axis, keepdims } = NormArgs::from_args(args, vm)?;
    defer_drop!(x, vm);
    defer_drop!(ord, vm);
    defer_drop!(axis, vm);
    defer_drop!(keepdims, vm);
    let keepdims = keepdims.py_bool_sync(vm)?;
    let ord = match ord {
        Value::None => Norm::Default,
        Value::Int(2) => Norm::Two,
        Value::Int(1) => Norm::One,
        Value::Float(value) if *value == 2.0 => Norm::Two,
        Value::Float(value) if *value == 1.0 => Norm::One,
        Value::Float(value) if *value == f64::INFINITY => Norm::Max,
        Value::Float(value) if *value == f64::NEG_INFINITY => Norm::Min,
        // The Frobenius norm is of a matrix: without an axis, or over two.
        _ if ord.as_str(vm) == Some("fro") => {
            let vector = match axis {
                Value::None => ArrayArg::new(x, vm)?.view().shape().len() == 1,
                axis => SequenceItems::from_value(axis, vm.heap).is_none(),
            };
            if vector {
                return Err(ExcType::value_error("Invalid norm order 'fro' for vectors"));
            }
            Norm::Default
        }
        _ => {
            return Err(unsupported(
                "norm is only supported for ord None, 1, 2, inf, -inf and 'fro'",
            ));
        }
    };
    // Over two axes only the Frobenius norm is the vector norm of their elements.
    if ord != Norm::Default && SequenceItems::from_value(axis, vm.heap).is_some() {
        return Err(unsupported(
            "a matrix norm other than the Frobenius norm is not supported",
        ));
    }
    let array = ArrayArg::new(x, vm)?;
    reduced(array.view(), axis, keepdims, vm, |view, axis, budget| {
        norm(view, ord, axis, budget)
    })
}
