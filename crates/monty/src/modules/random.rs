//! Implementation of Python's `random` module.
//!
//! The pure-Python bodies of `Lib/random.py` are ported here 1:1 on top of the
//! [`Mt19937`] core in `types::random`, so a seeded generator produces exactly
//! CPython's sequence: `randrange`, `choice`, `shuffle`, `sample`, `choices`
//! and the distributions all consume the same draws in the same order. The
//! module-level functions and the `random.Random` methods share one
//! dispatcher, [`random_dispatch`], parameterised by the [`RandomTarget`].
//!
//! The first draw seeds an unseeded generator according to `RandomStart`:
//! OS entropy, a session seed, or an `os.urandom` host call. For host calls,
//! [`apply_seed_random`] seeds the generator and retries the draw on resume.
//! See `limitations/random.md` for divergences.

use std::{
    f64::consts::{E, PI, TAU},
    mem,
};

use ahash::AHashSet;
use monty_types::{OsFunctionCall, ResourceTracker, UrandomArgs};
use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{Signed, ToPrimitive, Zero};
use serde::{Deserialize, Serialize};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM, unpack_exact},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    heap::{ContainsHeap, DropGuard, DropWithContext},
    intern::StaticStrings,
    modules::ModuleFunctions,
    os_dispatch::{PostConversionEffect, urandom_reply_error},
    resource_checks::try_vec_with_capacity,
    types::{
        Bytes, List, LongInt, Module, PyTrait, Tuple, Type,
        iter::collect_owned_iterable,
        long_int::{bigint_to_f64_checked, integer_value},
        random::{Mt19937, RandomTarget, SEED_BYTES, seed_key_from_value},
        tuple::TupleVec,
    },
    value::{VALUE_SIZE, Value, float_pow},
};

/// `random` module functions, each also a method of `random.Random`.
#[monty_macros::explicit_discriminants(checksum = 0xd4e4_a18d_730b_1274)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, Serialize, Deserialize)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum RandomFunctions {
    Random = 0,
    Seed = 1,
    Getstate = 2,
    Setstate = 3,
    Getrandbits = 4,
    Randbytes = 5,
    Randrange = 6,
    Randint = 7,
    Choice = 8,
    Choices = 9,
    Shuffle = 10,
    Sample = 11,
    Uniform = 12,
    Triangular = 13,
    Normalvariate = 14,
    Gauss = 15,
    Lognormvariate = 16,
    Expovariate = 17,
    Vonmisesvariate = 18,
    Gammavariate = 19,
    Betavariate = 20,
    Paretovariate = 21,
    Weibullvariate = 22,
    Binomialvariate = 23,
}

/// Every function with the interned name it is bound to, for the module
/// namespace and for method lookup on `random.Random`.
const RANDOM_FUNCTIONS: &[(StaticStrings, RandomFunctions)] = &[
    (StaticStrings::Random, RandomFunctions::Random),
    (StaticStrings::Seed, RandomFunctions::Seed),
    (StaticStrings::Getstate, RandomFunctions::Getstate),
    (StaticStrings::Setstate, RandomFunctions::Setstate),
    (StaticStrings::Getrandbits, RandomFunctions::Getrandbits),
    (StaticStrings::Randbytes, RandomFunctions::Randbytes),
    (StaticStrings::Randrange, RandomFunctions::Randrange),
    (StaticStrings::Randint, RandomFunctions::Randint),
    (StaticStrings::Choice, RandomFunctions::Choice),
    (StaticStrings::Choices, RandomFunctions::Choices),
    (StaticStrings::Shuffle, RandomFunctions::Shuffle),
    (StaticStrings::Sample, RandomFunctions::Sample),
    (StaticStrings::Uniform, RandomFunctions::Uniform),
    (StaticStrings::Triangular, RandomFunctions::Triangular),
    (StaticStrings::Normalvariate, RandomFunctions::Normalvariate),
    (StaticStrings::Gauss, RandomFunctions::Gauss),
    (StaticStrings::Lognormvariate, RandomFunctions::Lognormvariate),
    (StaticStrings::Expovariate, RandomFunctions::Expovariate),
    (StaticStrings::Vonmisesvariate, RandomFunctions::Vonmisesvariate),
    (StaticStrings::Gammavariate, RandomFunctions::Gammavariate),
    (StaticStrings::Betavariate, RandomFunctions::Betavariate),
    (StaticStrings::Paretovariate, RandomFunctions::Paretovariate),
    (StaticStrings::Weibullvariate, RandomFunctions::Weibullvariate),
    (StaticStrings::Binomialvariate, RandomFunctions::Binomialvariate),
];

/// Creates the `random` module.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::Random, vm.interns);
    for (name, function) in RANDOM_FUNCTIONS {
        module.set_attr(*name, Value::ModuleFunction(ModuleFunctions::Random(*function)), vm);
    }
    module.set_attr(StaticStrings::RandomClass, Value::from(Type::Random), vm);
    module
}

/// Dispatches a module-level call, which acts on the VM's own generator.
pub(super) fn call(vm: &mut VM<'_>, function: RandomFunctions, args: ArgValues) -> RunResult<CallResult> {
    random_dispatch(RandomTarget::Global, function, args, vm)
}

/// Runs `function` against `target`'s generator, for module functions and
/// `Random` methods alike.
///
/// Unseeded generators initialize from `RandomStart`, except for `seed(x)` and
/// `setstate()`. `CallHost` stores the call in a [`RandomRetry`] to replay after seeding.
pub(crate) fn random_dispatch(
    target: RandomTarget,
    function: RandomFunctions,
    args: ArgValues,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    match function {
        RandomFunctions::Seed => seed(target, args, vm),
        RandomFunctions::Setstate => setstate(target, args, vm).map(CallResult::Value),
        _ => {
            if !target.is_seeded(vm) {
                match vm.random.first_state(target, &vm.env.os_policy.random_start) {
                    Ok(Some(state)) => target.reseed(vm, state),
                    Ok(None) => return Ok(request_entropy(target, Some(RandomRetry { function, args }), vm)),
                    Err(err) => {
                        args.drop_with(vm);
                        return Err(err);
                    }
                }
            }
            call_seeded(target, function, args, vm).map(CallResult::Value)
        }
    }
}

/// A draw stashed while its generator waits for host entropy, replayed by
/// [`apply_seed_random`]. Owns the call's arguments across the yield.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct RandomRetry {
    function: RandomFunctions,
    args: ArgValues,
}

impl<C: ContainsHeap> DropWithContext<C> for RandomRetry {
    fn drop_with(self, ctx: &mut C) {
        self.args.drop_with(ctx);
    }
}

/// Suspends for [`SEED_BYTES`] of host entropy, pinning an instance target
/// across the yield (released by [`apply_seed_random`] or the effect's `release`).
fn request_entropy(target: RandomTarget, retry: Option<RandomRetry>, vm: &mut VM<'_>) -> CallResult {
    if let RandomTarget::Instance(id) = target {
        vm.heap.inc_ref(id);
    }
    CallResult::OsCallWithEffect {
        call: OsFunctionCall::Urandom(UrandomArgs {
            size: SEED_BYTES as u64,
        }),
        effect: PostConversionEffect::SeedRandom { target, retry }.into(),
    }
}

/// Resume half of [`request_entropy`]: seeds `target` from the host's
/// `os.urandom` reply, then answers `None` (`seed()`) or replays the stashed
/// draw. The instance pin is dropped on every path.
pub(crate) fn apply_seed_random(
    target: RandomTarget,
    retry: Option<RandomRetry>,
    reply: Value,
    vm: &mut VM<'_>,
) -> RunResult<Value> {
    let result = seed_from_reply(target, retry, reply, vm);
    if let RandomTarget::Instance(id) = target {
        vm.heap.dec_ref(id);
    }
    result
}

