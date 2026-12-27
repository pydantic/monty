//! The `random.Random` generator: CPython's MT19937 core plus the seeding and
//! state that `random.py` adds to it.
//!
//! [`Mt19937`] matches CPython's `init_by_array` seeding, 53-bit `random()` and
//! `getrandbits()` word packing. [`Random`] adds the `gauss()` cache and an
//! unseeded state initialized from [`RandomStart`] on the first draw.
//! Module functions use the VM's generator ([`RandomTarget::Global`]);
//! `random.Random(...)` instances use the heap.

use std::{borrow::Cow, fmt::Write, mem};

use monty_macros::pyattrs;
use monty_numpy::random::BitSource;
use monty_types::{RandomSeed, RandomStart, ResourceTracker};
use num_bigint::{BigInt, BigUint};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    hash::{HashValue, hash_python_bytes, hash_python_str, identity_hash},
    heap::{HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead, HeapReadOutput},
    intern::StaticStrings,
    modules::{
        copy::{Memo, PyDeepCopy},
        random::{RandomFunctions, random_dispatch},
    },
    py_attrs::PyAttrs,
    py_value::PyValue,
    types::{LazyHeapSet, PyTrait, Type, TypeRef, py_trait::PyObjectIdentity, str::PyStr},
    value::Value,
};

/// Words in the MT19937 state vector.
const N: usize = 624;
/// The twist offset.
const M: usize = 397;
const MATRIX_A: u32 = 0x9908_b0df;
const UPPER_MASK: u32 = 0x8000_0000;
const LOWER_MASK: u32 = 0x7fff_ffff;

/// Entropy bytes per state vector, matching CPython's `random_seed_urandom`.
pub(crate) const SEED_BYTES: usize = N * 4;

/// Module generators and initialization stream, preserved across REPL feeds and dumps.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct SessionRandom {
    /// The generator behind `random.random()` and friends.
    pub(crate) module: Random,
    /// The generator behind `numpy.random.rand()` and friends.
    #[serde(default)]
    pub(crate) numpy: Random,
    /// Lazily derived from [`RandomStart::Seed`] for unseeded instances and `seed()`.
    /// Produces deterministic states distinct from the module generator's.
    derived: Option<Mt19937>,
}

impl SessionRandom {
    /// Initializes the module generator as `random.seed(s)` under `Seed(s)`;
    /// other targets use [`Self::fresh_state`]. `None` requests host entropy.
    /// Errors only if OS entropy fails.
    pub(crate) fn first_state(&mut self, target: RandomTarget, start: &RandomStart) -> RunResult<Option<Mt19937>> {
        match (start, target) {
            (RandomStart::Seed(seed), RandomTarget::Global) => Ok(Some(Mt19937::from_key(&seed_key_from_seed(seed)))),
            _ => self.fresh_state(start),
        }
    }

    /// Initializes `seed()` / `seed(None)` or an unseeded instance from OS entropy
    /// or the next state derived from `Seed(s)`. `None` requests host entropy.
    /// Errors only if OS entropy fails.
    pub(crate) fn fresh_state(&mut self, start: &RandomStart) -> RunResult<Option<Mt19937>> {
        match start {
            RandomStart::System => Mt19937::from_os_entropy().map(Some),
            RandomStart::CallHost => Ok(None),
            RandomStart::Seed(seed) => {
                let stream = self.derived.get_or_insert_with(|| {
                    // One extra word keeps the stream distinct from `seed(s)`'s own state.
                    let mut key = seed_key_from_seed(seed);
                    key.push(DERIVED_STREAM_TAG);
                    Mt19937::from_key(&key)
                });
                let words: Vec<u32> = (0..N).map(|_| stream.next_u32()).collect();
                Ok(Some(Mt19937::from_key(&words)))
            }
        }
    }
}

/// Appended to a session seed's key for the derived stream (`SessionRandom::derived`).
const DERIVED_STREAM_TAG: u32 = 0x6d6f_6e74; // "mont"

