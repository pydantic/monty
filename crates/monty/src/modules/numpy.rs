//! The `numpy` module: array creation, elementwise maths and reductions.
//!
//! Every algorithm lives in the `monty-numpy` engine; this module binds arguments,
//! converts values and maps errors. See `limitations/numpy.md` for what is missing.

use std::f64::consts::{E, PI};

use monty_numpy::{BinaryOp, DType, Scalar, UnaryOp, arange, binary, filled, linspace, unary};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    intern::StaticStrings,
    modules::ModuleFunctions,
    types::{
        Module, PyTrait, Type,
        ndarray::{
            Coerced, NdArray, Reduction, array_from_value, budget, dot_values, dtype_from_value, reduce_whole,
            scalar_from_value, shape_from_value, unsupported,
        },
    },
    value::Value,
};

/// The functions of the `numpy` module.
#[monty_macros::explicit_discriminants(checksum = 0x0b06_f91b_f9fd_0b33)]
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

reduction!(call_sum, SumArgs, "sum", Reduction::Sum);
reduction!(call_mean, MeanArgs, "mean", Reduction::Mean);
reduction!(call_min, MinArgs, "min", Reduction::Min);
reduction!(call_max, MaxArgs, "max", Reduction::Max);

/// `np.dot(a, b)` for 1-D operands.
fn call_dot(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (a, b) = args.get_two_args("dot", vm.heap)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    let a = Coerced::array_like(a, vm)?;
    let b = Coerced::array_like(b, vm)?;
    a.with_view(vm, |a| b.with_view(vm, |b| dot_values(a, b, vm)))
}