/// [`apply_seed_random`] without the unpin: validates the reply as exactly
/// [`SEED_BYTES`] bytes, seeds, and replays.
fn seed_from_reply(
    target: RandomTarget,
    retry: Option<RandomRetry>,
    reply: Value,
    vm: &mut VM<'_>,
) -> RunResult<Value> {
    defer_drop!(reply, vm);
    let seeded = match reply.as_bytes(vm) {
        Some(bytes) if bytes.len() == SEED_BYTES => Ok(Mt19937::from_entropy(bytes)),
        Some(bytes) => Err(urandom_reply_error(Ok(bytes.len()), SEED_BYTES)),
        None => Err(urandom_reply_error(Err(&reply.py_type_name(vm)), SEED_BYTES)),
    };
    let rng = match seeded {
        Ok(rng) => rng,
        Err(err) => {
            retry.drop_with(vm);
            return Err(err);
        }
    };
    target.reseed(vm, rng);
    match retry {
        None => Ok(Value::None),
        Some(RandomRetry { function, args }) => match random_dispatch(target, function, args, vm)? {
            CallResult::Value(value) => Ok(value),
            other => {
                other.drop_with(vm);
                unreachable!("a seeded generator never suspends")
            }
        },
    }
}

/// Dispatch for a generator known to be seeded.
fn call_seeded(target: RandomTarget, function: RandomFunctions, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    match function {
        RandomFunctions::Random => random(target, args, vm),
        RandomFunctions::Getstate => getstate(target, args, vm),
        RandomFunctions::Getrandbits => getrandbits(target, args, vm),
        RandomFunctions::Randbytes => randbytes(target, args, vm),
        RandomFunctions::Randrange => randrange(target, args, vm),
        RandomFunctions::Randint => randint(target, args, vm),
        RandomFunctions::Choice => choice(target, args, vm),
        RandomFunctions::Choices => choices(target, args, vm),
        RandomFunctions::Shuffle => shuffle(target, args, vm),
        RandomFunctions::Sample => sample(target, args, vm),
        RandomFunctions::Uniform => uniform(target, args, vm),
        RandomFunctions::Triangular => triangular(target, args, vm),
        RandomFunctions::Normalvariate => normalvariate(target, args, vm),
        RandomFunctions::Gauss => gauss(target, args, vm),
        RandomFunctions::Lognormvariate => lognormvariate(target, args, vm),
        RandomFunctions::Expovariate => expovariate(target, args, vm),
        RandomFunctions::Vonmisesvariate => vonmisesvariate(target, args, vm),
        RandomFunctions::Gammavariate => gammavariate(target, args, vm),
        RandomFunctions::Betavariate => betavariate(target, args, vm),
        RandomFunctions::Paretovariate => paretovariate(target, args, vm),
        RandomFunctions::Weibullvariate => weibullvariate(target, args, vm),
        RandomFunctions::Binomialvariate => binomialvariate(target, args, vm),
        RandomFunctions::Seed | RandomFunctions::Setstate => {
            unreachable!("seed and setstate are dispatched before the seeded check")
        }
    }
}

// ============================================================================
// Seeding and state
// ============================================================================

/// `seed(a=None, version=2)` — a Python `def` in CPython.
#[derive(FromArgs)]
#[from_args(name = "Random.seed", style = def)]
struct SeedArgs {
    #[from_args(default = Value::None)]
    a: Value,
    #[from_args(default = Value::Int(2))]
    version: Value,
}

/// `seed(a=None, version=2)`: `None` takes a fresh state according to `RandomStart`;
/// explicit seeds follow `random.py`.
fn seed(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let SeedArgs { a, version } = SeedArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(version, vm);
    let state = if matches!(a, Value::None) {
        match vm.random.fresh_state(&vm.env.os_policy.random_start)? {
            Some(state) => state,
            None => return Ok(request_entropy(target, None, vm)),
        }
    } else {
        Mt19937::from_key(&seed_key_from_value(a, version_number(version), vm)?)
    };
    target.reseed(vm, state);
    Ok(CallResult::Value(Value::None))
}

/// The `version` a seed call named, for the `== 1` / `== 2` tests in
/// `random.py`; anything that equals neither reads as 0.
fn version_number(version: &Value) -> i64 {
    match version {
        Value::Int(i) => *i,
        Value::Bool(b) => i64::from(*b),
        #[expect(clippy::cast_possible_truncation, reason = "only 1.0 and 2.0 matter")]
        Value::Float(f) if f.fract() == 0.0 && f.abs() < 3.0 => *f as i64,
        _ => 0,
    }
}

/// `getstate()`: `(3, (624 words..., index), gauss_next)`.
fn getstate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    args.check_zero_args("Random.getstate", vm.heap)?;
    let (items, gauss_next) = target.with_generator(vm, |random, _| {
        let (words, index) = random.rng().state();
        let mut items = TupleVec::with_capacity(words.len() + 1);
        items.extend(words.iter().map(|&word| Value::Int(i64::from(word))));
        items.push(Value::Int(i64::try_from(index).expect("index fits i64")));
        (items, random.gauss_next())
    });
    let internal = Tuple::allocate(items, vm.heap);
    let gauss_next = gauss_next.map_or(Value::None, Value::Float);
    Ok(Tuple::three([Value::Int(3), internal, gauss_next], vm.heap))
}

/// `setstate(state)` — a Python `def` wrapping the C `setstate`.
#[derive(FromArgs)]
#[from_args(name = "Random.setstate", style = def)]
struct SetstateArgs {
    state: Value,
}

/// `setstate(state)`: restores a `getstate()` tuple, accepting version 2
/// states (signed words) as CPython does.
fn setstate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let SetstateArgs { state } = SetstateArgs::from_args(args, vm)?;
    defer_drop!(state, vm);

    // `version = state[0]` runs before the unpack, so a non-subscriptable
    // state reports that rather than an unpack failure.
    let version = state.py_getitem(&Value::Int(0), vm)?;
    defer_drop!(version, vm);
    let version = match version {
        Value::Int(v @ (2 | 3)) => *v,
        // `version == 3` in Python, which `3.0` satisfies.
        Value::Float(f) if f.fract() == 0.0 && (2.0..=3.0).contains(f) => {
            #[expect(clippy::cast_possible_truncation, reason = "exactly 2.0 or 3.0")]
            let v = *f as i64;
            v
        }
        other => {
            let text = other.py_str(vm)?;
            defer_drop!(text, vm);
            let text = text.as_str_heap(vm.heap, vm.interns).expect("py_str returns str");
            return Err(ExcType::value_error(format!(
                "state with version {text} passed to Random.setstate() of version 3"
            )));
        }
    };

    // `version, internalstate, self.gauss_next = state`
    let items = unpack_exact(state, 3, vm)?;
    defer_drop!(items, vm);
    let internal = &items[1];
    let gauss_next = match &items[2] {
        Value::None => None,
        Value::Float(f) => Some(*f),
        Value::Int(i) => Some(*i as f64),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        other => {
            return Err(ExcType::type_error(format!(
                "Random.setstate() gauss_next must be a float or None, not {}",
                other.py_type_name(vm)
            )));
        }
    };

    // Version 2 runs `tuple(x % (2**32) for x in internalstate)` before the
    // C-level checks, so it accepts any iterable and a non-number reports the
    // `%` error; version 3 hands the object straight to C, which wants a tuple.
    let entries: Vec<Value> = if version == 2 {
        reduce_state_words(internal, vm)?
    } else {
        let Some(tuple) = internal.get_as::<Tuple>(vm.heap) else {
            return Err(ExcType::type_error("state vector must be a tuple"));
        };
        // Size first, so an oversized tuple is rejected before it is copied.
        if tuple.as_slice().len() != Mt19937::state_len() + 1 {
            return Err(ExcType::value_error("state vector is the wrong size"));
        }
        tuple
            .as_slice()
            .iter()
            .map(|entry| entry.clone_with_heap(vm.heap))
            .collect()
    };
    defer_drop!(entries, vm);
    if entries.len() != Mt19937::state_len() + 1 {
        return Err(ExcType::value_error("state vector is the wrong size"));
    }
    let mut words = Vec::with_capacity(Mt19937::state_len());
    for entry in &entries[..Mt19937::state_len()] {
        words.push(state_word(entry, vm)?);
    }
    let index = match &entries[Mt19937::state_len()] {
        Value::Int(i) => *i,
        Value::Bool(b) => i64::from(*b),
        other => {
            return Err(ExcType::type_error(format!(
                "'{}' object cannot be interpreted as an integer",
                other.py_type_name(vm)
            )));
        }
    };
    let index = usize::try_from(index)
        .ok()
        .filter(|index| *index <= Mt19937::state_len())
        .ok_or_else(|| ExcType::value_error("invalid state"))?;

    target.with_generator(vm, |random, _| {
        random.reseed(Mt19937::from_state(words, index));
        random.set_gauss_next(gauss_next);
    });
    Ok(Value::None)
}

