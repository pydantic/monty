//! The `numpy.random` module: the legacy functions, `RandomState` and `default_rng`.
//!
//! Every generator is the MT19937 core of `random`, seeded and drawn from as NumPy's
//! `RandomState` does, so a seeded legacy stream gives NumPy's values. A `Generator` shares
//! that core, where NumPy's is PCG64. See `limitations/numpy.md`.

use monty_macros::pyattrs;
use monty_numpy::{
    Array, DType, Dims,
    random::{choice, integers, normal, permutation, shuffle, shuffled, uniform},
    take,
};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropWithContext, HeapObjectRead, HeapReadOutput},
    intern::StaticStrings,
    modules::{
        ModuleFunctions,
        random::{RandomRetry, request_entropy},
    },
    py_attrs::PyAttrs,
    types::{
        Module, PyTrait, Type,
        ndarray::{
            ArrayArg, NdArray, budget, dimension, dtype_from_value, scalar_from_value, shape_from_value, unsupported,
        },
        random::{Mt19937, Random, RandomKind, RandomTarget},
        sequence::SequenceItems,
    },
    value::Value,
};

/// The functions of `numpy.random`, each also a method of `RandomState` or `Generator`.
#[monty_macros::explicit_discriminants(checksum = 0xe0eb_0fd8_d01c_7635)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum NumpyRandomFunctions {
    Seed = 0,
    Rand = 1,
    Randn = 2,
    Randint = 3,
    Random = 4,
    RandomSample = 5,
    Uniform = 6,
    Normal = 7,
    StandardNormal = 8,
    Choice = 9,
    Shuffle = 10,
    Permutation = 11,
    DefaultRng = 12,
    /// `Generator.integers`, which the module does not define.
    Integers = 13,
}

/// Creates the module with the legacy functions, `default_rng` and the generator classes.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::NumpyRandom, vm.interns);
    for (name, function) in [
        (StaticStrings::Seed, NumpyRandomFunctions::Seed),
        (StaticStrings::Rand, NumpyRandomFunctions::Rand),
        (StaticStrings::Randn, NumpyRandomFunctions::Randn),
        (StaticStrings::Randint, NumpyRandomFunctions::Randint),
        (StaticStrings::Random, NumpyRandomFunctions::Random),
        (StaticStrings::RandomSample, NumpyRandomFunctions::RandomSample),
        (StaticStrings::Uniform, NumpyRandomFunctions::Uniform),
        (StaticStrings::Normal, NumpyRandomFunctions::Normal),
        (StaticStrings::StandardNormal, NumpyRandomFunctions::StandardNormal),
        (StaticStrings::Choice, NumpyRandomFunctions::Choice),
        (StaticStrings::Shuffle, NumpyRandomFunctions::Shuffle),
        (StaticStrings::Permutation, NumpyRandomFunctions::Permutation),
        (StaticStrings::DefaultRng, NumpyRandomFunctions::DefaultRng),
    ] {
        let function = Value::ModuleFunction(ModuleFunctions::NumpyRandom(function));
        module.set_attr(name, function, vm);
    }
    module.set_attr(StaticStrings::RandomState, Value::from(Type::NpRandomState), vm);
    module.set_attr(StaticStrings::Generator, Value::from(Type::NpGenerator), vm);
    module
}

/// Dispatches a module-level call, which acts on the session's `numpy.random` generator.
pub(super) fn call(vm: &mut VM<'_>, function: NumpyRandomFunctions, args: ArgValues) -> RunResult<CallResult> {
    match function {
        NumpyRandomFunctions::DefaultRng => default_rng(vm, args).map(CallResult::Value),
        _ => dispatch(RandomTarget::Numpy, function, args, vm),
    }
}

