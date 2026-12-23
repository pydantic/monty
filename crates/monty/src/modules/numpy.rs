//! The `numpy` module: array creation, elementwise maths and reductions.
//!
//! Every algorithm lives in the `monty-numpy` engine; this module binds arguments,
//! converts values and maps errors. See `limitations/numpy.md` for what is missing.

use std::f64::consts::{E, PI};

use monty_numpy::{
    Array, ArrayView, BinaryOp, Budget, CompareOp, DType, Dims, IndexItem, Layout, NdResult, Operand, Reduce, Scalar,
    UnaryOp, all, arange, binary, compare, concatenate, eye, filled, isclose, linspace, median, nonzero, select, sort,
    unary, unique,
};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropWithContext, HeapObjectRead},
    intern::StaticStrings,
    modules::ModuleFunctions,
    py_attrs::take_receiver,
    types::{
        Module, PyTrait, Tuple, Type,
        ndarray::{
            ArrayArg, Coerced, NdArray, PyNdArrayImpl, array_from_value, as_array, axis_index, budget, dimension,
            dot_values, dtype_from_value, nd_error, nonzero_tuple, optional_axis, reduce_whole, scalar_from_value,
            shape_from_value, unsupported,
        },
        sequence::SequenceItems,
    },
    value::Value,
};

/// The functions of the `numpy` module.
#[monty_macros::explicit_discriminants(checksum = 0xaea9_aaac_08ca_f167)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum NumpyFunctions {
    Array = 0,
    Asarray = 1,
    Arange = 2,
    Zeros = 3,
    Ones = 4,
    Full = 5,
    Linspace = 6,
    Sqrt = 7,
    Exp = 8,
    Log = 9,
    Absolute = 10,
    Sum = 11,
    Mean = 12,
    Min = 13,
    Max = 14,
    Dot = 15,
    Log2 = 16,
    Log10 = 17,
    Log1p = 18,
    Expm1 = 19,
    Sin = 20,
    Cos = 21,
    Tan = 22,
    Arcsin = 23,
    Arccos = 24,
    Arctan = 25,
    Sinh = 26,
    Cosh = 27,
    Tanh = 28,
    Floor = 29,
    Ceil = 30,
    Trunc = 31,
    Minimum = 32,
    Maximum = 33,
    Isnan = 34,
    Isinf = 35,
    Isfinite = 36,
    Sign = 37,
    Square = 38,
    LogicalNot = 39,
    Deg2rad = 40,
    Rad2deg = 41,
    Add = 42,
    Subtract = 43,
    Multiply = 44,
    Divide = 45,
    FloorDivide = 46,
    Remainder = 47,
    Power = 48,
    Arctan2 = 49,
    LogicalAnd = 50,
    LogicalOr = 51,
    Round = 52,
    Where = 53,
    Clip = 54,
    All = 55,
    Any = 56,
    Prod = 57,
    Std = 58,
    Var = 59,
    Argmax = 60,
    Argmin = 61,
    Cumsum = 62,
    Median = 63,
    Concatenate = 64,
    Vstack = 65,
    Hstack = 66,
    Append = 67,
    Empty = 68,
    ZerosLike = 69,
    OnesLike = 70,
    EmptyLike = 71,
    FullLike = 72,
    Eye = 73,
    Identity = 74,
    Reshape = 75,
    Ravel = 76,
    Transpose = 77,
    Copy = 78,
    Shape = 79,
    Size = 80,
    Ndim = 81,
    Squeeze = 82,
    #[strum(serialize = "atleast_1d")]
    Atleast1d = 83,
    #[strum(serialize = "atleast_2d")]
    Atleast2d = 84,
    Sort = 85,
    Argsort = 86,
    Unique = 87,
    Nonzero = 88,
    Flatnonzero = 89,
    ArrayEqual = 90,
    Allclose = 91,
    Isclose = 92,
}