/// `tuple(x % (2**32) for x in internalstate)`: the reduction `random.py`
/// applies to a version 2 state before the C `setstate` sees it.
fn reduce_state_words(internal: &Value, vm: &mut VM<'_>) -> RunResult<Vec<Value>> {
    let items: Vec<Value> = collect_owned_iterable(internal.clone_with_heap(vm), vm)?;
    defer_drop!(items, vm);
    let modulus = Value::Int(1 << 32);
    let mut reduced = Vec::with_capacity(items.len());
    for item in items {
        match item.py_mod(&modulus, vm) {
            Ok(word) => reduced.push(word),
            Err(err) => {
                reduced.drop_with(vm);
                return Err(err);
            }
        }
    }
    Ok(reduced)
}

/// One state word as the C `setstate` reads it: `PyLong_AsUnsignedLong`,
/// truncated to 32 bits.
fn state_word(entry: &Value, vm: &VM<'_>) -> RunResult<u32> {
    const NEGATIVE: &str = "can't convert negative value to unsigned int";
    const TOO_LARGE: &str = "Python int too large to convert to C unsigned long";
    let overflow = |message: &str| SimpleException::new_msg(ExcType::OverflowError, message).into();
    match entry {
        Value::Bool(b) => Ok(u32::from(*b)),
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "truncation to 32 bits is the C behaviour; the sign is checked first"
        )]
        Value::Int(i) => {
            if *i < 0 {
                Err(overflow(NEGATIVE))
            } else {
                Ok(*i as u32)
            }
        }
        // Outside `i64`: `unsigned long` is 64 bits on the platforms CPython
        // is compared against, so `2**63..2**64` converts and then truncates.
        _ => match entry.as_long_int(vm) {
            Some(big) if big.sign() == num_bigint::Sign::Minus => Err(overflow(NEGATIVE)),
            #[expect(
                clippy::cast_possible_truncation,
                reason = "truncation to 32 bits is the C behaviour"
            )]
            Some(big) => u64::try_from(big)
                .map(|word| word as u32)
                .map_err(|_| overflow(TOO_LARGE)),
            None => Err(ExcType::type_error("an integer is required")),
        },
    }
}

// ============================================================================
// Core draws
// ============================================================================

/// `random()`: the next float in `[0, 1)`.
fn random(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    args.check_zero_args("Random.random", vm.heap)?;
    Ok(Value::Float(
        target.with_generator(vm, |random, _| random.rng().random()),
    ))
}

/// `getrandbits(k)`: `k` random bits as a non-negative int.
fn getrandbits(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    // A clinic `uint64_t` parameter: keywords are refused before the count.
    let k = args
        .reject_kwargs("Random.getrandbits", vm.heap)?
        .get_one_arg("Random.getrandbits", vm.heap)?;
    defer_drop!(k, vm);
    let k = k.as_int_with_overflow(vm, ExcType::overflow_c_uint64)?;
    let k = u64::try_from(k).map_err(|_| ExcType::value_error_negative_int())?;
    if k == 0 {
        return Ok(Value::Int(0));
    }
    if k <= 64 {
        #[expect(clippy::cast_possible_truncation, reason = "k <= 64")]
        let bits = target.with_generator(vm, |random, _| random.rng().getrandbits_u128(k as u32));
        return Ok(LongInt::value_from_u128(bits, vm.heap));
    }
    let bits = target.with_generator(vm, |random, vm| random.rng().getrandbits_big(k, vm.heap.tracker()))?;
    Ok(LongInt::new(BigInt::from(bits)).into_value(vm.heap))
}

/// `randbytes(n)` — a Python `def`: `getrandbits(n * 8).to_bytes(n, 'little')`.
#[derive(FromArgs)]
#[from_args(name = "Random.randbytes", style = def)]
struct RandbytesArgs {
    n: Value,
}

/// `randbytes(n)`: `n` random bytes, the little-endian bytes of `getrandbits(8n)`.
fn randbytes(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let RandbytesArgs { n } = RandbytesArgs::from_args(args, vm)?;
    defer_drop!(n, vm);
    // `getrandbits(n * 8)` is what rejects a negative or oversized count.
    let n = n.as_int_with_overflow(vm, ExcType::overflow_c_uint64)?;
    let n = usize::try_from(n).map_err(|_| ExcType::value_error_negative_int())?;
    if n == 0 {
        return Ok(Bytes::allocate(Vec::new(), vm.heap));
    }
    let bits = u64::try_from(n)
        .ok()
        .and_then(|n| n.checked_mul(8))
        .ok_or_else(ExcType::overflow_c_uint64)?;
    // The word buffer plus the exactly-sized byte buffer built from it.
    let words = n.div_ceil(4);
    vm.heap
        .tracker()
        .check_allocation(words.saturating_mul(4).saturating_add(n))?;
    let words = target.with_generator(vm, |random, vm| {
        random.rng().getrandbits_words(bits, words, vm.heap.tracker())
    })?;
    let mut bytes = Vec::with_capacity(n);
    for word in &words {
        let take = (n - bytes.len()).min(4);
        bytes.extend_from_slice(&word.to_le_bytes()[..take]);
    }
    Ok(Bytes::allocate(bytes, vm.heap))
}

/// `randrange(start, stop=None, step=1)` — a Python `def`. `step` is optional
/// rather than defaulted so the `step is not _ONE` check can tell an explicit
/// step from the default.
#[derive(FromArgs)]
#[from_args(name = "Random.randrange", style = def)]
struct RandrangeArgs {
    start: Value,
    #[from_args(default = Value::None)]
    stop: Value,
    #[from_args(default)]
    step: Option<Value>,
}

/// `randrange(start, stop=None, step=1)`: a random member of the range.
fn randrange(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let RandrangeArgs { start, stop, step } = RandrangeArgs::from_args(args, vm)?;
    defer_drop!(start, vm);
    defer_drop!(stop, vm);
    defer_drop!(step, vm);

    let istart = start.py_index_sync(vm)?;
    defer_drop!(istart, vm);
    let istop = if matches!(stop, Value::None) {
        None
    } else {
        Some(stop.py_index_sync(vm)?)
    };
    defer_drop!(istop, vm);
    let istep = match (istop, step) {
        // CPython tests `step is not _ONE` before calling `__index__` on it.
        (None, Some(step)) if !matches!(step, Value::Int(1)) => {
            return Err(ExcType::type_error("Missing a non-None stop argument"));
        }
        (Some(_), Some(step)) => step.py_index_sync(vm)?,
        _ => Value::Int(1),
    };
    defer_drop!(istep, vm);
    if matches!(istep, Value::Int(0)) {
        return Err(ExcType::value_error("zero step for randrange()"));
    }

    let (first, limit) = match istop {
        Some(istop) => (istart, istop),
        None => (&Value::Int(0), istart),
    };
    let result = if let (Value::Int(first), Value::Int(limit), Value::Int(step)) = (first, limit, istep) {
        let (first, limit, step) = (i128::from(*first), i128::from(*limit), i128::from(*step));
        let n = range_count(limit - first, &step);
        if n > 0 {
            let offset =
                target.with_generator(vm, |random, vm| random.rng().randbelow(as_u128(n), vm.heap.tracker()))?;
            Some(int_value(
                first + step * i128::try_from(offset).expect("offset below n"),
            ))
        } else {
            None
        }
    } else {
        randrange_big(target, first, limit, istep, vm)?
    };
    if let Some(value) = result {
        Ok(value)
    } else if istop.is_none() {
        Err(ExcType::value_error("empty range for randrange()"))
    } else {
        let start = randrange_arg_str(start, vm)?;
        let stop = randrange_arg_str(stop, vm)?;
        let message = if matches!(istep, Value::Int(1)) {
            format!("empty range in randrange({start}, {stop})")
        } else {
            let step = randrange_arg_str(step.as_ref().expect("a non-unit step was supplied"), vm)?;
            format!("empty range in randrange({start}, {stop}, {step})")
        };
        Err(ExcType::value_error(message))
    }
}

