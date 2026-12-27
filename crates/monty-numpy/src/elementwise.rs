use std::{borrow::Cow, f64::consts::PI};

use crate::{
    array::{Array, ArrayView, Elem},
    create::filled,
    dtype::{DType, Scalar},
    error::{Budget, NdError, NdResult},
    layout::{Dims, Layout, broadcast_error, broadcast_shapes},
    storage::Storage,
};

/// An elementwise binary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    TrueDiv,
    FloorDiv,
    Mod,
    Pow,
    BitAnd,
    BitOr,
    BitXor,
    /// `np.minimum`: the smaller of each pair, `nan` if either is.
    Minimum,
    /// `np.maximum`: the larger of each pair, `nan` if either is.
    Maximum,
    /// `np.arctan2`: always `float64`.
    Arctan2,
    /// `np.hypot`: always `float64`.
    Hypot,
    /// `np.logical_and`: the truth of both, always `bool`.
    LogicalAnd,
    /// `np.logical_or`: the truth of either, always `bool`.
    LogicalOr,
}

impl BinaryOp {
    /// The name of the NumPy ufunc behind this operator, as error messages spell it.
    #[must_use]
    pub fn ufunc_name(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Sub => "subtract",
            Self::Mul => "multiply",
            Self::TrueDiv => "divide",
            Self::FloorDiv => "floor_divide",
            Self::Mod => "remainder",
            Self::Pow => "power",
            Self::BitAnd => "bitwise_and",
            Self::BitOr => "bitwise_or",
            Self::BitXor => "bitwise_xor",
            Self::Minimum => "minimum",
            Self::Maximum => "maximum",
            Self::Arctan2 => "arctan2",
            Self::Hypot => "hypot",
            Self::LogicalAnd => "logical_and",
            Self::LogicalOr => "logical_or",
        }
    }
}

/// An elementwise comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// An elementwise unary operator or function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Pos,
    Abs,
    Invert,
    Sqrt,
    Exp,
    Log,
    Log2,
    Log10,
    Log1p,
    Expm1,
    Sin,
    Cos,
    Tan,
    Arcsin,
    Arccos,
    Arctan,
    Sinh,
    Cosh,
    Tanh,
    Floor,
    Ceil,
    Trunc,
    /// `np.deg2rad` / `np.radians`.
    Deg2Rad,
    /// `np.rad2deg` / `np.degrees`.
    Rad2Deg,
    /// `np.sign`: -1, 0 or 1, and `nan` for `nan`.
    Sign,
    Square,
    /// `np.logical_not`: always `bool`.
    LogicalNot,
    /// `np.isnan`, `np.isinf` and `np.isfinite`: always `bool`.
    IsNan,
    IsInf,
    IsFinite,
}

impl UnaryOp {
    /// The float function behind an operator whose result is always `float64`.
    fn float_function(self) -> Option<fn(f64) -> f64> {
        Some(match self {
            Self::Sqrt => f64::sqrt,
            Self::Exp => f64::exp,
            Self::Log => f64::ln,
            Self::Log2 => f64::log2,
            Self::Log10 => f64::log10,
            Self::Log1p => f64::ln_1p,
            Self::Expm1 => f64::exp_m1,
            Self::Sin => f64::sin,
            Self::Cos => f64::cos,
            Self::Tan => f64::tan,
            Self::Arcsin => f64::asin,
            Self::Arccos => f64::acos,
            Self::Arctan => f64::atan,
            Self::Sinh => f64::sinh,
            Self::Cosh => f64::cosh,
            Self::Tanh => f64::tanh,
            Self::Deg2Rad => |degrees| degrees * (PI / 180.0),
            Self::Rad2Deg => |radians| radians * (180.0 / PI),
            Self::Neg
            | Self::Pos
            | Self::Abs
            | Self::Invert
            | Self::Floor
            | Self::Ceil
            | Self::Trunc
            | Self::Sign
            | Self::Square
            | Self::LogicalNot
            | Self::IsNan
            | Self::IsInf
            | Self::IsFinite => return None,
        })
    }
}