/// Runs `function` against `target`'s generator, seeding an unseeded one first.
///
/// Under `RandomStart::CallHost` that suspends for entropy, and the call is replayed on resume.
pub(crate) fn dispatch(
    target: RandomTarget,
    function: NumpyRandomFunctions,
    args: ArgValues,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    if function == NumpyRandomFunctions::Seed {
        return seed(target, args, vm);
    }
    if !target.is_seeded(vm) {
        match vm.random.fresh_state(&vm.env.os_policy.random_start) {
            Ok(Some(state)) => target.reseed(vm, state),
            Ok(None) => return Ok(request_entropy(target, Some(RandomRetry::numpy(function, args)), vm)),
            Err(error) => {
                args.drop_with(vm);
                return Err(error);
            }
        }
    }
    let value = match function {
        NumpyRandomFunctions::Rand => from_dims(target, args, "rand", false, vm),
        NumpyRandomFunctions::Randn => from_dims(target, args, "randn", true, vm),
        NumpyRandomFunctions::Random => sized(target, args, "random", false, vm),
        NumpyRandomFunctions::RandomSample => sized(target, args, "random_sample", false, vm),
        NumpyRandomFunctions::StandardNormal => sized(target, args, "standard_normal", true, vm),
        NumpyRandomFunctions::Uniform => call_uniform(target, args, vm),
        NumpyRandomFunctions::Normal => call_normal(target, args, vm),
        NumpyRandomFunctions::Randint => call_integers(target, args, "randint", vm),
        NumpyRandomFunctions::Integers => call_integers(target, args, "integers", vm),
        NumpyRandomFunctions::Choice => call_choice(target, args, vm),
        NumpyRandomFunctions::Shuffle => call_shuffle(target, args, vm),
        NumpyRandomFunctions::Permutation => call_permutation(target, args, vm),
        NumpyRandomFunctions::Seed | NumpyRandomFunctions::DefaultRng => {
            unreachable!("seed and default_rng are dispatched before the seeded check")
        }
    };
    value.map(CallResult::Value)
}

/// `seed(seed=None)`, `RandomState(seed=None)` and `default_rng(seed=None)`.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = c_named)]
struct SeedArgs {
    #[from_args(default = Value::None)]
    seed: Value,
}

/// `np.random.seed(seed=None)`: `None` takes a fresh state according to `RandomStart`.
fn seed(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let SeedArgs { seed } = SeedArgs::from_args(args, vm, "seed")?;
    defer_drop!(seed, vm);
    let state = match seeded_state(seed, RandomKind::NumpyRandomState, vm)? {
        Some(state) => state,
        None => match vm.random.fresh_state(&vm.env.os_policy.random_start)? {
            Some(state) => state,
            None => return Ok(request_entropy(target, None, vm)),
        },
    };
    target.reseed(vm, state);
    Ok(CallResult::Value(Value::None))
}

/// `np.random.RandomState(seed=None)`.
pub(crate) fn random_state_init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    new_generator(vm, args, "RandomState", RandomKind::NumpyRandomState)
}

/// `np.random.default_rng(seed=None)`.
fn default_rng(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    new_generator(vm, args, "default_rng", RandomKind::NumpyGenerator)
}

/// A generator instance of `kind`; without a seed its first draw seeds it.
fn new_generator(vm: &mut VM<'_>, args: ArgValues, name: &'static str, kind: RandomKind) -> RunResult<Value> {
    let SeedArgs { seed } = SeedArgs::from_args(args, vm, name)?;
    defer_drop!(seed, vm);
    let state = seeded_state(seed, kind, vm)?;
    Ok(Value::allocate(Random::of_kind(kind, state), vm.heap))
}