/// Draws from a range whose already-coerced arguments do not all fit in `i64`.
fn randrange_big(
    target: RandomTarget,
    start: &Value,
    stop: &Value,
    step: &Value,
    vm: &mut VM<'_>,
) -> RunResult<Option<Value>> {
    target.with_generator(vm, |random, vm| {
        let start = integer_value(start, vm).expect("__index__ returned an integer");
        let stop = integer_value(stop, vm).expect("__index__ returned an integer");
        let step = integer_value(step, vm).expect("__index__ returned an integer");
        let n = range_count(stop.as_ref() - start.as_ref(), step.as_ref());
        if n.is_positive() {
            let offset = random.rng().randbelow_big(n.magnitude(), vm.heap.tracker())?;
            let result = start.as_ref() + step.as_ref() * BigInt::from(offset);
            Ok(Some(LongInt::new(result).into_value(vm.heap)))
        } else {
            Ok(None)
        }
    })
}

/// `randint(a, b)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.randint", style = def)]
struct RandintArgs {
    a: Value,
    b: Value,
}

/// `randint(a, b)`: a random int in `[a, b]`.
fn randint(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let RandintArgs { a, b } = RandintArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    let a = i128::from(a.as_int(vm)?);
    let b = i128::from(b.as_int(vm)?);
    if b < a {
        return Err(ExcType::value_error(format!("empty range in randint({a}, {b})")));
    }
    let offset = target.with_generator(vm, |random, vm| {
        random.rng().randbelow(as_u128(b - a + 1), vm.heap.tracker())
    })?;
    Ok(int_value(istart_plus(a, offset)))
}

/// `start + offset` for a `randbelow` draw that cannot leave the range.
fn istart_plus(start: i128, offset: u128) -> i128 {
    start + i128::try_from(offset).expect("offset below an i64-sized range")
}

/// A positive range width as the unsigned count `randbelow` takes.
fn as_u128(n: i128) -> u128 {
    u128::try_from(n).expect("range width checked positive")
}

/// An int known to sit inside an `i64` range, back to a `Value`.
fn int_value(n: i128) -> Value {
    Value::Int(i64::try_from(n).expect("result lies within the i64 arguments"))
}

/// A non-positive count represents an empty range.
fn range_count<T: Integer>(width: T, step: &T) -> T {
    if step.is_one() { width } else { width.div_ceil(step) }
}

/// Empty-range errors format the original arguments, not their `__index__` results.
fn randrange_arg_str(value: &Value, vm: &mut VM<'_>) -> RunResult<String> {
    let text = value.py_str(vm)?;
    defer_drop!(text, vm);
    Ok(text.try_as_str(vm)?.to_owned())
}

// ============================================================================
// Sequences
// ============================================================================

/// `choice(seq)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.choice", style = def)]
struct ChoiceArgs {
    seq: Value,
}

/// `choice(seq)`: `seq[randbelow(len(seq))]`.
fn choice(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let ChoiceArgs { seq } = ChoiceArgs::from_args(args, vm)?;
    defer_drop!(seq, vm);
    let len = if seq.py_len_sync(vm)? == 0 {
        0
    } else {
        seq.py_len_sync(vm)?
    };
    // The second length can also be zero; rejection sampling would never finish.
    if len == 0 {
        return Err(ExcType::index_error("Cannot choose from an empty sequence"));
    }
    let bound = u128::try_from(len).expect("length is nonnegative");
    let index = target.with_generator(vm, |random, vm| random.rng().randbelow(bound, vm.heap.tracker()))?;
    seq.py_getitem(&Value::Int(index_value(index)), vm)
}

/// `shuffle(x)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.shuffle", style = def)]
struct ShuffleArgs {
    x: Value,
}

/// `shuffle(x)`: Fisher–Yates in place, from the end.
///
/// Lists are swapped directly. Anything else goes through `x[i], x[j] = x[j],
/// x[i]` per swap, as `random.py` does, so a tuple, `str`, set or dict fails
/// (or, for a dict keyed `0..n`, succeeds) exactly where CPython does.
fn shuffle(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let ShuffleArgs { x } = ShuffleArgs::from_args(args, vm)?;
    defer_drop_mut!(x, vm);
    let len = x.py_len_sync(vm)?;
    if let Some(list) = x.read_as::<List>(vm.heap) {
        let len = usize::try_from(len).expect("list length fits usize");
        return target.with_generator(vm, |random, vm| {
            for i in (1..len).rev() {
                vm.heap.tracker().check_time_every(i)?;
                let j = index_value(random.rng().randbelow(i as u128 + 1, vm.heap.tracker())?);
                list.get_mut(vm.heap).swap(i, usize::try_from(j).expect("j <= i"));
            }
            Ok(Value::None)
        });
    }
    for i in (1..len).rev() {
        #[expect(clippy::cast_possible_truncation, reason = "time polling uses only the low bits")]
        let step = i.cast_unsigned() as usize;
        vm.heap.tracker().check_time_every(step)?;
        let bound = u128::try_from(i).expect("index is nonnegative") + 1;
        let j = target.with_generator(vm, |random, vm| random.rng().randbelow(bound, vm.heap.tracker()))?;
        swap_items(x, i, index_value(j), vm)?;
    }
    Ok(Value::None)
}

/// `x[i], x[j] = x[j], x[i]` through the subscript protocol: both reads happen
/// before either write, and `__getitem__` may run Python, so the caller draws
/// `j` before calling.
fn swap_items(x: &mut Value, i: i64, j: i64, vm: &mut VM<'_>) -> RunResult<()> {
    let (i, j) = (Value::Int(i), Value::Int(j));
    let mut xj_guard = DropGuard::new(x.py_getitem(&j, vm)?, vm);
    let (_, vm) = xj_guard.as_parts_mut();
    let xi = x.py_getitem(&i, vm)?;
    let (xj, vm) = xj_guard.into_parts();
    // `py_setitem` consumes its value on every path, so only `xi` needs guarding.
    let mut xi_guard = DropGuard::new(xi, vm);
    let (_, vm) = xi_guard.as_parts_mut();
    x.py_setitem(i, xj, vm)?;
    let (xi, vm) = xi_guard.into_parts();
    x.py_setitem(j, xi, vm)
}

/// `sample(population, k, *, counts=None)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.sample", style = def)]
struct SampleArgs {
    population: Value,
    k: Value,
    #[from_args(kw_only, default = Value::None)]
    counts: Value,
}

/// `sample(population, k, *, counts=None)`: `k` distinct picks, in selection
/// order, drawn exactly as CPython does (pool below its set-size threshold,
/// rejection into a set above it).
fn sample(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let SampleArgs { population, k, counts } = SampleArgs::from_args(args, vm)?;
    defer_drop!(population, vm);
    defer_drop!(k, vm);
    defer_drop!(counts, vm);

    if !population.py_type_heap(vm.heap).native().is_some_and(is_sequence) {
        return Err(ExcType::type_error(
            "Population must be a sequence.  For dicts or sets, use sorted(d).",
        ));
    }
    let n = population.py_len_sync(vm)?;

    let picks = if matches!(counts, Value::None) {
        let k = sample_k(k, n, vm)?;
        let indices = sample_indices(target, n, k, vm)?;
        collect_items(population, indices.into_iter(), vm)?
    } else {
        let (cum_counts, total) = cumulative_counts(counts, vm)?;
        if usize::try_from(n) != Ok(cum_counts.len()) {
            return Err(ExcType::value_error(
                "The number of counts does not match the population",
            ));
        }
        if total.is_negative() {
            return Err(ExcType::value_error("Counts must be non-negative"));
        }
        let total = total.to_i64().ok_or_else(ExcType::overflow_c_ssize_t)?;
        let k = sample_k(k, total, vm)?;
        let selections = sample_indices(target, total, k, vm)?;
        let indices = selections
            .into_iter()
            .map(|s| i64::try_from(bisect_right(&cum_counts, s)).expect("counts length fits i64"));
        collect_items(population, indices, vm)?
    };
    Ok(List::allocate(picks, vm.heap))
}