/// One side of a binary operation: an array, or a Python scalar.
///
/// A scalar is weak (NEP 50): it adopts the array's dtype unless its own kind is wider.
#[derive(Debug, Clone, Copy)]
pub enum Operand<'a> {
    Array(ArrayView<'a>),
    Scalar(Scalar),
}

impl Operand<'_> {
    pub(crate) fn dtype(self) -> DType {
        match self {
            Self::Array(view) => view.dtype(),
            Self::Scalar(scalar) => scalar.dtype(),
        }
    }

    pub(crate) fn shape(&self) -> &[usize] {
        match self {
            Self::Array(view) => view.shape(),
            Self::Scalar(_) => &[],
        }
    }
}

/// Applies `op` elementwise, broadcasting the operands and promoting their dtypes.
pub fn binary(op: BinaryOp, lhs: Operand<'_>, rhs: Operand<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let shape = broadcast_shapes(lhs.shape(), rhs.shape())?;
    let args = Args {
        lhs,
        rhs,
        shape: &shape,
        budget,
    };
    let storage = if op == BinaryOp::TrueDiv {
        args.zip(|a: f64, b: f64| a / b)?
    } else {
        match lhs.dtype().promote(rhs.dtype()) {
            DType::Float64 => float_binary(op, args)?,
            DType::Int64 => int_binary(op, args)?,
            DType::Bool => bool_binary(op, args)?,
        }
    };
    Ok(Array::contiguous(storage, shape))
}

/// Computes `target op= rhs` in the target's own elements, which `layout` addresses in `storage`.
///
/// Returns `false`, having changed nothing, when the result would not have the target's
/// dtype and shape or the operator has no in-place loop: the caller then computes out of place.
/// `rhs` must not borrow `storage`.
pub fn binary_in_place(
    op: BinaryOp,
    storage: &mut Storage,
    layout: &Layout,
    rhs: Operand<'_>,
    budget: Budget<'_>,
) -> NdResult<bool> {
    let fits = broadcast_shapes(layout.shape(), rhs.shape()).is_ok_and(|shape| shape.as_slice() == layout.shape());
    match storage {
        Storage::Float64(data) if fits => match op {
            BinaryOp::Add => update(data, layout, rhs, budget, |a: f64, b| a + b),
            BinaryOp::Sub => update(data, layout, rhs, budget, |a: f64, b| a - b),
            BinaryOp::Mul => update(data, layout, rhs, budget, |a: f64, b| a * b),
            BinaryOp::TrueDiv => update(data, layout, rhs, budget, |a: f64, b| a / b),
            BinaryOp::FloorDiv => update(data, layout, rhs, budget, float_floor_div),
            BinaryOp::Mod => update(data, layout, rhs, budget, float_mod),
            BinaryOp::Minimum => update(data, layout, rhs, budget, float_minimum),
            BinaryOp::Maximum => update(data, layout, rhs, budget, float_maximum),
            _ => return Ok(false),
        },
        Storage::Int64(data) if fits && rhs.dtype() != DType::Float64 => match op {
            BinaryOp::Add => update(data, layout, rhs, budget, i64::wrapping_add),
            BinaryOp::Sub => update(data, layout, rhs, budget, i64::wrapping_sub),
            BinaryOp::Mul => update(data, layout, rhs, budget, i64::wrapping_mul),
            BinaryOp::FloorDiv => update(data, layout, rhs, budget, int_floor_div),
            BinaryOp::Mod => update(data, layout, rhs, budget, int_mod),
            BinaryOp::BitAnd => update(data, layout, rhs, budget, |a: i64, b| a & b),
            BinaryOp::BitOr => update(data, layout, rhs, budget, |a: i64, b| a | b),
            BinaryOp::BitXor => update(data, layout, rhs, budget, |a: i64, b| a ^ b),
            BinaryOp::Minimum => update(data, layout, rhs, budget, i64::min),
            BinaryOp::Maximum => update(data, layout, rhs, budget, i64::max),
            _ => return Ok(false),
        },
        _ => return Ok(false),
    }?;
    Ok(true)
}