/// A `random.Random` generator, initially unseeded until an explicit seed or
/// first draw initializes it from [`RandomStart`]. Serialized with VM/heap state
/// to preserve draws across dumps, REPL feeds and suspensions.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Random {
    /// `None` until explicitly seeded, restored with `setstate()`, or
    /// initialized on the first draw. Also temporarily `None` while
    /// [`RandomTarget::with_generator`] holds the state outside its owner.
    rng: Option<Mt19937>,
    /// `gauss()`'s spare deviate, cleared by every reseed as CPython does.
    gauss_next: Option<f64>,
    /// Which class the generator is an instance of.
    #[serde(default)]
    kind: RandomKind,
}

/// The classes a [`Random`] on the heap can be an instance of.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RandomKind {
    /// `random.Random`.
    #[default]
    Python,
    /// `numpy.random.RandomState`.
    NumpyRandomState,
    /// `numpy.random.Generator`.
    NumpyGenerator,
}

impl RandomKind {
    pub(crate) fn py_type(self) -> Type {
        match self {
            Self::Python => Type::Random,
            Self::NumpyRandomState => Type::NpRandomState,
            Self::NumpyGenerator => Type::NpGenerator,
        }
    }
}

impl Random {
    /// A generator already seeded with `rng`.
    pub(crate) fn seeded(rng: Mt19937) -> Self {
        Self {
            rng: Some(rng),
            ..Self::default()
        }
    }

    /// An instance of the class `kind`, seeded with `rng` or left for its first draw to seed.
    pub(crate) fn of_kind(kind: RandomKind, rng: Option<Mt19937>) -> Self {
        Self {
            rng,
            gauss_next: None,
            kind,
        }
    }

    pub(crate) fn kind(&self) -> RandomKind {
        self.kind
    }

    /// The core generator with the spare normal deviate, for `numpy.random`'s draws.
    pub(crate) fn parts(&mut self) -> (&mut Mt19937, &mut Option<f64>) {
        let rng = self.rng.as_mut().expect("random generator drawn from while unseeded");
        (rng, &mut self.gauss_next)
    }

    pub(crate) fn is_seeded(&self) -> bool {
        self.rng.is_some()
    }

    /// Installs a new core state, dropping the cached gaussian deviate.
    pub(crate) fn reseed(&mut self, rng: Mt19937) {
        *self = Self::of_kind(self.kind, Some(rng));
    }

    /// The core generator; callers check [`Self::is_seeded`] first.
    pub(crate) fn rng(&mut self) -> &mut Mt19937 {
        self.rng.as_mut().expect("random generator drawn from while unseeded")
    }

    /// Takes `gauss()`'s spare value, if one is cached.
    pub(crate) fn take_gauss_next(&mut self) -> Option<f64> {
        self.gauss_next.take()
    }

    /// `gauss()`'s cached spare value, as `getstate()` reports it.
    pub(crate) fn gauss_next(&self) -> Option<f64> {
        self.gauss_next
    }

    /// Caches the second deviate `gauss()` produced.
    pub(crate) fn set_gauss_next(&mut self, value: Option<f64>) {
        self.gauss_next = value;
    }

    /// `random.Random(x=None)`: `x` seeds like `seed(x)`; `None` (the default)
    /// leaves the instance unseeded until its first draw.
    pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let RandomInitArgs { x } = RandomInitArgs::from_args(args, vm)?;
        defer_drop!(x, vm);
        let random = if matches!(x, Value::None) {
            Self::default()
        } else {
            Self::seeded(Mt19937::from_key(&seed_key_from_value(x, SEED_VERSION_DEFAULT, vm)?))
        };
        Ok(Value::allocate(random, vm.heap))
    }
}

/// `Random(x=None)` — `random.Random.__init__` is a plain Python `def`.
#[derive(FromArgs)]
#[from_args(name = "Random", style = def)]
struct RandomInitArgs {
    #[from_args(default = Value::None)]
    x: Value,
}