/// Extracts `k` for `sample` without overflowing `i64` on out-of-range integers.
///
/// CPython checks `0 <= k <= n` in arbitrary precision before converting `k` to a
/// sequence length, so any integer outside `0..=n` (where `n` fits in `i64`) raises
/// `ValueError` rather than `OverflowError`.
fn sample_k(k: &Value, n: i64, vm: &mut VM<'_>) -> RunResult<i64> {
    if let Value::Int(i) = k {
        return Ok(*i);
    }
    let Some(index) = k.py_index_impl_sync(vm)? else {
        let msg = format!("'{}' object cannot be interpreted as an integer", k.py_type_name(vm));
        return Err(SimpleException::new_msg(ExcType::TypeError, msg).into());
    };
    defer_drop!(index, vm);
    let Some(big) = integer_value(index, vm) else {
        return Err(ExcType::type_error("object cannot be interpreted as an integer"));
    };
    if big.is_negative() || *big > BigInt::from(n) {
        return Err(ExcType::value_error("Sample larger than population or is negative"));
    }
    Ok(big.to_i64().expect("0..=i64::MAX fits in i64"))
}

/// The positions `sample` picks from a population of `n` — the whole
/// algorithm from `random.py`, so the draws match CPython's.
fn sample_indices(target: RandomTarget, n: i64, k: i64, vm: &mut VM<'_>) -> RunResult<Vec<i64>> {
    if !(0..=n).contains(&k) {
        return Err(ExcType::value_error("Sample larger than population or is negative"));
    }
    let k = usize::try_from(k).map_err(|_| ExcType::allocation_too_large())?;
    // `setsize = 21 + 4 ** ceil(log(k * 3, 4))` for k > 5: the point where a
    // k-sized set costs less than an n-sized pool.
    // `k` can be a `range` length near `i64::MAX`, so the arithmetic here must
    // not overflow before `check_allocation` refuses the request.
    let setsize: usize = if k > 5 {
        let exponent = (k.saturating_mul(3) as f64).ln() / 4f64.ln();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "small positive exponent"
        )]
        let exponent = exponent.ceil() as u32;
        4usize.checked_pow(exponent).map_or(usize::MAX, |table| 21 + table)
    } else {
        21
    };
    // The index buffer, the result list built from it, and the pool if used.
    let pool_size = usize::try_from(n).ok().filter(|&n| n <= setsize);
    let pool_bytes = pool_size.unwrap_or(0).saturating_mul(mem::size_of::<i64>());
    vm.heap.tracker().check_allocation(
        k.saturating_mul(VALUE_SIZE + mem::size_of::<i64>())
            .saturating_add(pool_bytes),
    )?;

    target.with_generator(vm, |random, vm| {
        let rng = random.rng();
        let mut result = try_vec_with_capacity(k)?;
        if let Some(pool_size) = pool_size {
            let mut pool = try_vec_with_capacity(pool_size)?;
            pool.extend(0..n);
            for i in 0..k {
                vm.heap.tracker().check_time_every(i)?;
                let j = index_value(rng.randbelow((pool_size - i) as u128, vm.heap.tracker())?);
                let j = usize::try_from(j).expect("j < pool_size");
                result.push(pool[j]);
                pool[j] = pool[pool_size - i - 1];
            }
        } else {
            let mut selected = AHashSet::new();
            selected.try_reserve(k).map_err(|_| ExcType::allocation_too_large())?;
            let bound = u128::try_from(n).expect("length is nonnegative");
            let mut attempts = 0usize;
            for i in 0..k {
                vm.heap.tracker().check_time_every(i)?;
                let mut j = index_value(rng.randbelow(bound, vm.heap.tracker())?);
                while selected.contains(&j) {
                    vm.heap.tracker().check_time_every(attempts)?;
                    attempts = attempts.wrapping_add(1);
                    j = index_value(rng.randbelow(bound, vm.heap.tracker())?);
                }
                selected.insert(j);
                result.push(j);
            }
        }
        Ok(result)
    })
}

/// `list(accumulate(counts))` clamped to `[i64::MIN, i64::MAX]` plus the exact
/// total for `sample(counts=...)`, which must be ints.
///
/// Because `bisect_right` only probes keys in `0..total` (where `total <= i64::MAX`),
/// clamping each partial sum to `[i64::MIN, i64::MAX]` preserves `s < partial`
/// exactly without cloning `BigInt` on every element.
fn cumulative_counts(counts: &Value, vm: &mut VM<'_>) -> RunResult<(Vec<i64>, BigInt)> {
    let items: Vec<Value> = collect_owned_iterable(counts.clone_with_heap(vm), vm)?;
    defer_drop!(items, vm);
    vm.heap
        .tracker()
        .check_allocation(items.len().saturating_mul(mem::size_of::<i64>()))?;
    let mut cumulative = try_vec_with_capacity(items.len())?;
    let mut running = BigInt::zero();
    for (i, item) in items.iter().enumerate() {
        vm.heap.tracker().check_time_every(i)?;
        let Some(count) = integer_value(item, vm) else {
            return Err(ExcType::type_error("Counts must be integers"));
        };
        running += count.as_ref();
        let saturated = running
            .to_i64()
            .unwrap_or_else(|| if running.is_negative() { i64::MIN } else { i64::MAX });
        cumulative.push(saturated);
    }
    Ok((cumulative, running))
}

/// `choices(population, weights=None, *, cum_weights=None, k=1)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.choices", style = def)]
struct ChoicesArgs {
    population: Value,
    #[from_args(default = Value::None)]
    weights: Value,
    #[from_args(kw_only, default = Value::None)]
    cum_weights: Value,
    #[from_args(kw_only, default = Value::Int(1))]
    k: Value,
}

/// `choices(population, weights=None, *, cum_weights=None, k=1)`: `k` picks
/// with replacement, uniform or by (cumulative) weight.
fn choices(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let ChoicesArgs {
        population,
        weights,
        cum_weights,
        k,
    } = ChoicesArgs::from_args(args, vm)?;
    defer_drop!(population, vm);
    defer_drop!(weights, vm);
    defer_drop!(cum_weights, vm);
    defer_drop!(k, vm);

    let n = population.py_len_sync(vm)?;
    let cumulative = if matches!(cum_weights, Value::None) {
        if matches!(weights, Value::None) {
            None
        } else if matches!(weights, Value::Int(_) | Value::Bool(_)) || weights.as_long_int(vm).is_some() {
            // The common mistake `choices(pop, 5)`, which CPython names too,
            // for any int (`k=True` for a bool, as CPython's f-string prints).
            let k = weights.py_str(vm)?;
            defer_drop!(k, vm);
            return Err(ExcType::type_error(format!(
                "The number of choices must be a keyword argument: k={}",
                k.as_str_heap(vm.heap, vm.interns).expect("py_str returns str")
            )));
        } else {
            Some(cumulative_weights(weights, vm)?)
        }
    } else if matches!(weights, Value::None) {
        let items: Vec<Value> = collect_owned_iterable(cum_weights.clone_with_heap(vm), vm)?;
        defer_drop!(items, vm);
        let mut cumulative = Vec::with_capacity(items.len());
        for item in items {
            cumulative.push(to_float(item, vm)?);
        }
        Some(cumulative)
    } else {
        return Err(ExcType::type_error(
            "Cannot specify both weights and cumulative weights",
        ));
    };
    let k = usize::try_from(k.as_int(vm)?.max(0)).map_err(|_| ExcType::allocation_too_large())?;
    // The index buffer and the result list built from it.
    vm.heap
        .tracker()
        .check_allocation(k.saturating_mul(VALUE_SIZE + mem::size_of::<i64>()))?;

    let indices = match cumulative {
        None => {
            // `floor(random() * n)` with `n` as a float, as CPython computes it.
            let n_f = n as f64;
            target.with_generator(vm, |random, vm| {
                let rng = random.rng();
                let mut indices = try_vec_with_capacity(k)?;
                for i in 0..k {
                    vm.heap.tracker().check_time_every(i)?;
                    #[expect(clippy::cast_possible_truncation, reason = "0 <= floor < n for nonempty populations")]
                    let index = (rng.random() * n_f).floor() as i64;
                    indices.push(index);
                }
                Ok::<_, RunError>(indices)
            })?
        }
        Some(cumulative) => {
            if usize::try_from(n) != Ok(cumulative.len()) {
                return Err(ExcType::value_error(
                    "The number of weights does not match the population",
                ));
            }
            let total = cumulative
                .last()
                .copied()
                .ok_or_else(|| ExcType::index_error("list index out of range"))?;
            if total <= 0.0 {
                return Err(ExcType::value_error("Total of weights must be greater than zero"));
            }
            if !total.is_finite() {
                return Err(ExcType::value_error("Total of weights must be finite"));
            }
            let hi = cumulative.len() - 1;
            target.with_generator(vm, |random, vm| {
                let rng = random.rng();
                let mut indices = try_vec_with_capacity(k)?;
                for i in 0..k {
                    vm.heap.tracker().check_time_every(i)?;
                    let index = bisect_right_f64(&cumulative, rng.random() * total, hi);
                    indices.push(i64::try_from(index).expect("weights length fits i64"));
                }
                Ok::<_, RunError>(indices)
            })?
        }
    };
    let picks = collect_items(population, indices.into_iter(), vm)?;
    Ok(List::allocate(picks, vm.heap))
}