/// Replaces each element `layout` addresses with `f(element, rhs)`.
fn update<T: Elem>(
    elements: &mut [T],
    layout: &Layout,
    rhs: Operand<'_>,
    budget: Budget<'_>,
    f: impl Fn(T, T) -> T,
) -> NdResult<()> {
    let rhs = Side::<T>::load(rhs, layout.shape(), budget)?;
    match (layout.contiguous_range(), &rhs) {
        (Some(range), Side::One(b)) => {
            for element in &mut elements[range] {
                *element = f(*element, *b);
            }
        }
        (Some(range), Side::Many(values)) => {
            for (element, b) in elements[range].iter_mut().zip(values.iter()) {
                *element = f(*element, *b);
            }
        }
        _ => {
            let mut next = 0;
            layout.for_each_run(|start, stride, len| {
                let mut position = start.cast_signed();
                for index in next..next + len {
                    let element = &mut elements[position.cast_unsigned()];
                    *element = f(*element, rhs.get(index));
                    position += stride;
                }
                next += len;
            });
        }
    }
    Ok(())
}

/// Compares elementwise, producing a `bool` array.
pub fn compare(op: CompareOp, lhs: Operand<'_>, rhs: Operand<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let shape = broadcast_shapes(lhs.shape(), rhs.shape())?;
    let args = Args {
        lhs,
        rhs,
        shape: &shape,
        budget,
    };
    let storage = match lhs.dtype().promote(rhs.dtype()) {
        DType::Float64 => compare_as::<f64>(op, args)?,
        DType::Int64 => compare_as::<i64>(op, args)?,
        DType::Bool => compare_as::<u8>(op, args)?,
    };
    Ok(Array::contiguous(storage, shape))
}

/// Applies `op` to every element.
pub fn unary(op: UnaryOp, view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let storage = match (op, view.dtype()) {
        // `sqrt` is one instruction, so it is mapped directly and vectorises.
        (UnaryOp::Sqrt, _) => map(view, budget, f64::sqrt)?,
        (UnaryOp::Floor, DType::Float64) => map(view, budget, f64::floor)?,
        (UnaryOp::Ceil, DType::Float64) => map(view, budget, f64::ceil)?,
        (UnaryOp::Trunc, DType::Float64) => map(view, budget, f64::trunc)?,
        // Rounding leaves an integer or a bool as it is.
        (UnaryOp::Floor | UnaryOp::Ceil | UnaryOp::Trunc, _)
        | (UnaryOp::Abs, DType::Bool)
        | (UnaryOp::Pos, DType::Int64 | DType::Float64) => return view.copy(budget),
        (UnaryOp::Square, DType::Bool) => {
            return Err(NdError::unsupported(
                "this operation on a bool array produces int8, which is not supported",
            ));
        }
        (UnaryOp::Neg, DType::Bool) => {
            return Err(NdError::type_(
                "The numpy boolean negative, the `-` operator, is not supported, use the `~` operator or the logical_not function instead.",
            ));
        }
        (UnaryOp::Pos, DType::Bool) => return Err(no_loop("positive")),
        (UnaryOp::Invert, DType::Float64) => return Err(not_supported("invert")),
        (UnaryOp::Neg, DType::Int64) => map(view, budget, i64::wrapping_neg)?,
        (UnaryOp::Neg, DType::Float64) => map(view, budget, |value: f64| -value)?,
        (UnaryOp::Abs, DType::Int64) => map(view, budget, i64::wrapping_abs)?,
        (UnaryOp::Abs, DType::Float64) => map(view, budget, f64::abs)?,
        (UnaryOp::Invert, DType::Bool) => map(view, budget, |value: u8| 1 - value)?,
        (UnaryOp::Invert, DType::Int64) => map(view, budget, |value: i64| !value)?,
        (UnaryOp::Sign, DType::Bool) => return Err(no_loop("sign")),
        (UnaryOp::Sign, DType::Int64) => map(view, budget, i64::signum)?,
        (UnaryOp::Sign, DType::Float64) => map(view, budget, float_sign)?,
        (UnaryOp::Square, DType::Int64) => map(view, budget, |value: i64| value.wrapping_mul(value))?,
        (UnaryOp::Square, DType::Float64) => map(view, budget, |value: f64| value * value)?,
        (UnaryOp::LogicalNot, _) => map(view, budget, |truth: u8| 1 - truth)?,
        (UnaryOp::IsNan, DType::Float64) => test(view, budget, f64::is_nan)?,
        (UnaryOp::IsInf, DType::Float64) => test(view, budget, f64::is_infinite)?,
        (UnaryOp::IsFinite, DType::Float64) => test(view, budget, f64::is_finite)?,
        // Every bool and integer is finite.
        (UnaryOp::IsNan | UnaryOp::IsInf | UnaryOp::IsFinite, _) => {
            return filled(view.shape().into(), Scalar::Bool(op == UnaryOp::IsFinite), budget);
        }
        // The rest call into libm.
        _ => match op.float_function() {
            Some(function) => map(view, budget, function)?,
            None => unreachable!("every other operator is matched above"),
        },
    };
    Ok(Array::contiguous(storage, view.shape().into()))
}