/// The `version` `seed()` uses when none is given.
pub(crate) const SEED_VERSION_DEFAULT: i64 = 2;

/// Which generator a `random` operation acts on: a module-level one on the
/// VM, or a generator instance on the heap.
///
/// Carried by the entropy suspension (`PostConversionEffect::SeedRandom`) so
/// the resume can seed the right generator; the instance form holds no
/// reference of its own — the effect pins the object across the yield.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RandomTarget {
    /// The module-level generator behind `random.random()` and friends.
    Global,
    /// A `random.Random`, `numpy.random.RandomState` or `numpy.random.Generator` instance.
    Instance(HeapId),
    /// The module-level generator behind `numpy.random.rand()` and friends.
    Numpy,
}

impl RandomTarget {
    pub(crate) fn is_seeded(self, vm: &VM<'_>) -> bool {
        match self {
            Self::Global => vm.random.module.is_seeded(),
            Self::Numpy => vm.random.numpy.is_seeded(),
            Self::Instance(id) => match vm.heap.get(id) {
                HeapData::Random(random) => random.is_seeded(),
                _ => unreachable!("RandomTarget::Instance points at a non-Random heap entry"),
            },
        }
    }

    /// Runs `f` with the target's generator lifted out of the VM (or heap) and
    /// put back afterwards, so the closure can use `vm` freely alongside it.
    ///
    /// A nested call reaching the *same* generator inside `f` sees it as
    /// unseeded, so draw first and only then run anything that may re-enter
    /// Python (`__getitem__`, comparisons).
    pub(crate) fn with_generator<'h, T>(self, vm: &mut VM<'h>, f: impl FnOnce(&mut Random, &mut VM<'h>) -> T) -> T {
        let mut random = self.take(vm);
        let result = f(&mut random, vm);
        self.restore(vm, random);
        result
    }

    /// Installs `rng` as the target's core state, as `seed()` does.
    pub(crate) fn reseed(self, vm: &mut VM<'_>, rng: Mt19937) {
        self.with_generator(vm, |random, _| random.reseed(rng));
    }

    /// Replaces the target's generator with `random`.
    fn restore(self, vm: &mut VM<'_>, random: Random) {
        match self {
            Self::Global => vm.random.module = random,
            Self::Numpy => vm.random.numpy = random,
            Self::Instance(id) => match vm.heap.read(id) {
                HeapReadOutput::Random(handle) => *handle.get_mut(vm.heap) = random,
                _ => unreachable!("RandomTarget::Instance points at a non-Random heap entry"),
            },
        }
    }

    /// Lifts the generator out, leaving an unseeded placeholder behind.
    fn take(self, vm: &mut VM<'_>) -> Random {
        match self {
            Self::Global => mem::take(&mut vm.random.module),
            Self::Numpy => mem::take(&mut vm.random.numpy),
            Self::Instance(id) => match vm.heap.read(id) {
                HeapReadOutput::Random(handle) => {
                    let random = handle.get_mut(vm.heap);
                    let placeholder = Random::of_kind(random.kind, None);
                    mem::replace(random, placeholder)
                }
                _ => unreachable!("RandomTarget::Instance points at a non-Random heap entry"),
            },
        }
    }
}

// ============================================================================
// Seeding
// ============================================================================

/// The `init_by_array` key CPython's `random_seed` derives from a non-`None`
/// seed, with `random.py`'s `str`/`bytes` preprocessing for `version` applied
/// first.
///
/// Ints use their absolute value; floats CPython's `hash()`; `str`/`bytes` are
/// SHA-512 extended (version 2) or folded by the version 1 loop. Any other type
/// is rejected with `random.py`'s message.
pub(crate) fn seed_key_from_value(value: &Value, version: i64, vm: &VM<'_>) -> RunResult<Vec<u32>> {
    let key = match value.py_value(vm) {
        PyValue::Bool(value) => vec![u32::from(value)],
        PyValue::Int(value) => value.with_value(vm, |value| key_from_u64(value.unsigned_abs()), key_from_bigint),
        PyValue::Float(value) => key_from_u64(cpython_float_hash(value)),
        PyValue::Str(value) => key_from_text(&SeedText::Str(value.as_str(vm)), version),
        PyValue::Bytes(value) => key_from_text(&SeedText::Bytes(value.as_slice(vm)), version),
        PyValue::ByteArray(value) => {
            if version != 2 {
                return Err(ExcType::type_error_unhashable("bytearray"));
            }
            key_from_text(&SeedText::Bytes(value.get(vm.heap).as_slice()), version)
        }
        _ => return Err(ExcType::random_seed_type()),
    };
    Ok(key)
}