/// `list(accumulate(weights))` for `choices`, as floats.
fn cumulative_weights(weights: &Value, vm: &mut VM<'_>) -> RunResult<Vec<f64>> {
    let items: Vec<Value> = collect_owned_iterable(weights.clone_with_heap(vm), vm)?;
    defer_drop!(items, vm);
    let mut cumulative = Vec::with_capacity(items.len());
    let mut running = 0.0;
    for item in items {
        running += to_float(item, vm)?;
        cumulative.push(running);
    }
    Ok(cumulative)
}

/// `population[i]` for each index, as owned values for a new list.
fn collect_items(population: &Value, indices: impl Iterator<Item = i64>, vm: &mut VM<'_>) -> RunResult<Vec<Value>> {
    let mut items: Vec<Value> = Vec::new();
    for index in indices {
        match population.py_getitem(&Value::Int(index), vm) {
            Ok(item) => items.push(item),
            Err(err) => {
                items.drop_with(vm);
                return Err(err);
            }
        }
    }
    Ok(items)
}

/// `bisect.bisect_right(a, x)` over cumulative counts.
fn bisect_right(a: &[i64], x: i64) -> usize {
    let (mut lo, mut hi) = (0, a.len());
    while lo < hi {
        let mid = lo.midpoint(hi);
        if x < a[mid] { hi = mid } else { lo = mid + 1 }
    }
    lo
}

/// `bisect.bisect_right(a, x, 0, hi)` over cumulative weights.
fn bisect_right_f64(a: &[f64], x: f64, hi: usize) -> usize {
    let (mut lo, mut hi) = (0, hi);
    while lo < hi {
        let mid = lo.midpoint(hi);
        if x < a[mid] { hi = mid } else { lo = mid + 1 }
    }
    lo
}

/// Whether `sample` accepts `ty` as a population (`collections.abc.Sequence`).
fn is_sequence(ty: Type) -> bool {
    matches!(
        ty,
        Type::List | Type::Tuple | Type::Str | Type::Bytes | Type::ByteArray | Type::Range | Type::Deque
    )
}

/// A `randbelow` result, which always fits the `i64` length it was drawn below.
fn index_value(index: u128) -> i64 {
    i64::try_from(index).expect("index below an i64 length")
}

// ============================================================================
// Real-valued distributions
// ============================================================================

/// `uniform(a, b)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.uniform", style = def)]
struct UniformArgs {
    a: Value,
    b: Value,
}

/// `uniform(a, b)`: `a + (b - a) * random()`.
fn uniform(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let UniformArgs { a, b } = UniformArgs::from_args(args, vm)?;
    defer_drop!(a, vm);
    defer_drop!(b, vm);
    let (a, b) = (to_float(a, vm)?, to_float(b, vm)?);
    let r = target.with_generator(vm, |random, _| random.rng().random());
    Ok(Value::Float(a + (b - a) * r))
}

/// `triangular(low=0.0, high=1.0, mode=None)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.triangular", style = def)]
struct TriangularArgs {
    #[from_args(default = Value::Float(0.0))]
    low: Value,
    #[from_args(default = Value::Float(1.0))]
    high: Value,
    #[from_args(default = Value::None)]
    mode: Value,
}

/// `triangular(low=0.0, high=1.0, mode=None)`: the triangular distribution.
/// With `mode` given and `low == high`, CPython catches the `ZeroDivisionError`
/// and returns `low` itself, so an int `low` comes back as an int.
fn triangular(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let TriangularArgs { low, high, mode } = TriangularArgs::from_args(args, vm)?;
    defer_drop!(low, vm);
    defer_drop!(high, vm);
    defer_drop!(mode, vm);
    let (low_value, high_value) = (low, high);
    let (mut low, mut high) = (to_float(low_value, vm)?, to_float(high_value, vm)?);
    let mode = if matches!(mode, Value::None) {
        None
    } else {
        Some(to_float(mode, vm)?)
    };

    let mut u = target.with_generator(vm, |random, _| random.rng().random());
    let mut c = match mode {
        None => 0.5,
        Some(_) if high - low == 0.0 => return Ok(low_value.clone_with_heap(vm)),
        Some(mode) => (mode - low) / (high - low),
    };
    if u > c {
        u = 1.0 - u;
        c = 1.0 - c;
        mem::swap(&mut low, &mut high);
    }
    Ok(Value::Float(low + (high - low) * (u * c).sqrt()))
}

/// `normalvariate(mu=0.0, sigma=1.0)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.normalvariate", style = def)]
struct NormalArgs {
    #[from_args(default = Value::Float(0.0))]
    mu: Value,
    #[from_args(default = Value::Float(1.0))]
    sigma: Value,
}

/// `normalvariate(mu=0.0, sigma=1.0)`: Kinderman–Monahan ratio of uniforms.
fn normalvariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let NormalArgs { mu, sigma } = NormalArgs::from_args(args, vm)?;
    defer_drop!(mu, vm);
    defer_drop!(sigma, vm);
    let (mu, sigma) = (to_float(mu, vm)?, to_float(sigma, vm)?);
    let z = target.with_generator(vm, |random, vm| normal_deviate(random.rng(), vm.heap.tracker()))?;
    Ok(Value::Float(mu + z * sigma))
}

/// One standard normal deviate by `normalvariate`'s rejection loop.
fn normal_deviate(rng: &mut Mt19937, tracker: &ResourceTracker) -> RunResult<f64> {
    // `NV_MAGICCONST = 4 * exp(-0.5) / sqrt(2.0)`, evaluated the same way.
    let nv_magicconst = 4.0 * (-0.5f64).exp() / 2f64.sqrt();
    let mut attempts = 0usize;
    loop {
        tracker.check_time_every(attempts)?;
        attempts = attempts.wrapping_add(1);
        let u1 = rng.random();
        let u2 = 1.0 - rng.random();
        let z = nv_magicconst * (u1 - 0.5) / u2;
        let zz = z * z / 4.0;
        if zz <= -u2.ln() {
            return Ok(z);
        }
    }
}

/// `gauss(mu=0.0, sigma=1.0)` — parsed separately to preserve its error messages.
#[derive(FromArgs)]
#[from_args(name = "Random.gauss", style = def)]
struct GaussArgs {
    #[from_args(default = Value::Float(0.0))]
    mu: Value,
    #[from_args(default = Value::Float(1.0))]
    sigma: Value,
}