/// Creates the module with its functions, scalar types and constants.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::Numpy, vm.interns);
    for (name, function) in [
        (StaticStrings::Array, NumpyFunctions::Array),
        (StaticStrings::Asarray, NumpyFunctions::Asarray),
        (StaticStrings::Arange, NumpyFunctions::Arange),
        (StaticStrings::Zeros, NumpyFunctions::Zeros),
        (StaticStrings::Ones, NumpyFunctions::Ones),
        (StaticStrings::Full, NumpyFunctions::Full),
        (StaticStrings::Linspace, NumpyFunctions::Linspace),
        (StaticStrings::Sqrt, NumpyFunctions::Sqrt),
        (StaticStrings::Exp, NumpyFunctions::Exp),
        (StaticStrings::Log, NumpyFunctions::Log),
        (StaticStrings::Abs, NumpyFunctions::Absolute),
        (StaticStrings::Absolute, NumpyFunctions::Absolute),
        (StaticStrings::Sum, NumpyFunctions::Sum),
        (StaticStrings::Mean, NumpyFunctions::Mean),
        (StaticStrings::Min, NumpyFunctions::Min),
        (StaticStrings::Max, NumpyFunctions::Max),
        (StaticStrings::Dot, NumpyFunctions::Dot),
        (StaticStrings::Log2, NumpyFunctions::Log2),
        (StaticStrings::Log10, NumpyFunctions::Log10),
        (StaticStrings::Log1p, NumpyFunctions::Log1p),
        (StaticStrings::Expm1, NumpyFunctions::Expm1),
        (StaticStrings::Sin, NumpyFunctions::Sin),
        (StaticStrings::Cos, NumpyFunctions::Cos),
        (StaticStrings::Tan, NumpyFunctions::Tan),
        (StaticStrings::Arcsin, NumpyFunctions::Arcsin),
        (StaticStrings::Arccos, NumpyFunctions::Arccos),
        (StaticStrings::Arctan, NumpyFunctions::Arctan),
        (StaticStrings::Sinh, NumpyFunctions::Sinh),
        (StaticStrings::Cosh, NumpyFunctions::Cosh),
        (StaticStrings::Tanh, NumpyFunctions::Tanh),
        (StaticStrings::Floor, NumpyFunctions::Floor),
        (StaticStrings::Ceil, NumpyFunctions::Ceil),
        (StaticStrings::Trunc, NumpyFunctions::Trunc),
        (StaticStrings::Minimum, NumpyFunctions::Minimum),
        (StaticStrings::Maximum, NumpyFunctions::Maximum),
        (StaticStrings::Isnan, NumpyFunctions::Isnan),
        (StaticStrings::Isinf, NumpyFunctions::Isinf),
        (StaticStrings::Isfinite, NumpyFunctions::Isfinite),
        (StaticStrings::Sign, NumpyFunctions::Sign),
        (StaticStrings::Square, NumpyFunctions::Square),
        (StaticStrings::LogicalNot, NumpyFunctions::LogicalNot),
        (StaticStrings::Deg2rad, NumpyFunctions::Deg2rad),
        (StaticStrings::Radians, NumpyFunctions::Deg2rad),
        (StaticStrings::Rad2deg, NumpyFunctions::Rad2deg),
        (StaticStrings::Degrees, NumpyFunctions::Rad2deg),
        (StaticStrings::Add, NumpyFunctions::Add),
        (StaticStrings::Subtract, NumpyFunctions::Subtract),
        (StaticStrings::Multiply, NumpyFunctions::Multiply),
        (StaticStrings::Divide, NumpyFunctions::Divide),
        (StaticStrings::TrueDivide, NumpyFunctions::Divide),
        (StaticStrings::FloorDivide, NumpyFunctions::FloorDivide),
        (StaticStrings::Remainder, NumpyFunctions::Remainder),
        (StaticStrings::Mod, NumpyFunctions::Remainder),
        (StaticStrings::Power, NumpyFunctions::Power),
        (StaticStrings::Arctan2, NumpyFunctions::Arctan2),
        (StaticStrings::LogicalAnd, NumpyFunctions::LogicalAnd),
        (StaticStrings::LogicalOr, NumpyFunctions::LogicalOr),
        (StaticStrings::Round, NumpyFunctions::Round),
        (StaticStrings::Around, NumpyFunctions::Round),
        (StaticStrings::Where, NumpyFunctions::Where),
        (StaticStrings::Clip, NumpyFunctions::Clip),
        (StaticStrings::All, NumpyFunctions::All),
        (StaticStrings::NumpyAny, NumpyFunctions::Any),
        (StaticStrings::Prod, NumpyFunctions::Prod),
        (StaticStrings::Std, NumpyFunctions::Std),
        (StaticStrings::Var, NumpyFunctions::Var),
        (StaticStrings::Argmax, NumpyFunctions::Argmax),
        (StaticStrings::Argmin, NumpyFunctions::Argmin),
        (StaticStrings::Cumsum, NumpyFunctions::Cumsum),
        (StaticStrings::Median, NumpyFunctions::Median),
        (StaticStrings::Concatenate, NumpyFunctions::Concatenate),
        (StaticStrings::Vstack, NumpyFunctions::Vstack),
        (StaticStrings::Hstack, NumpyFunctions::Hstack),
        (StaticStrings::Append, NumpyFunctions::Append),
        (StaticStrings::Empty, NumpyFunctions::Empty),
        (StaticStrings::ZerosLike, NumpyFunctions::ZerosLike),
        (StaticStrings::OnesLike, NumpyFunctions::OnesLike),
        (StaticStrings::EmptyLike, NumpyFunctions::EmptyLike),
        (StaticStrings::FullLike, NumpyFunctions::FullLike),
        (StaticStrings::Eye, NumpyFunctions::Eye),
        (StaticStrings::Identity, NumpyFunctions::Identity),
        (StaticStrings::Reshape, NumpyFunctions::Reshape),
        (StaticStrings::Ravel, NumpyFunctions::Ravel),
        (StaticStrings::Transpose, NumpyFunctions::Transpose),
        (StaticStrings::Copy, NumpyFunctions::Copy),
        (StaticStrings::Shape, NumpyFunctions::Shape),
        (StaticStrings::Size, NumpyFunctions::Size),
        (StaticStrings::Ndim, NumpyFunctions::Ndim),
        (StaticStrings::Squeeze, NumpyFunctions::Squeeze),
        (StaticStrings::Atleast1d, NumpyFunctions::Atleast1d),
        (StaticStrings::Atleast2d, NumpyFunctions::Atleast2d),
        (StaticStrings::Sort, NumpyFunctions::Sort),
        (StaticStrings::Argsort, NumpyFunctions::Argsort),
        (StaticStrings::Unique, NumpyFunctions::Unique),
        (StaticStrings::Nonzero, NumpyFunctions::Nonzero),
        (StaticStrings::Flatnonzero, NumpyFunctions::Flatnonzero),
        (StaticStrings::ArrayEqual, NumpyFunctions::ArrayEqual),
        (StaticStrings::Allclose, NumpyFunctions::Allclose),
        (StaticStrings::Isclose, NumpyFunctions::Isclose),
    ] {
        module.set_attr(name, Value::ModuleFunction(ModuleFunctions::Numpy(function)), vm);
    }
    for (name, ty) in [
        (StaticStrings::Ndarray, Type::NdArray),
        (StaticStrings::Dtype, Type::NdDType),
        (StaticStrings::Float64, Type::NpFloat64),
        (StaticStrings::Int64, Type::NpInt64),
        (StaticStrings::BoolUnderscore, Type::NpBool),
    ] {
        module.set_attr(name, Value::from(ty), vm);
    }
    for (name, constant) in [
        (StaticStrings::Pi, Value::Float(PI)),
        (StaticStrings::AsciiLowerE, Value::Float(E)),
        (StaticStrings::MathInf, Value::Float(f64::INFINITY)),
        (StaticStrings::MathNan, Value::Float(f64::NAN)),
        (StaticStrings::Newaxis, Value::None),
    ] {
        module.set_attr(name, constant, vm);
    }
    let random = vm
        .import_native(StaticStrings::NumpyRandom)
        .expect("numpy.random is native");
    module.set_attr(StaticStrings::Random, Value::Ref(random), vm);
    module
}