/// Converts a host seed using `random.seed(seed, version=2)` semantics.
fn seed_key_from_seed(seed: &RandomSeed) -> Vec<u32> {
    match seed {
        RandomSeed::Int(n) => key_from_bigint(n),
        RandomSeed::Float(f) => key_from_u64(cpython_float_hash(*f)),
        RandomSeed::Str(s) => key_from_text(&SeedText::Str(s), SEED_VERSION_DEFAULT),
        RandomSeed::Bytes(b) => key_from_text(&SeedText::Bytes(b), SEED_VERSION_DEFAULT),
    }
}

/// A `str` or `bytes` seed, which `random.py` treats alike apart from encoding.
enum SeedText<'a> {
    Str(&'a str),
    Bytes(&'a [u8]),
}

impl SeedText<'_> {
    /// The code units the version 1 loop folds: code points for `str`, and
    /// the bytes themselves for `bytes` (its `latin-1` decode).
    fn units(&self) -> Vec<u64> {
        match self {
            Self::Str(s) => s.chars().map(u64::from).collect(),
            Self::Bytes(b) => b.iter().map(|b| u64::from(*b)).collect(),
        }
    }

    /// The bytes version 2 hashes: a `str` is UTF-8 encoded first.
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Str(s) => s.as_bytes(),
            Self::Bytes(b) => b,
        }
    }

    /// Monty's own `hash()` of the seed, for a `version` CPython would hash
    /// (randomized per process there, deterministic here).
    fn hash(&self) -> u64 {
        match self {
            Self::Str(s) => hash_python_str(s),
            Self::Bytes(b) => hash_python_bytes(b),
        }
        .raw()
    }
}

/// Seeds a `str`/`bytes` the way `random.py` does for `version`: 1 folds the
/// code units with the `1000003` multiplier, 2 appends a SHA-512 digest and
/// reads the whole thing as a big-endian int; anything else hashes the object.
fn key_from_text(text: &SeedText<'_>, version: i64) -> Vec<u32> {
    match version {
        1 => {
            let units = text.units();
            let mut x: u64 = units.first().map_or(0, |first| first << 7);
            for unit in &units {
                x = x.wrapping_mul(1_000_003) ^ unit;
            }
            key_from_u64(x ^ units.len() as u64)
        }
        2 => {
            let mut data = text.bytes().to_vec();
            let digest = Sha512::digest(&data);
            data.extend_from_slice(&digest);
            key_from_biguint(&BigUint::from_bytes_be(&data))
        }
        _ => key_from_u64(text.hash()),
    }
}

/// Words of `n`'s absolute value, least significant first — the key
/// `random_seed` builds for an int.
fn key_from_bigint(n: &BigInt) -> Vec<u32> {
    key_from_biguint(n.magnitude())
}

/// Words of `n`, least significant first; zero is the single word `[0]`.
fn key_from_biguint(n: &BigUint) -> Vec<u32> {
    let words = n.to_u32_digits();
    if words.is_empty() { vec![0] } else { words }
}

/// Words of `n`, least significant first, as `random_seed` chunks an int.
fn key_from_u64(n: u64) -> Vec<u32> {
    #[expect(clippy::cast_possible_truncation, reason = "each half is masked to 32 bits")]
    let (lo, hi) = (n as u32, (n >> 32) as u32);
    if hi == 0 { vec![lo] } else { vec![lo, hi] }
}