/// `gauss(mu=0.0, sigma=1.0)`: Box–Muller, keeping the second deviate for
/// the next call.
fn gauss(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let GaussArgs { mu, sigma } = GaussArgs::from_args(args, vm)?;
    defer_drop!(mu, vm);
    defer_drop!(sigma, vm);
    let (mu, sigma) = (to_float(mu, vm)?, to_float(sigma, vm)?);
    Ok(Value::Float(target.with_generator(vm, |random, _| {
        let z = if let Some(z) = random.take_gauss_next() {
            z
        } else {
            let rng = random.rng();
            let x2pi = rng.random() * TAU;
            let g2rad = (-2.0 * (1.0 - rng.random()).ln()).sqrt();
            random.set_gauss_next(Some(x2pi.sin() * g2rad));
            x2pi.cos() * g2rad
        };
        mu + z * sigma
    })))
}

/// `lognormvariate(mu, sigma)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.lognormvariate", style = def)]
struct LognormArgs {
    mu: Value,
    sigma: Value,
}

/// `lognormvariate(mu, sigma)`: `exp(normalvariate(mu, sigma))`.
fn lognormvariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let LognormArgs { mu, sigma } = LognormArgs::from_args(args, vm)?;
    defer_drop!(mu, vm);
    defer_drop!(sigma, vm);
    let (mu, sigma) = (to_float(mu, vm)?, to_float(sigma, vm)?);
    let z = target.with_generator(vm, |random, vm| normal_deviate(random.rng(), vm.heap.tracker()))?;
    let exponent = mu + z * sigma;
    let result = exponent.exp();
    if result.is_infinite() && exponent.is_finite() {
        Err(ExcType::overflow_math_range())
    } else {
        Ok(Value::Float(result))
    }
}

/// `expovariate(lambd=1.0)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.expovariate", style = def)]
struct ExpovariateArgs {
    #[from_args(default = Value::Float(1.0))]
    lambd: Value,
}

/// `expovariate(lambd=1.0)`: `-log(1 - random()) / lambd`.
fn expovariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let ExpovariateArgs { lambd } = ExpovariateArgs::from_args(args, vm)?;
    defer_drop!(lambd, vm);
    let lambd = to_float(lambd, vm)?;
    let r = target.with_generator(vm, |random, _| random.rng().random());
    let numerator = -(1.0 - r).ln();
    Ok(Value::Float(float_div(numerator, lambd)?))
}

/// `vonmisesvariate(mu, kappa)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.vonmisesvariate", style = def)]
struct VonmisesArgs {
    mu: Value,
    kappa: Value,
}

/// `vonmisesvariate(mu, kappa)`: Fisher's circular distribution algorithm.
#[expect(
    clippy::many_single_char_names,
    reason = "the paper's names, as random.py keeps them"
)]
fn vonmisesvariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let VonmisesArgs { mu, kappa } = VonmisesArgs::from_args(args, vm)?;
    defer_drop!(mu, vm);
    defer_drop!(kappa, vm);
    let (mu, kappa) = (to_float(mu, vm)?, to_float(kappa, vm)?);
    target.with_generator(vm, |random, vm| {
        let rng = random.rng();
        if kappa <= 1e-6 {
            return Ok(Value::Float(TAU * rng.random()));
        }
        let s = 0.5 / kappa;
        let r = s + (1.0 + s * s).sqrt();
        let mut attempts = 0usize;
        let z = loop {
            vm.heap.tracker().check_time_every(attempts)?;
            attempts = attempts.wrapping_add(1);
            let u1 = rng.random();
            let z = (PI * u1).cos();
            let d = z / (r + z);
            let u2 = rng.random();
            if u2 < 1.0 - d * d || u2 <= (1.0 - d) * d.exp() {
                break z;
            }
        };
        let q = 1.0 / r;
        let f = (q + z) / (1.0 + q * z);
        let u3 = rng.random();
        let result = if u3 > 0.5 {
            py_fmod(mu + f.acos(), TAU)
        } else {
            py_fmod(mu - f.acos(), TAU)
        };
        Ok(Value::Float(result))
    })
}

/// `gammavariate(alpha, beta)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.gammavariate", style = def)]
struct GammaArgs {
    alpha: Value,
    beta: Value,
}

/// `gammavariate(alpha, beta)`: the gamma distribution, by Cheng's method
/// above `alpha == 1`, exponential at it, and Kennedy & Gentle's below.
fn gammavariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let GammaArgs { alpha, beta } = GammaArgs::from_args(args, vm)?;
    defer_drop!(alpha, vm);
    defer_drop!(beta, vm);
    let (alpha, beta) = (to_float(alpha, vm)?, to_float(beta, vm)?);
    if alpha <= 0.0 || beta <= 0.0 {
        return Err(ExcType::value_error("gammavariate: alpha and beta must be > 0.0"));
    }
    target
        .with_generator(vm, |random, vm| {
            gamma_deviate(random.rng(), alpha, beta, vm.heap.tracker())
        })
        .map(Value::Float)
}

/// The `gammavariate` body for validated `alpha`/`beta`.
#[expect(
    clippy::float_cmp,
    reason = "`alpha == 1.0` is the exact branch condition in random.py"
)]
fn gamma_deviate(rng: &mut Mt19937, alpha: f64, beta: f64, tracker: &ResourceTracker) -> RunResult<f64> {
    let log4 = 4f64.ln();
    let sg_magicconst = 1.0 + 4.5f64.ln();
    let mut attempts = 0usize;
    if alpha > 1.0 {
        let ainv = (2.0 * alpha - 1.0).sqrt();
        let bbb = alpha - log4;
        let ccc = alpha + ainv;
        loop {
            tracker.check_time_every(attempts)?;
            attempts = attempts.wrapping_add(1);
            let u1 = rng.random();
            if !(1e-7 < u1 && u1 < 0.999_999_9) {
                continue;
            }
            let u2 = 1.0 - rng.random();
            let v = (u1 / (1.0 - u1)).ln() / ainv;
            let x = alpha * v.exp();
            let z = u1 * u1 * u2;
            let r = bbb + ccc * v - x;
            if r + sg_magicconst - 4.5 * z >= 0.0 || r >= z.ln() {
                return Ok(x * beta);
            }
        }
    } else if alpha == 1.0 {
        Ok(-(1.0 - rng.random()).ln() * beta)
    } else {
        loop {
            tracker.check_time_every(attempts)?;
            attempts = attempts.wrapping_add(1);
            let u = rng.random();
            let b = (E + alpha) / E;
            let p = b * u;
            let x = if p <= 1.0 {
                p.powf(1.0 / alpha)
            } else {
                -((b - p) / alpha).ln()
            };
            let u1 = rng.random();
            let accept = if p > 1.0 {
                u1 <= x.powf(alpha - 1.0)
            } else {
                u1 <= (-x).exp()
            };
            if accept {
                return Ok(x * beta);
            }
        }
    }
}

/// `betavariate(alpha, beta)` — parsed separately to preserve its error messages.
#[derive(FromArgs)]
#[from_args(name = "Random.betavariate", style = def)]
struct BetaArgs {
    alpha: Value,
    beta: Value,
}

/// `betavariate(alpha, beta)`: a ratio of two gamma deviates.
fn betavariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let BetaArgs { alpha, beta } = BetaArgs::from_args(args, vm)?;
    defer_drop!(alpha, vm);
    defer_drop!(beta, vm);
    let (alpha, beta) = (to_float(alpha, vm)?, to_float(beta, vm)?);
    // Both inner `gammavariate` calls validate; the first rejects `alpha`,
    // and `beta` only gets checked once `y` is non-zero, as in CPython.
    if alpha <= 0.0 {
        return Err(ExcType::value_error("gammavariate: alpha and beta must be > 0.0"));
    }
    let y = target.with_generator(vm, |random, vm| {
        gamma_deviate(random.rng(), alpha, 1.0, vm.heap.tracker())
    })?;
    if y == 0.0 {
        return Ok(Value::Float(0.0));
    }
    if beta <= 0.0 {
        return Err(ExcType::value_error("gammavariate: alpha and beta must be > 0.0"));
    }
    let z = target.with_generator(vm, |random, vm| {
        gamma_deviate(random.rng(), beta, 1.0, vm.heap.tracker())
    })?;
    Ok(Value::Float(y / (y + z)))
}