/// The state an int `seed` gives a generator of `kind`; `None` for `None`.
///
/// `RandomState` seeds as NumPy does, so its stream is NumPy's.
fn seeded_state(seed: &Value, kind: RandomKind, vm: &VM<'_>) -> RunResult<Option<Mt19937>> {
    let seed = match seed {
        Value::None => return Ok(None),
        Value::Int(seed) => *seed,
        Value::Bool(seed) => i64::from(*seed),
        other => {
            return Err(ExcType::type_error(format_args!(
                "seed must be an int or None, not '{}'",
                other.py_type_name(vm)
            )));
        }
    };
    if kind == RandomKind::NumpyGenerator {
        let seed = u64::try_from(seed).map_err(|_| ExcType::value_error("expected non-negative integer"))?;
        let word = |bits: u64| u32::try_from(bits & u64::from(u32::MAX)).unwrap_or(u32::MAX);
        Ok(Some(Mt19937::from_key(&[word(seed), word(seed >> 32)])))
    } else {
        let seed = u32::try_from(seed).map_err(|_| ExcType::value_error("Seed must be between 0 and 2**32 - 1"))?;
        Ok(Some(Mt19937::init_genrand(seed)))
    }
}

/// Draws an array from `target`'s generator and its spare normal deviate, as a Python value.
fn draw<'h>(
    target: RandomTarget,
    vm: &mut VM<'h>,
    make: impl FnOnce(&mut Mt19937, &mut Option<f64>, &VM<'h>) -> RunResult<Array>,
) -> RunResult<Value> {
    let array = target.with_generator(vm, |random, vm| {
        let (rng, spare) = random.parts();
        make(rng, spare, vm)
    })?;
    Ok(NdArray::finish(array, vm.heap))
}

/// Floats of `shape`: standard normal deviates, or uniform over `[0, 1)`.
fn floats(target: RandomTarget, shape: Dims, gaussian: bool, vm: &mut VM<'_>) -> RunResult<Value> {
    draw(target, vm, |rng, spare, vm| {
        budget!(vm, budget, raise);
        if gaussian {
            normal(shape, (0.0, 1.0), rng, spare, budget)
        } else {
            uniform(shape, 0.0, 1.0, rng, budget)
        }
        .map_err(&raise)
    })
}

/// `rand(d0, d1, ...)` and `randn(d0, d1, ...)`: the shape as separate arguments.
fn from_dims(target: RandomTarget, args: ArgValues, name: &str, gaussian: bool, vm: &mut VM<'_>) -> RunResult<Value> {
    let dims = args.into_pos_only(name, vm.heap)?;
    defer_drop!(dims, vm);
    let shape = dims
        .as_slice()
        .iter()
        .map(|dim| dimension(dim, vm))
        .collect::<RunResult<Dims>>()?;
    floats(target, shape, gaussian, vm)
}

/// The arguments of the functions taking only `size=None`.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = c_named)]
struct SizeArgs {
    #[from_args(default = Value::None)]
    size: Value,
}

/// `random(size=None)`, `random_sample(size=None)` and `standard_normal(size=None)`.
fn sized(
    target: RandomTarget,
    args: ArgValues,
    name: &'static str,
    gaussian: bool,
    vm: &mut VM<'_>,
) -> RunResult<Value> {
    let SizeArgs { size } = SizeArgs::from_args(args, vm, name)?;
    defer_drop!(size, vm);
    let shape = shape_of(size, vm)?;
    floats(target, shape, gaussian, vm)
}

/// The shape `size` asks for: no axes for `None`, which draws one scalar.
fn shape_of(size: &Value, vm: &VM<'_>) -> RunResult<Dims> {
    match size {
        Value::None => Ok(Dims::new()),
        size => shape_from_value(size, vm),
    }
}

/// A distribution parameter, which must be one number.
fn parameter(value: &Value, name: &str, vm: &VM<'_>) -> RunResult<f64> {
    match scalar_from_value(value, vm)? {
        Some(scalar) => Ok(scalar.as_f64()),
        None => Err(unsupported(format_args!(
            "{name} given as a '{}' object",
            value.py_type_name(vm)
        ))),
    }
}

/// `uniform(low=0.0, high=1.0, size=None)`.
#[derive(FromArgs)]
#[from_args(name = "uniform", style = c_named)]
struct UniformArgs {
    #[from_args(default = Value::Float(0.0))]
    low: Value,
    #[from_args(default = Value::Float(1.0))]
    high: Value,
    #[from_args(default = Value::None)]
    size: Value,
}