/// CPython's `_Py_HashDouble`: the modulus-`2**61 - 1` hash `seed(float)` goes
/// through. Monty's own float hash (`Value::py_hash`) is not CPython's, so it
/// cannot be reused here without breaking seed parity. NaN hashes by object
/// identity in CPython, which has no reproducible answer; it reads as 0.
#[expect(clippy::many_single_char_names, reason = "CPython's names for the same algorithm")]
fn cpython_float_hash(v: f64) -> u64 {
    const BITS: u32 = 61;
    const MODULUS: u64 = (1 << BITS) - 1;
    const INF: i64 = 314_159;

    if v.is_nan() {
        return 0;
    }
    if v.is_infinite() {
        return (if v > 0.0 { INF } else { -INF }).cast_unsigned();
    }
    let (mut m, mut e) = libm::frexp(v);
    let sign: i64 = if m < 0.0 {
        m = -m;
        -1
    } else {
        1
    };
    let mut x: u64 = 0;
    while m != 0.0 {
        x = ((x << 28) & MODULUS) | x >> (BITS - 28);
        m *= 268_435_456.0;
        e -= 28;
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "m < 2**28 here")]
        let y = m as u64;
        m -= y as f64;
        x += y;
        if x >= MODULUS {
            x -= MODULUS;
        }
    }
    let bits = i32::try_from(BITS).expect("61 fits i32");
    let e = if e >= 0 { e % bits } else { bits - 1 - ((-1 - e) % bits) };
    let e = u32::try_from(e).expect("reduced exponent is non-negative");
    x = ((x << e) & MODULUS) | x >> (BITS - e);
    // `x` is below 2**61, so the signed product cannot overflow.
    let x = i64::try_from(x).expect("hash below 2**61") * sign;
    (if x == -1 { -2 } else { x }).cast_unsigned()
}

// ============================================================================
// MT19937
// ============================================================================

/// CPython's Mersenne Twister state, indexed exactly like `RandomObject`.
///
/// `state` always holds [`N`] words; it is a `Vec` only because serde cannot
/// derive a 624-element array.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Mt19937 {
    state: Vec<u32>,
    index: usize,
}