/// Maps every element of `view`, read as `T`, through `f`; a converted or gathered copy is updated where it is.
fn map<T: Elem>(view: ArrayView<'_>, budget: Budget<'_>, f: impl Fn(T) -> T) -> NdResult<Storage> {
    Ok(T::into_storage(match view.load::<T>(budget)? {
        Cow::Borrowed(values) => {
            budget.reserve::<T>(values.len())?;
            values.iter().map(|value| f(*value)).collect()
        }
        Cow::Owned(mut values) => {
            for value in &mut values {
                *value = f(*value);
            }
            values
        }
    }))
}

/// Tests every element of a float `view` with `f`.
fn test(view: ArrayView<'_>, budget: Budget<'_>, f: impl Fn(f64) -> bool) -> NdResult<Storage> {
    let values = view.load::<f64>(budget)?;
    budget.reserve::<u8>(values.len())?;
    Ok(Storage::Bool(values.iter().map(|value| u8::from(f(*value))).collect()))
}

/// `np.sign` of a float: `nan` stays `nan` and either zero gives `0.0`.
fn float_sign(value: f64) -> f64 {
    if value > 0.0 {
        1.0
    } else if value < 0.0 {
        -1.0
    } else if value == 0.0 {
        0.0
    } else {
        value
    }
}

/// `np.round(a, decimals)`: floats round half to even at `decimals` places; integers are unchanged.
pub fn round(view: ArrayView<'_>, decimals: i32, budget: Budget<'_>) -> NdResult<Array> {
    // `10 ** n` is exact as a float up to 22, and a correctly rounded parse is what NumPy's int-to-float gives beyond.
    let factor: f64 = format!("1e{}", decimals.unsigned_abs())
        .parse()
        .unwrap_or(f64::INFINITY);
    let storage = match (view.dtype(), decimals) {
        (DType::Float64, 0) => map(view, budget, f64::round_ties_even)?,
        (DType::Float64, 1..) => map(view, budget, |value: f64| (value * factor).round_ties_even() / factor)?,
        (DType::Float64, _) => map(view, budget, |value: f64| (value / factor).round_ties_even() * factor)?,
        (_, 0..) => return view.copy(budget),
        _ => {
            return Err(NdError::unsupported(
                "rounding integers to a negative number of decimals is not supported",
            ));
        }
    };
    Ok(Array::contiguous(storage, view.shape().into()))
}

/// `np.isclose(a, b)`: whether each pair is within `atol + rtol * abs(b)`, or equal.
#[expect(clippy::float_cmp, reason = "exact equality is part of NumPy's definition")]
pub fn isclose(
    lhs: Operand<'_>,
    rhs: Operand<'_>,
    (rtol, atol): (f64, f64),
    equal_nan: bool,
    budget: Budget<'_>,
) -> NdResult<Array> {
    let shape = broadcast_shapes(lhs.shape(), rhs.shape())?;
    let args = Args {
        lhs,
        rhs,
        shape: &shape,
        budget,
    };
    let storage = args.zip(|a: f64, b: f64| {
        let close = ((a - b).abs() <= atol + rtol * b.abs() && b.is_finite()) || a == b;
        u8::from(close || (equal_nan && a.is_nan() && b.is_nan()))
    })?;
    Ok(Array::contiguous(storage, shape))
}