/// Dispatches a call to a `numpy` function.
pub(super) fn call(vm: &mut VM<'_>, function: NumpyFunctions, args: ArgValues) -> RunResult<Value> {
    match function {
        NumpyFunctions::Array => {
            let ArrayArgs { object, dtype } = ArrayArgs::from_args(args, vm)?;
            array(vm, object, dtype)
        }
        NumpyFunctions::Asarray => {
            let AsarrayArgs { a, dtype } = AsarrayArgs::from_args(args, vm)?;
            array(vm, a, dtype)
        }
        NumpyFunctions::Arange => call_arange(vm, args),
        NumpyFunctions::Zeros => {
            let ZerosArgs { shape, dtype } = ZerosArgs::from_args(args, vm)?;
            filled_with(vm, shape, dtype, Scalar::Float(0.0))
        }
        NumpyFunctions::Ones => {
            let OnesArgs { shape, dtype } = OnesArgs::from_args(args, vm)?;
            filled_with(vm, shape, dtype, Scalar::Float(1.0))
        }
        NumpyFunctions::Full => full(vm, args),
        NumpyFunctions::Linspace => call_linspace(vm, args),
        NumpyFunctions::Sqrt => elementwise(vm, args, "sqrt", UnaryOp::Sqrt),
        NumpyFunctions::Exp => elementwise(vm, args, "exp", UnaryOp::Exp),
        NumpyFunctions::Log => elementwise(vm, args, "log", UnaryOp::Log),
        NumpyFunctions::Absolute => elementwise(vm, args, "absolute", UnaryOp::Abs),
        NumpyFunctions::Sum => call_sum(vm, args),
        NumpyFunctions::Mean => call_mean(vm, args),
        NumpyFunctions::Min => call_min(vm, args),
        NumpyFunctions::Max => call_max(vm, args),
        NumpyFunctions::Dot => call_dot(vm, args),
        NumpyFunctions::Log2 => elementwise(vm, args, "log2", UnaryOp::Log2),
        NumpyFunctions::Log10 => elementwise(vm, args, "log10", UnaryOp::Log10),
        NumpyFunctions::Log1p => elementwise(vm, args, "log1p", UnaryOp::Log1p),
        NumpyFunctions::Expm1 => elementwise(vm, args, "expm1", UnaryOp::Expm1),
        NumpyFunctions::Sin => elementwise(vm, args, "sin", UnaryOp::Sin),
        NumpyFunctions::Cos => elementwise(vm, args, "cos", UnaryOp::Cos),
        NumpyFunctions::Tan => elementwise(vm, args, "tan", UnaryOp::Tan),
        NumpyFunctions::Arcsin => elementwise(vm, args, "arcsin", UnaryOp::Arcsin),
        NumpyFunctions::Arccos => elementwise(vm, args, "arccos", UnaryOp::Arccos),
        NumpyFunctions::Arctan => elementwise(vm, args, "arctan", UnaryOp::Arctan),
        NumpyFunctions::Sinh => elementwise(vm, args, "sinh", UnaryOp::Sinh),
        NumpyFunctions::Cosh => elementwise(vm, args, "cosh", UnaryOp::Cosh),
        NumpyFunctions::Tanh => elementwise(vm, args, "tanh", UnaryOp::Tanh),
        NumpyFunctions::Floor => elementwise(vm, args, "floor", UnaryOp::Floor),
        NumpyFunctions::Ceil => elementwise(vm, args, "ceil", UnaryOp::Ceil),
        NumpyFunctions::Trunc => elementwise(vm, args, "trunc", UnaryOp::Trunc),
        NumpyFunctions::Minimum => pairwise(vm, args, "minimum", BinaryOp::Minimum),
        NumpyFunctions::Maximum => pairwise(vm, args, "maximum", BinaryOp::Maximum),
        NumpyFunctions::Isnan => elementwise(vm, args, "isnan", UnaryOp::IsNan),
        NumpyFunctions::Isinf => elementwise(vm, args, "isinf", UnaryOp::IsInf),
        NumpyFunctions::Isfinite => elementwise(vm, args, "isfinite", UnaryOp::IsFinite),
        NumpyFunctions::Sign => elementwise(vm, args, "sign", UnaryOp::Sign),
        NumpyFunctions::Square => elementwise(vm, args, "square", UnaryOp::Square),
        NumpyFunctions::LogicalNot => elementwise(vm, args, "logical_not", UnaryOp::LogicalNot),
        NumpyFunctions::Deg2rad => elementwise(vm, args, "deg2rad", UnaryOp::Deg2Rad),
        NumpyFunctions::Rad2deg => elementwise(vm, args, "rad2deg", UnaryOp::Rad2Deg),
        NumpyFunctions::Add => pairwise(vm, args, "add", BinaryOp::Add),
        NumpyFunctions::Subtract => pairwise(vm, args, "subtract", BinaryOp::Sub),
        NumpyFunctions::Multiply => pairwise(vm, args, "multiply", BinaryOp::Mul),
        NumpyFunctions::Divide => pairwise(vm, args, "divide", BinaryOp::TrueDiv),
        NumpyFunctions::FloorDivide => pairwise(vm, args, "floor_divide", BinaryOp::FloorDiv),
        NumpyFunctions::Remainder => pairwise(vm, args, "remainder", BinaryOp::Mod),
        NumpyFunctions::Power => pairwise(vm, args, "power", BinaryOp::Pow),
        NumpyFunctions::Arctan2 => pairwise(vm, args, "arctan2", BinaryOp::Arctan2),
        NumpyFunctions::LogicalAnd => pairwise(vm, args, "logical_and", BinaryOp::LogicalAnd),
        NumpyFunctions::LogicalOr => pairwise(vm, args, "logical_or", BinaryOp::LogicalOr),
        NumpyFunctions::Round => on_array(vm, args, "round", PyNdArrayImpl::round),
        NumpyFunctions::Where => call_where(vm, args),
        NumpyFunctions::Clip => on_array(vm, args, "clip", PyNdArrayImpl::clip),
        NumpyFunctions::All => on_array(vm, args, "all", PyNdArrayImpl::all),
        NumpyFunctions::Any => on_array(vm, args, "any", PyNdArrayImpl::any),
        NumpyFunctions::Prod => on_array(vm, args, "prod", PyNdArrayImpl::prod),
        NumpyFunctions::Std => on_array(vm, args, "std", PyNdArrayImpl::std),
        NumpyFunctions::Var => on_array(vm, args, "var", PyNdArrayImpl::var),
        NumpyFunctions::Argmax => on_array(vm, args, "argmax", PyNdArrayImpl::argmax),
        NumpyFunctions::Argmin => on_array(vm, args, "argmin", PyNdArrayImpl::argmin),
        NumpyFunctions::Cumsum => on_array(vm, args, "cumsum", PyNdArrayImpl::cumsum),
        NumpyFunctions::Median => call_median(vm, args),
        NumpyFunctions::Concatenate => call_concatenate(vm, args),
        NumpyFunctions::Vstack => stack(vm, args, "vstack", Join::Vertical),
        NumpyFunctions::Hstack => stack(vm, args, "hstack", Join::Horizontal),
        NumpyFunctions::Append => call_append(vm, args),
        NumpyFunctions::Empty => {
            let EmptyArgs { shape, dtype } = EmptyArgs::from_args(args, vm)?;
            filled_with(vm, shape, dtype, Scalar::Float(0.0))
        }
        NumpyFunctions::ZerosLike => like(vm, args, "zeros_like", Some(Scalar::Float(0.0))),
        NumpyFunctions::OnesLike => like(vm, args, "ones_like", Some(Scalar::Float(1.0))),
        NumpyFunctions::EmptyLike => like(vm, args, "empty_like", Some(Scalar::Float(0.0))),
        NumpyFunctions::FullLike => like(vm, args, "full_like", None),
        NumpyFunctions::Eye => call_eye(vm, args),
        NumpyFunctions::Identity => call_identity(vm, args),
        NumpyFunctions::Reshape => on_array(vm, args, "reshape", PyNdArrayImpl::reshape),
        NumpyFunctions::Ravel => on_array(vm, args, "ravel", PyNdArrayImpl::ravel),
        NumpyFunctions::Transpose => on_array(vm, args, "transpose", PyNdArrayImpl::transpose_axes),
        NumpyFunctions::Copy => on_array(vm, args, "copy", PyNdArrayImpl::copy),
        NumpyFunctions::Shape => inspect(vm, args, "shape", |view, vm| shape_tuple(view.shape(), vm)),
        NumpyFunctions::Size => inspect(vm, args, "size", |view, _| int_value(view.size())),
        NumpyFunctions::Ndim => inspect(vm, args, "ndim", |view, _| int_value(view.shape().len())),
        NumpyFunctions::Squeeze => on_array(vm, args, "squeeze", PyNdArrayImpl::squeeze),
        NumpyFunctions::Atleast1d => at_least(vm, args, "atleast_1d", 1),
        NumpyFunctions::Atleast2d => at_least(vm, args, "atleast_2d", 2),
        NumpyFunctions::Sort => derive(vm, args, "sort", sort),
        NumpyFunctions::Argsort => on_array(vm, args, "argsort", PyNdArrayImpl::argsort),
        NumpyFunctions::Unique => derive(vm, args, "unique", unique),
        NumpyFunctions::Nonzero => on_array(vm, args, "nonzero", PyNdArrayImpl::nonzero),
        NumpyFunctions::Flatnonzero => call_flatnonzero(vm, args),
        NumpyFunctions::ArrayEqual => call_array_equal(vm, args),
        NumpyFunctions::Allclose => close(vm, args, "allclose"),
        NumpyFunctions::Isclose => close(vm, args, "isclose"),
    }
}