impl Mt19937 {
    /// `init_by_array`: the state every seed shape reduces to. An empty key
    /// behaves as `[0]`, which is what CPython builds for `seed(0)`.
    pub(crate) fn from_key(key: &[u32]) -> Self {
        if key.is_empty() {
            return Self::from_key(&[0]);
        }
        let mut mt = Self::init_genrand(19_650_218);
        let s = &mut mt.state;
        let (mut i, mut j) = (1usize, 0usize);
        for _ in 0..N.max(key.len()) {
            #[expect(clippy::cast_possible_truncation, reason = "j < key.len(), far below 2**32")]
            let j32 = j as u32;
            s[i] = (s[i] ^ (s[i - 1] ^ (s[i - 1] >> 30)).wrapping_mul(1_664_525))
                .wrapping_add(key[j])
                .wrapping_add(j32);
            i += 1;
            j += 1;
            if i >= N {
                s[0] = s[N - 1];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
        }
        for _ in 0..N - 1 {
            #[expect(clippy::cast_possible_truncation, reason = "i < N")]
            let i32 = i as u32;
            s[i] = (s[i] ^ (s[i - 1] ^ (s[i - 1] >> 30)).wrapping_mul(1_566_083_941)).wrapping_sub(i32);
            i += 1;
            if i >= N {
                s[0] = s[N - 1];
                i = 1;
            }
        }
        s[0] = 0x8000_0000;
        mt
    }

    /// Seeds from OS entropy. Failure ends the run with an uncatchable error
    /// instead of CPython's predictable time-and-pid fallback.
    pub(crate) fn from_os_entropy() -> RunResult<Self> {
        let mut bytes = [0u8; SEED_BYTES];
        getrandom::fill(&mut bytes).map_err(|err| {
            RunError::UncatchableExc(
                SimpleException::new_msg(ExcType::OSError, format!("OS entropy source unavailable: {err}")).into(),
            )
        })?;
        Ok(Self::from_entropy(&bytes))
    }

    /// Seeds from `SEED_BYTES` bytes of entropy read as little-endian words.
    pub(crate) fn from_entropy(bytes: &[u8]) -> Self {
        let words: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect();
        Self::from_key(&words)
    }

    /// `init_genrand`: the linear seeding `init_by_array` starts from, and
    /// NumPy's `RandomState` uses for an int seed.
    pub(crate) fn init_genrand(seed: u32) -> Self {
        let mut state = vec![0u32; N];
        state[0] = seed;
        for i in 1..N {
            #[expect(clippy::cast_possible_truncation, reason = "i < N")]
            let i32 = i as u32;
            state[i] = 1_812_433_253u32
                .wrapping_mul(state[i - 1] ^ (state[i - 1] >> 30))
                .wrapping_add(i32);
        }
        Self { state, index: N }
    }

    /// `genrand_uint32`: the next tempered 32-bit output.
    pub(crate) fn next_u32(&mut self) -> u32 {
        if self.index >= N {
            self.twist();
        }
        let mut y = self.state[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^ (y >> 18)
    }

    /// Regenerates all [`N`] words once the vector is exhausted.
    fn twist(&mut self) {
        fn mag(y: u32) -> u32 {
            if y & 1 == 0 { 0 } else { MATRIX_A }
        }
        let mt = &mut self.state;
        for kk in 0..N - M {
            let y = (mt[kk] & UPPER_MASK) | (mt[kk + 1] & LOWER_MASK);
            mt[kk] = mt[kk + M] ^ (y >> 1) ^ mag(y);
        }
        for kk in N - M..N - 1 {
            let y = (mt[kk] & UPPER_MASK) | (mt[kk + 1] & LOWER_MASK);
            mt[kk] = mt[kk + M - N] ^ (y >> 1) ^ mag(y);
        }
        let y = (mt[N - 1] & UPPER_MASK) | (mt[0] & LOWER_MASK);
        mt[N - 1] = mt[M - 1] ^ (y >> 1) ^ mag(y);
        self.index = 0;
    }

    /// `random()`: a float in `[0, 1)` with 53 random bits, built from two
    /// outputs exactly as `genrand_res53` does.
    pub(crate) fn random(&mut self) -> f64 {
        let a = self.next_u32() >> 5;
        let b = self.next_u32() >> 6;
        (f64::from(a) * 67_108_864.0 + f64::from(b)) * (1.0 / 9_007_199_254_740_992.0)
    }

    /// `getrandbits(k)` for `0 < k <= 128`, packed like the general case.
    pub(crate) fn getrandbits_u128(&mut self, k: u32) -> u128 {
        let mut result: u128 = 0;
        let mut remaining = k;
        let mut shift = 0;
        while remaining > 0 {
            let mut word = self.next_u32();
            if remaining < 32 {
                word >>= 32 - remaining;
            }
            result |= u128::from(word) << shift;
            shift += 32;
            remaining = remaining.saturating_sub(32);
        }
        result
    }

    /// `getrandbits(k)` for any `k > 0`, as little-endian 32-bit words: each
    /// word is one output, the last one shifted down to its remaining bits.
    /// Polls the deadline, since `k` is caller-chosen.
    pub(crate) fn getrandbits_words(&mut self, k: u64, words: usize, tracker: &ResourceTracker) -> RunResult<Vec<u32>> {
        let mut out = Vec::with_capacity(words);
        let mut remaining = k;
        for i in 0..words {
            tracker.check_time_every(i)?;
            let mut word = self.next_u32();
            if remaining < 32 {
                #[expect(clippy::cast_possible_truncation, reason = "remaining < 32")]
                let drop = 32 - remaining as u32;
                word >>= drop;
            }
            out.push(word);
            remaining = remaining.saturating_sub(32);
        }
        Ok(out)
    }

    /// Draws `k > 0` bits, preflighting the word buffer and the integer built from it.
    pub(crate) fn getrandbits_big(&mut self, k: u64, tracker: &ResourceTracker) -> RunResult<BigUint> {
        let words = usize::try_from(k.div_ceil(32)).map_err(|_| ExcType::value_error("number of bits too large"))?;
        // On 64-bit targets `BigUint::new` packs the u32 buffer into a separate u64 buffer;
        // on 32-bit targets it can reuse the input. Budget for both buffers.
        tracker.check_allocation(words.saturating_mul(8))?;
        Ok(BigUint::new(self.getrandbits_words(k, words, tracker)?))
    }

    /// `_randbelow_with_getrandbits(n)`: an int in `[0, n)` for `n > 0`, by
    /// rejection sampling `bit_length(n)` bits at a time.
    pub(crate) fn randbelow(&mut self, n: u128, tracker: &ResourceTracker) -> RunResult<u128> {
        debug_assert!(n > 0, "randbelow(0) is an empty range");
        let k = 128 - n.leading_zeros();
        let mut attempts = 0usize;
        loop {
            tracker.check_time_every(attempts)?;
            attempts = attempts.wrapping_add(1);
            let r = self.getrandbits_u128(k);
            if r < n {
                return Ok(r);
            }
        }
    }

    /// Draws uniformly below a positive bound without narrowing it.
    pub(crate) fn randbelow_big(&mut self, n: &BigUint, tracker: &ResourceTracker) -> RunResult<BigUint> {
        if let Ok(n) = u128::try_from(n) {
            return Ok(BigUint::from(self.randbelow(n, tracker)?));
        }
        let k = n.bits();
        let mut attempts = 0usize;
        loop {
            tracker.check_time_every(attempts)?;
            attempts = attempts.wrapping_add(1);
            let r = self.getrandbits_big(k, tracker)?;
            if &r < n {
                return Ok(r);
            }
        }
    }

    /// The state words and index `getstate()` reports.
    pub(crate) fn state(&self) -> (&[u32], usize) {
        (&self.state, self.index)
    }

    /// Restores a state `setstate()` validated: [`N`] words and an index in
    /// `0..=N`.
    pub(crate) fn from_state(state: Vec<u32>, index: usize) -> Self {
        debug_assert_eq!(state.len(), N);
        debug_assert!(index <= N);
        Self { state, index }
    }

    /// Words in the state vector, for `setstate()`'s size check.
    pub(crate) const fn state_len() -> usize {
        N
    }
}

impl BitSource for Mt19937 {
    fn next_u32(&mut self) -> u32 {
        Self::next_u32(self)
    }
}

// ============================================================================
// Heap object glue
// ============================================================================

impl HeapItem for Random {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {
        // A generator owns no heap references.
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Random> {
    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).kind.py_type().into()
    }

    fn py_type_name(&self, vm: &VM<'h>) -> Cow<'h, str> {
        Cow::Borrowed(match self.get(vm.heap).kind {
            RandomKind::Python => "Random",
            kind => kind.py_type().name(),
        })
    }

    /// Generators hash by identity, as any class without `__eq__` does.
    fn py_hash(&self, _: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(identity_hash(self.id())))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let identity = self.py_identity().encoded();
        Ok(match self.get(vm.heap).kind {
            RandomKind::Python => write!(f, "<random.Random object at 0x{identity:x}>"),
            RandomKind::NumpyRandomState => write!(f, "RandomState(MT19937) at 0x{identity:X}"),
            RandomKind::NumpyGenerator => write!(f, "Generator(MT19937) at 0x{identity:X}"),
        }?)
    }

    /// `VERSION`, the state-format number `getstate()` reports.
    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let version = attr.static_string(vm) == Some(StaticStrings::RandomVersion)
            && self.get(vm.heap).kind == RandomKind::Python;
        Ok(version.then_some(CallResult::Value(Value::Int(3))))
    }
}

impl<'h> HeapRead<'h, Random> {
    /// Allocates a generator at the same point in the same sequence.
    ///
    /// How `copy.copy` rebuilds a generator: CPython pickles `getstate()` into
    /// a fresh `Random`, so the two draw the same numbers from then on. An
    /// unseeded generator copies as unseeded, and the two then take *separate*
    /// entropy from the host — CPython seeds at construction, so its copies
    /// agree (see `limitations/copy.md`).
    pub(crate) fn allocate_like(&self, vm: &mut VM<'h>) -> Value {
        let source = self.get(vm.heap);
        let copy = Random {
            rng: source.rng.clone(),
            gauss_next: source.gauss_next,
            kind: source.kind,
        };
        Value::allocate(copy, vm.heap)
    }
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, Random> {
    /// A generator holds no Python values, so its deep copy is the shallow one.
    #[inline(never)]
    fn py_deep_copy(&self, _source: &Value, _memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        Ok(self.allocate_like(vm))
    }
}

pub(crate) struct PyRandomImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyRandomImpl {
    type Receiver = HeapObjectRead<'heap, Random>;