fn call_uniform(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let UniformArgs { low, high, size } = UniformArgs::from_args(args, vm)?;
    defer_drop!(low, vm);
    defer_drop!(high, vm);
    defer_drop!(size, vm);
    let (low, high) = (parameter(low, "low", vm)?, parameter(high, "high", vm)?);
    let shape = shape_of(size, vm)?;
    draw(target, vm, |rng, _, vm| {
        budget!(vm, budget, raise);
        uniform(shape, low, high, rng, budget).map_err(&raise)
    })
}

/// `normal(loc=0.0, scale=1.0, size=None)`.
#[derive(FromArgs)]
#[from_args(name = "normal", style = c_named)]
struct NormalArgs {
    #[from_args(default = Value::Float(0.0))]
    loc: Value,
    #[from_args(default = Value::Float(1.0))]
    scale: Value,
    #[from_args(default = Value::None)]
    size: Value,
}

fn call_normal(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let NormalArgs { loc, scale, size } = NormalArgs::from_args(args, vm)?;
    defer_drop!(loc, vm);
    defer_drop!(scale, vm);
    defer_drop!(size, vm);
    let parameters = (parameter(loc, "loc", vm)?, parameter(scale, "scale", vm)?);
    let shape = shape_of(size, vm)?;
    draw(target, vm, |rng, spare, vm| {
        budget!(vm, budget, raise);
        normal(shape, parameters, rng, spare, budget).map_err(&raise)
    })
}

/// `randint(low, high=None, size=None, dtype=int)` and
/// `Generator.integers(low, high=None, size=None, dtype=np.int64, endpoint=False)`.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = c_named)]
struct IntegersArgs {
    low: Value,
    #[from_args(default = Value::None)]
    high: Value,
    #[from_args(default = Value::None)]
    size: Value,
    #[from_args(default = Value::None)]
    dtype: Value,
    #[from_args(default = Value::None)]
    endpoint: Value,
}

/// Integers from `low` up to `high`, or from 0 up to `low` when `high` is not given.
fn call_integers(target: RandomTarget, args: ArgValues, name: &'static str, vm: &mut VM<'_>) -> RunResult<Value> {
    let IntegersArgs {
        low,
        high,
        size,
        dtype,
        endpoint,
    } = IntegersArgs::from_args(args, vm, name)?;
    defer_drop!(low, vm);
    defer_drop!(high, vm);
    defer_drop!(size, vm);
    defer_drop!(dtype, vm);
    defer_drop!(endpoint, vm);
    if !matches!(dtype_from_value(dtype, vm)?, None | Some(DType::Int64)) {
        return Err(unsupported(format_args!(
            "a dtype other than int64 for {name} is not supported"
        )));
    }
    if name != "integers" && !matches!(endpoint, Value::None) {
        return Err(ExcType::type_error(format_args!(
            "{name}() got an unexpected keyword argument 'endpoint'"
        )));
    }
    let endpoint = endpoint.py_bool_sync(vm)?;
    let bound = |value: &Value, what: &str| match value {
        Value::Int(bound) => Ok(*bound),
        Value::Bool(bound) => Ok(i64::from(*bound)),
        other => Err(unsupported(format_args!(
            "{what} given as a '{}' object is not supported",
            other.py_type_name(vm)
        ))),
    };
    let (low, high) = match high {
        Value::None => (0, bound(low, "low")?),
        high => (bound(low, "low")?, bound(high, "high")?),
    };
    // The largest value to draw, which `high` itself is only with `endpoint`.
    let top = if endpoint { Some(high) } else { high.checked_sub(1) };
    let Some(top) = top.filter(|top| *top >= low) else {
        return Err(ExcType::value_error(match (low, endpoint) {
            (0, false) => "high <= 0",
            (_, false) => "low >= high",
            (_, true) => "low > high",
        }));
    };
    let shape = shape_of(size, vm)?;
    draw(target, vm, |rng, _, vm| {
        budget!(vm, budget, raise);
        integers(shape, low, top.abs_diff(low), rng, budget).map_err(&raise)
    })
}