/// `np.where(condition, x, y)`: `x` where `condition` is true and `y` elsewhere, broadcast together.
pub fn select(condition: Operand<'_>, x: Operand<'_>, y: Operand<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let shape = broadcast_shapes(condition.shape(), x.shape())
        .and_then(|shape| broadcast_shapes(&shape, y.shape()))
        .map_err(|_| broadcast_error(&[condition.shape(), x.shape(), y.shape()]))?;
    let storage = match x.dtype().promote(y.dtype()) {
        DType::Float64 => choose::<f64>(condition, x, y, &shape, budget)?,
        DType::Int64 => choose::<i64>(condition, x, y, &shape, budget)?,
        DType::Bool => choose::<u8>(condition, x, y, &shape, budget)?,
    };
    Ok(Array::contiguous(storage, shape))
}

fn choose<T: Elem>(
    condition: Operand<'_>,
    x: Operand<'_>,
    y: Operand<'_>,
    shape: &[usize],
    budget: Budget<'_>,
) -> NdResult<Storage> {
    let size = Layout::checked_size(shape)?;
    let condition = Side::<u8>::load(condition, shape, budget)?;
    let (x, y) = (Side::<T>::load(x, shape, budget)?, Side::<T>::load(y, shape, budget)?);
    budget.reserve::<T>(size)?;
    let pick = |index| {
        if condition.get(index) != 0 {
            x.get(index)
        } else {
            y.get(index)
        }
    };
    // The usual pairings get a loop without a lookup per element.
    Ok(T::into_storage(match (&condition, &x, &y) {
        (Side::Many(c), Side::Many(x), Side::One(y)) => c
            .iter()
            .zip(x.iter())
            .map(|(c, x)| if *c != 0 { *x } else { *y })
            .collect(),
        (Side::Many(c), Side::One(x), Side::Many(y)) => c
            .iter()
            .zip(y.iter())
            .map(|(c, y)| if *c != 0 { *x } else { *y })
            .collect(),
        (Side::Many(c), Side::One(x), Side::One(y)) => c.iter().map(|c| if *c != 0 { *x } else { *y }).collect(),
        _ => (0..size).map(pick).collect(),
    }))
}

/// The operands of one binary operation and the shape they broadcast to.
#[derive(Clone, Copy)]
struct Args<'a> {
    lhs: Operand<'a>,
    rhs: Operand<'a>,
    shape: &'a Dims,
    budget: Budget<'a>,
}

impl Args<'_> {
    /// Both operands as `T`, broadcast to the result shape.
    fn sides<T: Elem>(&self) -> NdResult<(Side<'_, T>, Side<'_, T>)> {
        Ok((
            Side::load(self.lhs, self.shape, self.budget)?,
            Side::load(self.rhs, self.shape, self.budget)?,
        ))
    }

    /// Computes `f` over both operands read as `T`.
    fn zip<T: Elem, U: Elem>(&self, f: impl Fn(T, T) -> U) -> NdResult<Storage> {
        let (lhs, rhs) = self.sides::<T>()?;
        let size = Layout::checked_size(self.shape)?;
        self.budget.reserve::<U>(size)?;
        Ok(U::into_storage(zip_sides(lhs, rhs, size, f)))
    }
}