    #[pymethod(Random)]
    fn random<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Random, args, vm)
    }

    #[pymethod(Seed)]
    fn seed<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Seed, args, vm)
    }

    #[pymethod(Getstate)]
    fn getstate<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Getstate, args, vm)
    }

    #[pymethod(Setstate)]
    fn setstate<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Setstate, args, vm)
    }

    #[pymethod(Getrandbits)]
    fn getrandbits<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Getrandbits,
            args,
            vm,
        )
    }

    #[pymethod(Randbytes)]
    fn randbytes<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Randbytes, args, vm)
    }

    #[pymethod(Randrange)]
    fn randrange<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Randrange, args, vm)
    }

    #[pymethod(Randint)]
    fn randint<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Randint, args, vm)
    }

    #[pymethod(Choice)]
    fn choice<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Choice, args, vm)
    }

    #[pymethod(Choices)]
    fn choices<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Choices, args, vm)
    }

    #[pymethod(Shuffle)]
    fn shuffle<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Shuffle, args, vm)
    }

    #[pymethod(Sample)]
    fn sample<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Sample, args, vm)
    }

    #[pymethod(Uniform)]
    fn uniform<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Uniform, args, vm)
    }

    #[pymethod(Triangular)]
    fn triangular<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Triangular, args, vm)
    }

    #[pymethod(Normalvariate)]
    fn normalvariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Normalvariate,
            args,
            vm,
        )
    }

    #[pymethod(Gauss)]
    fn gauss<'h>(this: &mut HeapObjectRead<'h, Random>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        random_dispatch(RandomTarget::Instance(this.id()), RandomFunctions::Gauss, args, vm)
    }

    #[pymethod(Lognormvariate)]
    fn lognormvariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Lognormvariate,
            args,
            vm,
        )
    }

    #[pymethod(Expovariate)]
    fn expovariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Expovariate,
            args,
            vm,
        )
    }

    #[pymethod(Vonmisesvariate)]
    fn vonmisesvariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Vonmisesvariate,
            args,
            vm,
        )
    }

    #[pymethod(Gammavariate)]
    fn gammavariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Gammavariate,
            args,
            vm,
        )
    }

    #[pymethod(Betavariate)]
    fn betavariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Betavariate,
            args,
            vm,
        )
    }

    #[pymethod(Paretovariate)]
    fn paretovariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Paretovariate,
            args,
            vm,
        )
    }

    #[pymethod(Weibullvariate)]
    fn weibullvariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Weibullvariate,
            args,
            vm,
        )
    }

    #[pymethod(Binomialvariate)]
    fn binomialvariate<'h>(
        this: &mut HeapObjectRead<'h, Random>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        random_dispatch(
            RandomTarget::Instance(this.id()),
            RandomFunctions::Binomialvariate,
            args,
            vm,
        )
    }
}