/// `choice(a, size=None, replace=True, p=None)`.
#[derive(FromArgs)]
#[from_args(name = "choice", style = c_named)]
struct ChoiceArgs {
    a: Value,
    #[from_args(default = Value::None)]
    size: Value,
    #[from_args(default = Value::Bool(true))]
    replace: Value,
    #[from_args(default = Value::None)]
    p: Value,
}

/// Draws from `range(a)` or the 1-D array `a`.
///
/// One draw from a list or tuple returns the item itself, so it need not be a number.
fn call_choice(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let ChoiceArgs { a, size, replace, p } = ChoiceArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(size, vm);
    defer_drop!(replace, vm);
    defer_drop!(p, vm);
    let replace = replace.py_bool_sync(vm)?;
    let shape = shape_of(size, vm)?;
    // An empty population is fine when a size asks for no samples.
    let no_samples = shape.contains(&0);
    // A nested population goes the array's way, which refuses it.
    let flat = |items: &SequenceItems<'_>| {
        items.len() == 0
            || items.map_item(0, |first| {
                SequenceItems::from_value(first, vm.heap).is_none() && first.get_as::<NdArray>(vm.heap).is_none()
            })
    };
    let one_item = shape.is_empty() && SequenceItems::from_value(a, vm.heap).is_some_and(|items| flat(&items));
    let chosen = target.with_generator(vm, |random, vm| {
        let vm = &*vm;
        let population = match a {
            Value::Int(_) | Value::Bool(_) | Value::Float(_) => None,
            _ if one_item => None,
            a => Some(ArrayArg::new(a, vm)?),
        };
        let len = match (&population, a) {
            (Some(population), _) => match population.view().shape() {
                [len] => Ok(*len),
                _ => return Err(ExcType::value_error("a must be 1-dimensional")),
            },
            (None, Value::Int(len)) => match usize::try_from(*len) {
                Ok(len) if len > 0 || no_samples => Ok(len),
                _ => Err("a must be greater than 0 unless no samples are taken"),
            },
            (None, a) => SequenceItems::from_value(a, vm.heap)
                .map(SequenceItems::len)
                .ok_or("a must be 1-dimensional or an integer"),
        };
        let len = match len {
            Ok(0) if !no_samples => {
                return Err(ExcType::value_error("'a' cannot be empty unless no samples are taken"));
            }
            Ok(len) => len,
            Err(message) => return Err(ExcType::value_error(message)),
        };
        let weights = match p {
            Value::None => None,
            p => Some(ArrayArg::new(p, vm)?),
        };
        budget!(vm, budget, raise);
        let weights = weights.as_ref().map(ArrayArg::view);
        let positions = choice(shape, len, replace, weights, random.parts().0, budget).map_err(&raise)?;
        match &population {
            Some(population) => take(population.view(), positions.view(), budget).map_err(&raise),
            None => Ok(positions),
        }
    })?;
    match (SequenceItems::from_value(a, vm.heap), chosen.view().first()) {
        (Some(items), Some(position)) if one_item => {
            let position = usize::try_from(position.as_i64()).unwrap_or_default();
            Ok(items.clone_item(position, vm.heap))
        }
        _ => Ok(NdArray::finish(chosen, vm.heap)),
    }
}