/// `paretovariate(alpha)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.paretovariate", style = def)]
struct ParetoArgs {
    alpha: Value,
}

/// `paretovariate(alpha)`: `(1 - random()) ** (-1 / alpha)`.
fn paretovariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let ParetoArgs { alpha } = ParetoArgs::from_args(args, vm)?;
    defer_drop!(alpha, vm);
    let alpha = to_float(alpha, vm)?;
    let u = 1.0 - target.with_generator(vm, |random, _| random.rng().random());
    float_pow(u, float_div(-1.0, alpha)?).map(Value::Float)
}

/// `weibullvariate(alpha, beta)` — parsed separately to preserve its error messages.
#[derive(FromArgs)]
#[from_args(name = "Random.weibullvariate", style = def)]
struct WeibullArgs {
    alpha: Value,
    beta: Value,
}

/// `weibullvariate(alpha, beta)`: `alpha * (-log(1 - random())) ** (1 / beta)`.
fn weibullvariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let WeibullArgs { alpha, beta } = WeibullArgs::from_args(args, vm)?;
    defer_drop!(alpha, vm);
    defer_drop!(beta, vm);
    let (alpha, beta) = (to_float(alpha, vm)?, to_float(beta, vm)?);
    let u = 1.0 - target.with_generator(vm, |random, _| random.rng().random());
    Ok(Value::Float(alpha * float_pow(-u.ln(), float_div(1.0, beta)?)?))
}

/// `binomialvariate(n=1, p=0.5)` — a Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random.binomialvariate", style = def)]
struct BinomialArgs {
    #[from_args(default = Value::Int(1))]
    n: Value,
    #[from_args(default = Value::Float(0.5))]
    p: Value,
}

/// `binomialvariate(n=1, p=0.5)`: successes in `n` trials — Devroye's
/// geometric method for small `n * p`, Hörmann's BTRS otherwise.
#[expect(
    clippy::float_cmp,
    reason = "`p == 0.0` / `p == 1.0` are exact edge cases in random.py"
)]
fn binomialvariate(target: RandomTarget, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let BinomialArgs { n, p } = BinomialArgs::from_args(args, vm)?;
    defer_drop!(n, vm);
    defer_drop!(p, vm);
    let n = n.as_int(vm)?;
    let p = to_float(p, vm)?;
    if n < 0 {
        return Err(ExcType::value_error("n must be non-negative"));
    }
    if p <= 0.0 || p >= 1.0 {
        return if p == 0.0 {
            Ok(Value::Int(0))
        } else if p == 1.0 {
            Ok(Value::Int(n))
        } else {
            Err(ExcType::value_error("p must be in the range 0.0 <= p <= 1.0"))
        };
    }
    target
        .with_generator(vm, |random, vm| binomial_deviate(random.rng(), n, p, vm.heap.tracker()))
        .map(Value::Int)
}

/// The `binomialvariate` body for validated `n` and `0 < p < 1`.
#[expect(clippy::cast_possible_truncation, reason = "floors of values bounded by n")]
#[expect(clippy::cast_precision_loss, reason = "n as f64, as CPython computes n * p")]
#[expect(
    clippy::many_single_char_names,
    reason = "the paper's names, as random.py keeps them"
)]
fn binomial_deviate(rng: &mut Mt19937, n: i64, p: f64, tracker: &ResourceTracker) -> RunResult<i64> {
    if n == 1 {
        return Ok(i64::from(rng.random() < p));
    }
    // Exploit symmetry to establish p <= 0.5.
    if p > 0.5 {
        return Ok(n - binomial_deviate(rng, n, 1.0 - p, tracker)?);
    }
    let n_f = n as f64;
    let mut attempts = 0usize;
    if n_f * p < 10.0 {
        // BG: Devroye's geometric method, O(np).
        let mut x: i64 = 0;
        let mut y: i64 = 0;
        let c = (1.0 - p).log2();
        if c == 0.0 {
            return Ok(x);
        }
        loop {
            tracker.check_time_every(attempts)?;
            attempts = attempts.wrapping_add(1);
            let r = rng.random();
            if r == 0.0 {
                // Retry zero draws before taking their logarithm.
                continue;
            }
            y = y.saturating_add((r.log2() / c).floor() as i64).saturating_add(1);
            if y > n {
                return Ok(x);
            }
            x += 1;
        }
    }

    // BTRS: transformed rejection with squeeze (Hörmann). `random.py` asserts
    // its precondition here, which only a NaN `p` can fail.
    if !(n_f * p >= 10.0 && p <= 0.5) {
        return Err(SimpleException::new(ExcType::AssertionError, None).into());
    }
    let spq = (n_f * p * (1.0 - p)).sqrt();
    let b = 1.15 + 2.53 * spq;
    let a = -0.0873 + 0.0248 * b + 0.01 * p;
    let c = n_f * p + 0.5;
    let vr = 0.92 - 4.2 / b;
    let mut setup: Option<(f64, f64, f64, f64)> = None;
    loop {
        tracker.check_time_every(attempts)?;
        attempts = attempts.wrapping_add(1);
        let u = rng.random() - 0.5;
        let us = 0.5 - u.abs();
        if us == 0.0 {
            // Retry before dividing by zero in the proposal below.
            continue;
        }
        let k = ((2.0 * a / us + b) * u + c).floor();
        if k < 0.0 || k > n_f {
            continue;
        }
        let k_int = k as i64;
        let mut v = rng.random();
        if us >= 0.07 && v <= vr {
            return Ok(k_int);
        }
        let (alpha, lpq, m, h) = *setup.get_or_insert_with(|| {
            let alpha = (2.83 + 5.1 / b) * spq;
            let lpq = (p / (1.0 - p)).ln();
            let m = ((n_f + 1.0) * p).floor();
            let h = libm::lgamma(m + 1.0) + libm::lgamma(n_f - m + 1.0);
            (alpha, lpq, m, h)
        });
        v *= alpha / (a / (us * us) + b);
        if v.ln() <= h - libm::lgamma(k + 1.0) - libm::lgamma(n_f - k + 1.0) + (k - m) * lpq {
            return Ok(k_int);
        }
    }
}

/// Python's `float % float`: the result takes the divisor's sign.
fn py_fmod(a: f64, b: f64) -> f64 {
    let r = a % b;
    if r != 0.0 && (r < 0.0) != (b < 0.0) { r + b } else { r }
}

/// Python's `float / float`, raising on a zero divisor.
fn float_div(numerator: f64, divisor: f64) -> RunResult<f64> {
    if divisor == 0.0 {
        Err(ExcType::zero_division().into())
    } else {
        Ok(numerator / divisor)
    }
}

/// Coerces a distribution parameter to a float, as the arithmetic in
/// `random.py` would; non-numbers raise `math`'s wording.
fn to_float(value: &Value, vm: &VM<'_>) -> RunResult<f64> {
    match value {
        Value::Float(f) => Ok(*f),
        #[expect(clippy::cast_precision_loss, reason = "int to float, as Python arithmetic does")]
        Value::Int(i) => Ok(*i as f64),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        _ => match value.as_long_int(vm) {
            Some(big) => bigint_to_f64_checked(big),
            None => Err(ExcType::type_error(format!(
                "must be real number, not {}",
                value.py_type_name(vm)
            ))),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::RANDOM_FUNCTIONS;
    use crate::{py_attrs::PyAttrs, types::random::PyRandomImpl};

    #[test]
    fn module_and_instance_method_names_match() {
        let module_names: HashSet<_> = RANDOM_FUNCTIONS.iter().map(|(name, _)| *name).collect();
        let methods = <PyRandomImpl as PyAttrs<'static>>::TABLE.entries;
        let method_names: HashSet<_> = methods.iter().map(|(name, _)| *name).collect();
        assert_eq!(RANDOM_FUNCTIONS.len(), methods.len());
        assert_eq!(module_names, method_names);
    }
}