/// One operand reduced to what the inner loop needs.
pub(crate) enum Side<'a, T: Elem> {
    /// One value per result element, in C order.
    Many(Cow<'a, [T]>),
    /// The same value for every result element.
    One(T),
    /// One value per result element, read from every `step`-th element of the slice.
    Stepped(&'a [T], usize),
}

impl<'a, T: Elem> Side<'a, T> {
    /// The value for result element `index`.
    #[inline]
    pub(crate) fn get(&self, index: usize) -> T {
        match self {
            Self::Many(values) => values[index],
            Self::One(value) => *value,
            Self::Stepped(values, step) => values[index * step],
        }
    }

    pub(crate) fn load(operand: Operand<'a>, shape: &[usize], budget: Budget<'_>) -> NdResult<Self> {
        match operand {
            Operand::Scalar(scalar) => Ok(Self::One(T::from_scalar(scalar))),
            Operand::Array(view) => match view.first() {
                Some(only) if view.size() == 1 => Ok(Self::One(T::from_scalar(only))),
                _ if view.shape() == shape => match Self::stepped(view) {
                    Some(stepped) => Ok(stepped),
                    None => view.load(budget).map(Self::Many),
                },
                _ => {
                    let layout = view.layout().broadcast_to(shape)?;
                    view.load_as(&layout, budget).map(Self::Many)
                }
            },
        }
    }

    /// A 1-D view with a forward step over elements already stored as `T`, read in place.
    fn stepped(view: ArrayView<'a>) -> Option<Self> {
        let layout = view.layout();
        let step = usize::try_from(layout.stride(0)).ok().filter(|step| *step > 1)?;
        let (data, len) = (T::slice(view.storage())?, view.size());
        (layout.ndim() == 1 && len > 0).then(|| {
            let start = layout.offset();
            Self::Stepped(&data[start..=start + (len - 1) * step], step)
        })
    }
}

/// The inner loops: array with array, array with scalar, scalar with array.
#[inline]
fn zip_sides<T: Elem, U: Elem>(lhs: Side<'_, T>, rhs: Side<'_, T>, size: usize, f: impl Fn(T, T) -> U) -> Vec<U> {
    match (lhs, rhs) {
        // Collecting from a converted or gathered operand reuses its buffer when `U` is as wide as `T`.
        (Side::Many(Cow::Owned(lhs)), Side::Many(rhs)) => {
            lhs.into_iter().zip(rhs.iter()).map(|(a, b)| f(a, *b)).collect()
        }
        (Side::Many(lhs), Side::Many(Cow::Owned(rhs))) => {
            rhs.into_iter().zip(lhs.iter()).map(|(b, a)| f(*a, b)).collect()
        }
        (Side::Many(Cow::Owned(lhs)), Side::One(b)) => lhs.into_iter().map(|a| f(a, b)).collect(),
        (Side::One(a), Side::Many(Cow::Owned(rhs))) => rhs.into_iter().map(|b| f(a, b)).collect(),
        (Side::Many(lhs), Side::Many(rhs)) => lhs.iter().zip(rhs.iter()).map(|(a, b)| f(*a, *b)).collect(),
        (Side::Many(lhs), Side::One(b)) => lhs.iter().map(|a| f(*a, b)).collect(),
        (Side::One(a), Side::Many(rhs)) => rhs.iter().map(|b| f(a, *b)).collect(),
        (Side::One(a), Side::One(b)) => vec![f(a, b); size],
        (Side::Stepped(lhs, step), Side::One(b)) => lhs.iter().step_by(step).map(|a| f(*a, b)).collect(),
        (Side::One(a), Side::Stepped(rhs, step)) => rhs.iter().step_by(step).map(|b| f(a, *b)).collect(),
        // Zipped, `step_by` is slow; a stepped slice ends on its last element, so each chunk starts with one.
        (Side::Stepped(lhs, step), Side::Many(rhs)) => {
            let lhs = lhs.chunks(step);
            lhs.zip(rhs.iter()).map(|(a, b)| f(a[0], *b)).collect()
        }
        (Side::Many(lhs), Side::Stepped(rhs, step)) => {
            let rhs = rhs.chunks(step);
            lhs.iter().zip(rhs).map(|(a, b)| f(*a, b[0])).collect()
        }
        (Side::Stepped(lhs, lhs_step), Side::Stepped(rhs, rhs_step)) => {
            let (lhs, rhs) = (lhs.chunks(lhs_step), rhs.chunks(rhs_step));
            lhs.zip(rhs).map(|(a, b)| f(a[0], b[0])).collect()
        }
    }
}

fn float_binary(op: BinaryOp, args: Args<'_>) -> NdResult<Storage> {
    match op {
        BinaryOp::Add => args.zip(|a: f64, b: f64| a + b),
        BinaryOp::Sub => args.zip(|a: f64, b: f64| a - b),
        BinaryOp::Mul => args.zip(|a: f64, b: f64| a * b),
        BinaryOp::TrueDiv => args.zip(|a: f64, b: f64| a / b),
        BinaryOp::FloorDiv => args.zip(float_floor_div),
        BinaryOp::Mod => args.zip(float_mod),
        BinaryOp::Pow => float_pow(args),
        BinaryOp::Minimum => args.zip(float_minimum),
        BinaryOp::Maximum => args.zip(float_maximum),
        BinaryOp::Arctan2 => args.zip(f64::atan2),
        BinaryOp::Hypot => args.zip(f64::hypot),
        // The truth of an operand of any dtype is what loading it as `bool` gives.
        BinaryOp::LogicalAnd => args.zip(|a: u8, b: u8| a & b),
        BinaryOp::LogicalOr => args.zip(|a: u8, b: u8| a | b),
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => Err(not_supported(op.ufunc_name())),
    }
}

/// Float power, with NumPy's shortcuts for the scalar exponents that have exact cheap forms.
fn float_pow(args: Args<'_>) -> NdResult<Storage> {
    let exponent = match args.rhs {
        Operand::Scalar(scalar) => Some(scalar.as_f64()),
        Operand::Array(_) => None,
    };
    let base = Args {
        rhs: Operand::Scalar(Scalar::Float(0.0)),
        ..args
    };
    match exponent {
        Some(2.0) => base.zip(|a: f64, _: f64| a * a),
        Some(1.0) => base.zip(|a: f64, _: f64| a),
        Some(0.5) => base.zip(|a: f64, _: f64| a.sqrt()),
        Some(-1.0) => base.zip(|a: f64, _: f64| 1.0 / a),
        Some(0.0) => base.zip(|_: f64, _: f64| 1.0_f64),
        _ => args.zip(f64::powf),
    }
}

fn int_binary(op: BinaryOp, args: Args<'_>) -> NdResult<Storage> {
    match op {
        BinaryOp::Add => args.zip(i64::wrapping_add),
        BinaryOp::Sub => args.zip(i64::wrapping_sub),
        BinaryOp::Mul => args.zip(i64::wrapping_mul),
        // These give the same dtype whatever the operands'.
        BinaryOp::TrueDiv | BinaryOp::Arctan2 | BinaryOp::Hypot | BinaryOp::LogicalAnd | BinaryOp::LogicalOr => {
            float_binary(op, args)
        }
        BinaryOp::FloorDiv => args.zip(int_floor_div),
        BinaryOp::Mod => args.zip(int_mod),
        BinaryOp::Pow => int_pow(args),
        BinaryOp::BitAnd => args.zip(|a: i64, b: i64| a & b),
        BinaryOp::BitOr => args.zip(|a: i64, b: i64| a | b),
        BinaryOp::BitXor => args.zip(|a: i64, b: i64| a ^ b),
        BinaryOp::Minimum => args.zip(|a: i64, b: i64| a.min(b)),
        BinaryOp::Maximum => args.zip(|a: i64, b: i64| a.max(b)),
    }
}

fn bool_binary(op: BinaryOp, args: Args<'_>) -> NdResult<Storage> {
    match op {
        BinaryOp::Add | BinaryOp::BitOr | BinaryOp::Maximum => args.zip(|a: u8, b: u8| a | b),
        BinaryOp::Mul | BinaryOp::BitAnd | BinaryOp::Minimum => args.zip(|a: u8, b: u8| a & b),
        BinaryOp::BitXor => args.zip(|a: u8, b: u8| a ^ b),
        BinaryOp::TrueDiv | BinaryOp::Arctan2 | BinaryOp::Hypot | BinaryOp::LogicalAnd | BinaryOp::LogicalOr => {
            float_binary(op, args)
        }
        BinaryOp::Sub => Err(NdError::type_(
            "numpy boolean subtract, the `-` operator, is not supported, use the bitwise_xor, the `^` operator, or the logical_xor function instead.",
        )),
        BinaryOp::FloorDiv | BinaryOp::Mod | BinaryOp::Pow => Err(NdError::unsupported(
            "this operation on two bool arrays produces int8, which is not supported",
        )),
    }
}

/// The smaller of two floats; `nan` if either is `nan`.
#[inline]
pub(crate) fn float_minimum(a: f64, b: f64) -> f64 {
    if a < b || a.is_nan() { a } else { b }
}

/// The larger of two floats; `nan` if either is `nan`.
#[inline]
pub(crate) fn float_maximum(a: f64, b: f64) -> f64 {
    if a > b || a.is_nan() { a } else { b }
}

/// Integer power, wrapping on overflow; any negative exponent is an error, as in NumPy.
fn int_pow(args: Args<'_>) -> NdResult<Storage> {
    let (base, exponent) = args.sides::<i64>()?;
    let negative = match &exponent {
        Side::Many(values) => values.iter().any(|value| *value < 0),
        Side::One(value) => *value < 0,
        Side::Stepped(values, step) => values.iter().step_by(*step).any(|value| *value < 0),
    };
    if negative {
        return Err(NdError::value("Integers to negative integer powers are not allowed."));
    }
    let size = Layout::checked_size(args.shape)?;
    args.budget.reserve::<i64>(size)?;
    Ok(i64::into_storage(match exponent {
        // Squaring by a scalar is the common power, and one multiplication vectorises.
        Side::One(2) => zip_sides(base, exponent, size, |a, _| a.wrapping_mul(a)),
        exponent => zip_sides(base, exponent, size, wrapping_pow),
    }))
}

/// `base ** exponent` by squaring, for a non-negative exponent.
fn wrapping_pow(mut base: i64, mut exponent: i64) -> i64 {
    let mut result = 1_i64;
    while exponent > 0 {
        if exponent & 1 == 1 {
            result = result.wrapping_mul(base);
        }
        base = base.wrapping_mul(base);
        exponent >>= 1;
    }
    result
}

/// Floor division; a zero divisor yields 0 as in NumPy, which only warns.
fn int_floor_div(a: i64, b: i64) -> i64 {
    match b {
        0 => 0,
        -1 => a.wrapping_neg(),
        _ => {
            let quotient = a / b;
            if a % b != 0 && ((a < 0) != (b < 0)) {
                quotient - 1
            } else {
                quotient
            }
        }
    }
}

/// Python-style modulo; a zero divisor yields 0 as in NumPy.
fn int_mod(a: i64, b: i64) -> i64 {
    if b == 0 || b == -1 {
        0
    } else {
        let remainder = a % b;
        if remainder != 0 && ((remainder < 0) != (b < 0)) {
            remainder + b
        } else {
            remainder
        }
    }
}

/// NumPy's `npy_divmod`: Python's float floor division, except that dividing by zero follows IEEE.
fn float_divmod(a: f64, b: f64) -> (f64, f64) {
    let mut remainder = a % b;
    if b == 0.0 {
        return (a / b, remainder);
    }
    let mut quotient = (a - remainder) / b;
    if remainder == 0.0 {
        remainder = 0.0_f64.copysign(b);
    } else if (b < 0.0) != (remainder < 0.0) {
        remainder += b;
        quotient -= 1.0;
    }
    let floored = if quotient == 0.0 {
        0.0_f64.copysign(a / b)
    } else {
        let floored = quotient.floor();
        if quotient - floored > 0.5 {
            floored + 1.0
        } else {
            floored
        }
    };
    (floored, remainder)
}

fn float_floor_div(a: f64, b: f64) -> f64 {
    float_divmod(a, b).0
}

fn float_mod(a: f64, b: f64) -> f64 {
    float_divmod(a, b).1
}

fn compare_as<T: Elem>(op: CompareOp, args: Args<'_>) -> NdResult<Storage> {
    match op {
        CompareOp::Eq => args.zip(|a: T, b: T| u8::from(a == b)),
        CompareOp::Ne => args.zip(|a: T, b: T| u8::from(a != b)),
        CompareOp::Lt => args.zip(|a: T, b: T| u8::from(a < b)),
        CompareOp::Le => args.zip(|a: T, b: T| u8::from(a <= b)),
        CompareOp::Gt => args.zip(|a: T, b: T| u8::from(a > b)),
        CompareOp::Ge => args.zip(|a: T, b: T| u8::from(a >= b)),
    }
}

/// NumPy's error for a ufunc with no loop for the input dtype.
fn not_supported(ufunc: &str) -> NdError {
    NdError::type_(format!(
        "ufunc '{ufunc}' not supported for the input types, and the inputs could not be safely coerced to any supported types according to the casting rule ''safe''"
    ))
}

fn no_loop(ufunc: &str) -> NdError {
    NdError::type_(format!(
        "ufunc '{ufunc}' did not contain a loop with signature matching types <class 'numpy.dtypes.BoolDType'> -> None"
    ))
}