/// `shuffle(x)`: reorders a list, or the sub-arrays along an array's first axis, in place.
fn call_shuffle(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let x = args.get_one_arg("shuffle", vm.heap)?;
    defer_drop!(x, vm);
    let Value::Ref(id) = x else {
        return Err(ExcType::type_error(format_args!(
            "object of type '{}' has no len()",
            x.py_type_name(vm)
        )));
    };
    match vm.heap.read(*id) {
        HeapReadOutput::List(list) => target.with_generator(vm, |random, vm| {
            let len = list.get(vm.heap).len();
            let rng = random.parts().0;
            shuffle(len, rng, |a, b| list.get_mut(vm.heap).swap(a, b));
        }),
        HeapReadOutput::NdArray(array) => {
            let mixed = target.with_generator(vm, |random, vm| {
                budget!(vm, budget, raise);
                shuffled(array.get(vm.heap).view(vm.heap), random.parts().0, budget).map_err(&raise)
            })?;
            array.store(&mixed, vm)?;
        }
        _ => {
            return Err(ExcType::type_error(format_args!(
                "'{}' object does not support item assignment",
                x.py_type_name(vm)
            )));
        }
    }
    Ok(Value::None)
}

/// `permutation(x)`: `range(x)` shuffled, or a shuffled copy of the array `x`.
fn call_permutation(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let x = args.get_one_arg("permutation", vm.heap)?;
    defer_drop!(x, vm);
    draw(target, vm, |rng, _, vm| {
        budget!(vm, budget, raise);
        if let Value::Int(len) = x {
            permutation(usize::try_from(*len).unwrap_or(0), rng, budget).map_err(&raise)
        } else {
            let array = ArrayArg::new(x, vm)?;
            if array.view().shape().is_empty() {
                Err(ExcType::index_error("x must be an integer or at least 1-dimensional"))
            } else {
                shuffled(array.view(), rng, budget).map_err(&raise)
            }
        }
    })
}

/// A method of a generator instance.
fn method(
    this: &HeapObjectRead<'_, Random>,
    function: NumpyRandomFunctions,
    args: ArgValues,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    dispatch(RandomTarget::Instance(this.id()), function, args, vm)
}

pub(crate) struct PyNpRandomStateImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyNpRandomStateImpl {
    type Receiver = HeapObjectRead<'heap, Random>;

    #[pymethod(Seed)]
    fn seed<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Seed, args, vm)
    }

    #[pymethod(Rand)]
    fn rand<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Rand, args, vm)
    }

    #[pymethod(Randn)]
    fn randn<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Randn, args, vm)
    }

    #[pymethod(Randint)]
    fn randint<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Randint, args, vm)
    }

    #[pymethod(Random)]
    fn random<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Random, args, vm)
    }

    #[pymethod(RandomSample)]
    fn random_sample<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::RandomSample, args, vm)
    }

    #[pymethod(Uniform)]
    fn uniform<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Uniform, args, vm)
    }

    #[pymethod(Normal)]
    fn normal<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Normal, args, vm)
    }

    #[pymethod(StandardNormal)]
    fn standard_normal<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::StandardNormal, args, vm)
    }

    #[pymethod(Choice)]
    fn choice<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Choice, args, vm)
    }

    #[pymethod(Shuffle)]
    fn shuffle<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Shuffle, args, vm)
    }

    #[pymethod(Permutation)]
    fn permutation<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Permutation, args, vm)
    }
}

pub(crate) struct PyNpGeneratorImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyNpGeneratorImpl {
    type Receiver = HeapObjectRead<'heap, Random>;

    #[pymethod(Random)]
    fn random<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Random, args, vm)
    }

    #[pymethod(Integers)]
    fn integers<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Integers, args, vm)
    }

    #[pymethod(Uniform)]
    fn uniform<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Uniform, args, vm)
    }

    #[pymethod(Normal)]
    fn normal<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Normal, args, vm)
    }

    #[pymethod(StandardNormal)]
    fn standard_normal<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::StandardNormal, args, vm)
    }

    #[pymethod(Choice)]
    fn choice<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Choice, args, vm)
    }

    #[pymethod(Shuffle)]
    fn shuffle<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Shuffle, args, vm)
    }

    #[pymethod(Permutation)]
    fn permutation<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        method(this, NumpyRandomFunctions::Permutation, args, vm)
    }
}