#[derive(FromArgs)]
#[from_args(name = "array", style = c_named)]
struct ArrayArgs {
    object: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

#[derive(FromArgs)]
#[from_args(name = "asarray", style = c_named)]
struct AsarrayArgs {
    a: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

/// `np.array(object, dtype=None)` and `np.asarray(a, dtype=None)`: always a new array.
fn array(vm: &mut VM<'_>, object: Value, dtype: Value) -> RunResult<Value> {
    defer_drop!(object, vm);
    defer_drop!(dtype, vm);
    let dtype = dtype_from_value(dtype, vm)?;
    let array = array_from_value(object, dtype, vm)?;
    Ok(NdArray::allocate(array, vm.heap))
}

#[derive(FromArgs)]
#[from_args(name = "arange", style = c_named)]
struct ArangeArgs {
    start: Value,
    #[from_args(default = Value::None)]
    stop: Value,
    #[from_args(default = Value::None)]
    step: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

/// `np.arange([start,] stop[, step], dtype=None)`.
fn call_arange(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ArangeArgs {
        start,
        stop,
        step,
        dtype,
    } = ArangeArgs::from_args(args, vm)?;
    defer_drop!(start, vm);
    defer_drop!(stop, vm);
    defer_drop!(step, vm);
    defer_drop!(dtype, vm);
    let number = |value: &Value, vm: &VM<'_>| {
        scalar_from_value(value, vm)?.ok_or_else(|| {
            ExcType::type_error(format_args!(
                "unsupported operand type(s) for -: '{}' and 'int'",
                value.py_type_name(vm)
            ))
        })
    };
    let (start, stop) = match stop {
        Value::None => (Scalar::Int(0), number(start, vm)?),
        stop => (number(start, vm)?, number(stop, vm)?),
    };
    let step = match step {
        Value::None => Scalar::Int(1),
        step => number(step, vm)?,
    };
    let dtype = dtype_from_value(dtype, vm)?;
    budget!(vm, budget, raise);
    let result = arange(start, stop, step, dtype, budget).map_err(&raise)?;
    Ok(NdArray::allocate(result, vm.heap))
}

#[derive(FromArgs)]
#[from_args(name = "zeros", style = c_named)]
struct ZerosArgs {
    shape: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

#[derive(FromArgs)]
#[from_args(name = "ones", style = def)]
struct OnesArgs {
    shape: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

/// `np.zeros(shape, dtype=float)` and `np.ones(shape, dtype=None)`.
fn filled_with(vm: &mut VM<'_>, shape: Value, dtype: Value, value: Scalar) -> RunResult<Value> {
    defer_drop!(shape, vm);
    defer_drop!(dtype, vm);
    let shape = shape_from_value(shape, vm)?;
    let dtype = dtype_from_value(dtype, vm)?.unwrap_or(DType::Float64);
    budget!(vm, budget, raise);
    let result = filled(shape, value.cast(dtype), budget).map_err(&raise)?;
    Ok(NdArray::allocate(result, vm.heap))
}

#[derive(FromArgs)]
#[from_args(name = "full", style = c_named)]
struct FullArgs {
    shape: Value,
    fill_value: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

/// `np.full(shape, fill_value, dtype=None)`.
fn full(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let FullArgs {
        shape,
        fill_value,
        dtype,
    } = FullArgs::from_args(args, vm)?;
    defer_drop!(shape, vm);
    defer_drop!(fill_value, vm);
    defer_drop!(dtype, vm);
    let shape = shape_from_value(shape, vm)?;
    let value =
        scalar_from_value(fill_value, vm)?.ok_or_else(|| unsupported("fill_value must be a bool, int or float"))?;
    let value = dtype_from_value(dtype, vm)?.map_or(value, |dtype| value.cast(dtype));
    budget!(vm, budget, raise);
    let result = filled(shape, value, budget).map_err(&raise)?;
    Ok(NdArray::allocate(result, vm.heap))
}

#[derive(FromArgs)]
#[from_args(name = "linspace", style = c_named)]
struct LinspaceArgs {
    start: Value,
    stop: Value,
    #[from_args(default = Value::Int(50))]
    num: Value,
    #[from_args(default = Value::Bool(true))]
    endpoint: Value,
}

/// `np.linspace(start, stop, num=50, endpoint=True)`.
fn call_linspace(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let LinspaceArgs {
        start,
        stop,
        num,
        endpoint,
    } = LinspaceArgs::from_args(args, vm)?;
    defer_drop!(start, vm);
    defer_drop!(stop, vm);
    defer_drop!(num, vm);
    defer_drop!(endpoint, vm);
    let number = |value: &Value, vm: &VM<'_>| {
        scalar_from_value(value, vm)?
            .map(Scalar::as_f64)
            .ok_or_else(|| unsupported("linspace needs numeric start and stop"))
    };
    let (start, stop) = (number(start, vm)?, number(stop, vm)?);
    let num = match num {
        Value::Int(num) => usize::try_from(*num)
            .map_err(|_| ExcType::value_error(format_args!("Number of samples, {num}, must be non-negative.")))?,
        other => {
            return Err(ExcType::type_error(format_args!(
                "'{}' object cannot be interpreted as an integer",
                other.py_type_name(vm)
            )));
        }
    };
    let endpoint = endpoint.py_bool_sync(vm)?;
    budget!(vm, budget, raise);
    let result = linspace(start, stop, num, endpoint, budget).map_err(&raise)?;
    Ok(NdArray::allocate(result, vm.heap))
}

/// A one-argument elementwise function such as `np.sqrt(x)`.
fn elementwise(vm: &mut VM<'_>, args: ArgValues, name: &str, op: UnaryOp) -> RunResult<Value> {
    let value = args.get_one_arg(name, vm.heap)?;
    defer_drop!(value, vm);
    let array = Coerced::array_like(value, vm)?;
    budget!(vm, budget, raise);
    let result = array.with_view(vm, |view| unary(op, view, budget).map_err(&raise))?;
    Ok(NdArray::finish(result, vm.heap))
}

/// A two-argument elementwise function such as `np.minimum(a, b)`.
fn pairwise(vm: &mut VM<'_>, args: ArgValues, name: &str, op: BinaryOp) -> RunResult<Value> {
    let (a, b) = args.get_two_args(name, vm.heap)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    let (a, b) = (Coerced::array_like(a, vm)?, Coerced::array_like(b, vm)?);
    budget!(vm, budget, raise);
    let result = binary(op, a.operand(), b.operand(), budget).map_err(&raise)?;
    Ok(NdArray::finish(result, vm.heap))
}

/// Declares a reduction function, with its own `FromArgs` struct so an argument error names it.
macro_rules! reduction {
    ($function:ident, $args:ident, $name:literal, $reduction:expr) => {
        #[doc = concat!("The arguments of `numpy.", $name, "(a, axis=None)`.")]
        #[derive(FromArgs)]
        #[from_args(name = $name, style = c_named)]
        struct $args {
            a: Value,
            #[from_args(default = Value::None)]
            axis: Value,
        }

        #[doc = concat!("`np.", $name, "(a, axis=None)`: a reduction over the whole array or along one axis.")]
        fn $function(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
            let $args { a, axis } = $args::from_args(args, vm)?;
            defer_drop!(a, vm);
            defer_drop!(axis, vm);
            let array = Coerced::array_like(a, vm)?;
            array.with_view(vm, |view| reduce_whole(view, axis, $reduction, vm))
        }
    };
}

reduction!(call_sum, SumArgs, "sum", Reduce::Sum);
reduction!(call_mean, MeanArgs, "mean", Reduce::Mean);
reduction!(call_min, MinArgs, "min", Reduce::Min);
reduction!(call_max, MaxArgs, "max", Reduce::Max);

/// `np.dot(a, b)` for 1-D operands.
fn call_dot(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (a, b) = args.get_two_args("dot", vm.heap)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    let a = Coerced::array_like(a, vm)?;
    let b = Coerced::array_like(b, vm)?;
    a.with_view(vm, |a| b.with_view(vm, |b| dot_values(a, b, vm)))
}

/// An `ndarray` method, which the matching module function calls on its first argument.
type ArrayMethod = for<'h> fn(&HeapObjectRead<'h, NdArray>, ArgValues, &mut VM<'h>) -> RunResult<Value>;

/// `np.name(a, ...)` as `np.asarray(a).name(...)`.
fn on_array(vm: &mut VM<'_>, args: ArgValues, name: &str, method: ArrayMethod) -> RunResult<Value> {
    let (first, rest) = match take_receiver(args) {
        Ok(parts) => parts,
        Err(args) => {
            args.drop_with(vm);
            return Err(ExcType::type_error(format_args!(
                "{name}() missing 1 required positional argument: 'a'"
            )));
        }
    };
    defer_drop!(first, vm);
    let array = match as_array(first, vm) {
        Ok(array) => array,
        Err(error) => {
            rest.drop_with(vm);
            return Err(error);
        }
    };
    defer_drop!(array, vm);
    match array.read_as::<NdArray>(vm.heap) {
        Some(this) => method(&this, rest, vm),
        None => unreachable!("as_array returns an array"),
    }
}

/// A one-argument function that reads something off its argument as an array, such as `np.shape(a)`.
fn inspect(
    vm: &mut VM<'_>,
    args: ArgValues,
    name: &str,
    read: impl FnOnce(ArrayView<'_>, &VM<'_>) -> Value,
) -> RunResult<Value> {
    let value = args.get_one_arg(name, vm.heap)?;
    defer_drop!(value, vm);
    let array = ArrayArg::new(value, vm)?;
    Ok(read(array.view(), vm))
}

/// A one-argument function that builds a new array from its argument, such as `np.sort(a)`.
fn derive(
    vm: &mut VM<'_>,
    args: ArgValues,
    name: &str,
    build: impl FnOnce(ArrayView<'_>, Budget<'_>) -> NdResult<Array>,
) -> RunResult<Value> {
    let value = args.get_one_arg(name, vm.heap)?;
    defer_drop!(value, vm);
    let array = ArrayArg::new(value, vm)?;
    budget!(vm, budget, raise);
    let built = build(array.view(), budget).map_err(&raise)?;
    Ok(NdArray::allocate(built, vm.heap))
}

fn int_value(value: usize) -> Value {
    Value::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

fn shape_tuple(shape: &[usize], vm: &VM<'_>) -> Value {
    Tuple::allocate(shape.iter().map(|dim| int_value(*dim)).collect(), vm.heap)
}

/// `np.where(condition)`, the indices where it is true, or `np.where(condition, x, y)`.
fn call_where(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let args = args.into_pos_only("where", vm.heap)?;
    defer_drop!(args, vm);
    match args.as_slice() {
        [condition] => nonzero_tuple(ArrayArg::new(condition, vm)?.view(), vm),
        [condition, x, y] => {
            let condition = Coerced::array_like(condition, vm)?;
            let (x, y) = (Coerced::array_like(x, vm)?, Coerced::array_like(y, vm)?);
            budget!(vm, budget, raise);
            let chosen = select(condition.operand(), x.operand(), y.operand(), budget).map_err(&raise)?;
            Ok(NdArray::finish(chosen, vm.heap))
        }
        [_, _] => Err(ExcType::value_error(
            "either both or neither of x and y should be given",
        )),
        [] => Err(ExcType::type_error(
            "where() missing required argument 'condition' (pos 1)",
        )),
        several => Err(ExcType::type_error(format_args!(
            "where() takes at most 3 arguments ({} given)",
            several.len()
        ))),
    }
}

/// The arguments of `numpy.median(a, axis=None)`.
#[derive(FromArgs)]
#[from_args(name = "median", style = c_named)]
struct MedianArgs {
    #[from_args(pos_only)]
    a: Value,
    #[from_args(default = Value::None)]
    axis: Value,
}

/// `np.median(a)` over the whole array.
fn call_median(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let MedianArgs { a, axis } = MedianArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(axis, vm);
    let array = ArrayArg::new(a, vm)?;
    if optional_axis(axis, array.view().shape().len(), vm)?.is_some() {
        return Err(unsupported("median along an axis is not supported"));
    }
    budget!(vm, budget, raise);
    Ok(Value::Float(median(array.view(), budget).map_err(&raise)?))
}

/// How a join function prepares its arrays.
#[derive(Clone, Copy)]
enum Join {
    /// `np.concatenate` along an axis, counted from the end when negative.
    Axis(i64),
    /// `np.concatenate(axis=None)` and `np.append`: every array flattened.
    Flat,
    /// `np.vstack`: rows stacked, 1-D arrays being rows.
    Vertical,
    /// `np.hstack`: columns side by side, 1-D arrays end to end.
    Horizontal,
}

/// Joins `arrays` into a new array.
fn join(arrays: &[ArrayArg<'_>], how: Join, vm: &VM<'_>) -> RunResult<Value> {
    budget!(vm, budget, raise);
    let flat: Vec<Array> = match how {
        Join::Flat => arrays
            .iter()
            .map(|array| array.view().reshape(Dims::from_slice(&[array.view().size()]), budget))
            .collect::<NdResult<_>>()
            .map_err(&raise)?,
        _ => Vec::new(),
    };
    let views: Vec<ArrayView<'_>> = match how {
        Join::Flat => flat.iter().map(Array::view).collect(),
        _ => arrays.iter().map(ArrayArg::view).collect(),
    };
    // `vstack` and `hstack` give every array at least two axes or one.
    let least = match how {
        Join::Vertical => 2,
        Join::Horizontal => 1,
        Join::Axis(_) | Join::Flat => 0,
    };
    let layouts: Vec<Layout> = views
        .iter()
        .map(|view| at_least_layout(view.layout(), least))
        .collect::<NdResult<_>>()
        .map_err(&raise)?;
    let views: Vec<ArrayView<'_>> = views
        .iter()
        .zip(&layouts)
        .map(|(view, layout)| ArrayView::new(view.storage(), layout))
        .collect();
    let ndim = views.first().map_or(0, |view| view.shape().len());
    let axis = match how {
        Join::Axis(axis) if ndim > 0 => axis_index(&Value::Int(axis), ndim, vm)?,
        Join::Horizontal if ndim > 1 => 1,
        _ => 0,
    };
    let joined = concatenate(&views, axis, budget).map_err(&raise)?;
    Ok(NdArray::allocate(joined, vm.heap))
}

/// `layout` with new leading axes of length one until it has `ndim` of them.
fn at_least_layout(layout: &Layout, ndim: usize) -> NdResult<Layout> {
    let missing = ndim.saturating_sub(layout.ndim());
    let mut key = vec![IndexItem::NewAxis; missing];
    key.push(IndexItem::Ellipsis);
    layout.index(&key)
}

/// The arrays of a sequence argument such as `np.concatenate`'s first.
fn array_args<'a>(arrays: &Value, vm: &'a VM<'_>) -> RunResult<Vec<ArrayArg<'a>>> {
    let items = SequenceItems::from_value(arrays, vm.heap)
        .ok_or_else(|| unsupported("the arrays to join must be given as a list or tuple"))?;
    // One list entry can name the same array many times, and each costs a view here and in `join`.
    let per_item = size_of::<ArrayArg<'_>>() + size_of::<Layout>() + 2 * size_of::<ArrayView<'_>>();
    vm.heap
        .tracker()
        .check_allocation(items.len().saturating_mul(per_item))?;
    items.map(|item| ArrayArg::new(item, vm)).collect()
}

/// The arguments of `numpy.concatenate(arrays, axis=0)`.
#[derive(FromArgs)]
#[from_args(name = "concatenate", style = c_named)]
struct ConcatenateArgs {
    #[from_args(pos_only)]
    arrays: Value,
    #[from_args(default = Value::Int(0))]
    axis: Value,
}

fn call_concatenate(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ConcatenateArgs { arrays, axis } = ConcatenateArgs::from_args(args, vm)?;
    defer_drop!(arrays, vm);
    defer_drop!(axis, vm);
    let how = join_axis(axis, vm)?;
    join(&array_args(arrays, vm)?, how, vm)
}

/// The `axis` argument of a join: an int, or `None` to flatten.
fn join_axis(axis: &Value, vm: &VM<'_>) -> RunResult<Join> {
    match axis {
        Value::None => Ok(Join::Flat),
        Value::Int(axis) => Ok(Join::Axis(*axis)),
        other => Err(ExcType::type_error(format_args!(
            "'{}' object cannot be interpreted as an integer",
            other.py_type_name(vm)
        ))),
    }
}

/// `np.vstack(tup)` and `np.hstack(tup)`.
fn stack(vm: &mut VM<'_>, args: ArgValues, name: &str, how: Join) -> RunResult<Value> {
    let arrays = args.get_one_arg(name, vm.heap)?;
    defer_drop!(arrays, vm);
    join(&array_args(arrays, vm)?, how, vm)
}

/// The arguments of `numpy.append(arr, values, axis=None)`.
#[derive(FromArgs)]
#[from_args(name = "append", style = c_named)]
struct AppendArgs {
    #[from_args(pos_only)]
    arr: Value,
    #[from_args(pos_only)]
    values: Value,
    #[from_args(default = Value::None)]
    axis: Value,
}

fn call_append(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let AppendArgs { arr, values, axis } = AppendArgs::from_args(args, vm)?;
    defer_drop!(arr, vm);
    defer_drop!(values, vm);
    defer_drop!(axis, vm);
    let how = join_axis(axis, vm)?;
    join(&[ArrayArg::new(arr, vm)?, ArrayArg::new(values, vm)?], how, vm)
}

#[derive(FromArgs)]
#[from_args(name = "empty", style = c_named)]
struct EmptyArgs {
    shape: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

/// The arguments of `numpy.zeros_like(a, dtype=None)` and its siblings.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = def)]
struct LikeArgs {
    a: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

/// The arguments of `numpy.full_like(a, fill_value, dtype=None)`.
#[derive(FromArgs)]
#[from_args(name = "full_like", style = def)]
struct FullLikeArgs {
    a: Value,
    fill_value: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

/// `np.zeros_like`, `np.ones_like`, `np.empty_like` and, with no `value`, `np.full_like`.
fn like(vm: &mut VM<'_>, args: ArgValues, name: &'static str, value: Option<Scalar>) -> RunResult<Value> {
    let (a, fill_value, dtype) = if value.is_some() {
        let LikeArgs { a, dtype } = LikeArgs::from_args(args, vm, name)?;
        (a, Value::None, dtype)
    } else {
        let FullLikeArgs { a, fill_value, dtype } = FullLikeArgs::from_args(args, vm)?;
        (a, fill_value, dtype)
    };
    defer_drop!(a, vm);
    defer_drop!(fill_value, vm);
    defer_drop!(dtype, vm);
    let value = match value {
        Some(value) => value,
        None => {
            scalar_from_value(fill_value, vm)?.ok_or_else(|| unsupported("fill_value must be a bool, int or float"))?
        }
    };
    let array = ArrayArg::new(a, vm)?;
    let dtype = dtype_from_value(dtype, vm)?.unwrap_or(array.view().dtype());
    budget!(vm, budget, raise);
    let result = filled(array.view().shape().into(), value.cast(dtype), budget).map_err(&raise)?;
    Ok(NdArray::allocate(result, vm.heap))
}

/// The arguments of `numpy.eye(N, M=None, k=0, dtype=float)`.
#[derive(FromArgs)]
#[from_args(name = "eye", style = c_named)]
struct EyeArgs {
    #[from_args(pos_only)]
    n: Value,
    #[from_args(pos_only, default = Value::None)]
    m: Value,
    #[from_args(default = Value::Int(0))]
    k: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

fn call_eye(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let EyeArgs { n, m, k, dtype } = EyeArgs::from_args(args, vm)?;
    defer_drop!(n, vm);
    defer_drop!(m, vm);
    defer_drop!(k, vm);
    defer_drop!(dtype, vm);
    let rows = dimension(n, vm)?;
    let columns = match m {
        Value::None => rows,
        m => dimension(m, vm)?,
    };
    let Value::Int(k) = k else {
        return Err(ExcType::type_error(format_args!(
            "'{}' object cannot be interpreted as an integer",
            k.py_type_name(vm)
        )));
    };
    let dtype = dtype_from_value(dtype, vm)?.unwrap_or(DType::Float64);
    budget!(vm, budget, raise);
    let result = eye(rows, columns, *k, dtype, budget).map_err(&raise)?;
    Ok(NdArray::allocate(result, vm.heap))
}

/// The arguments of `numpy.identity(n, dtype=None)`.
#[derive(FromArgs)]
#[from_args(name = "identity", style = c_named)]
struct IdentityArgs {
    #[from_args(pos_only)]
    n: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
}

fn call_identity(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let IdentityArgs { n, dtype } = IdentityArgs::from_args(args, vm)?;
    defer_drop!(n, vm);
    defer_drop!(dtype, vm);
    let size = dimension(n, vm)?;
    let dtype = dtype_from_value(dtype, vm)?.unwrap_or(DType::Float64);
    budget!(vm, budget, raise);
    let result = eye(size, size, 0, dtype, budget).map_err(&raise)?;
    Ok(NdArray::allocate(result, vm.heap))
}

/// `np.atleast_1d(a)` and `np.atleast_2d(a)`: the array itself, or a view with leading axes added.
fn at_least(vm: &mut VM<'_>, args: ArgValues, name: &str, ndim: usize) -> RunResult<Value> {
    let value = args.get_one_arg(name, vm.heap)?;
    defer_drop!(value, vm);
    let array = as_array(value, vm)?;
    defer_drop!(array, vm);
    let Some(this) = array.read_as::<NdArray>(vm.heap) else {
        unreachable!("as_array returns an array");
    };
    let layout = this.get(vm.heap).layout();
    if layout.ndim() >= ndim {
        Ok(array.clone_with_heap(vm.heap))
    } else {
        let layout = at_least_layout(layout, ndim).map_err(nd_error)?;
        Ok(this.allocate_view(layout, vm))
    }
}

/// `np.flatnonzero(a)`: the indices of the true elements of the flattened array.
fn call_flatnonzero(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let value = args.get_one_arg("flatnonzero", vm.heap)?;
    defer_drop!(value, vm);
    let array = ArrayArg::new(value, vm)?;
    budget!(vm, budget, raise);
    let view = array.view();
    let flat = view.reshape(Dims::from_slice(&[view.size()]), budget).map_err(&raise)?;
    let indices = nonzero(flat.view(), budget).map_err(&raise)?.pop();
    Ok(indices.map_or(Value::None, |indices| NdArray::allocate(indices, vm.heap)))
}

/// `np.array_equal(a1, a2)`: whether the shapes and every element are equal.
fn call_array_equal(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (a, b) = args.get_two_args("array_equal", vm.heap)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    let (a, b) = (ArrayArg::new(a, vm)?, ArrayArg::new(b, vm)?);
    let (a, b) = (a.view(), b.view());
    budget!(vm, budget, raise);
    let equal = a.shape() == b.shape() && {
        let equal = compare(CompareOp::Eq, Operand::Array(a), Operand::Array(b), budget).map_err(&raise)?;
        all(equal.view(), budget).map_err(&raise)?
    };
    Ok(Value::Bool(equal))
}

/// The arguments of `numpy.isclose(a, b, rtol=1e-05, atol=1e-08, equal_nan=False)` and `numpy.allclose`.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = c_named)]
struct CloseArgs {
    #[from_args(pos_only)]
    a: Value,
    #[from_args(pos_only)]
    b: Value,
    #[from_args(default = Value::Float(1e-5))]
    rtol: Value,
    #[from_args(default = Value::Float(1e-8))]
    atol: Value,
    #[from_args(default = Value::Bool(false))]
    equal_nan: Value,
}

/// `np.isclose`, or `np.allclose`, which is whether every element of it is true.
fn close(vm: &mut VM<'_>, args: ArgValues, name: &'static str) -> RunResult<Value> {
    let CloseArgs {
        a,
        b,
        rtol,
        atol,
        equal_nan,
    } = CloseArgs::from_args(args, vm, name)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    defer_drop!(rtol, vm);
    defer_drop!(atol, vm);
    defer_drop!(equal_nan, vm);
    let tolerance = |value: &Value, vm: &VM<'_>| {
        scalar_from_value(value, vm)?
            .map(Scalar::as_f64)
            .ok_or_else(|| ExcType::type_error("rtol and atol must be numbers"))
    };
    let tolerances = (tolerance(rtol, vm)?, tolerance(atol, vm)?);
    let equal_nan = equal_nan.py_bool_sync(vm)?;
    let (a, b) = (Coerced::array_like(a, vm)?, Coerced::array_like(b, vm)?);
    budget!(vm, budget, raise);
    let result = isclose(a.operand(), b.operand(), tolerances, equal_nan, budget).map_err(&raise)?;
    if name == "allclose" {
        Ok(Value::Bool(all(result.view(), budget).map_err(&raise)?))
    } else {
        Ok(NdArray::finish(result, vm.heap))
    }
}
