//! Hashing [`PyMontyClassProxy`] values without native recursion.
//!
//! A dataclass proxy hashes its fields, which may hold further proxies, directly or inside tuples.
//! CPython's `hash()` would recurse once per level, on a stack whose size the host chose and to a depth the sandbox
//! chose, so the proxies are instead hashed leaf first on an explicit stack and each result is cached.
//! A proxy's hash therefore combines its fields' hashes itself: it is not `hash()` of a tuple of them.
//!
//! The walk has no cycle check because a decoded value cannot hold itself: the arena lists every child before its
//! holder, tuples are immutable, and a proxy is frozen and hands out only a copy of its attributes.

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};

use pyo3::{
    exceptions::{PyRuntimeError, PyTypeError},
    prelude::*,
    types::{PyFrozenSet, PyTuple},
};

use super::class_instance::{ClassHeader, PyMontyClassProxy};

/// A proxy's hash, or why it has none.
pub(super) type HashOutcome = Result<ValueHash, HashFailure>;

/// The hash of a proxy, a tuple or a leaf value.
#[derive(Clone, Copy)]
pub(super) struct ValueHash {
    pub(super) hash: u64,
    /// Whether the hash covers a frozenset. A frozenset equals a set, which has no hash, so a proxy that leaves
    /// out its unhashable fields leaves these out too, or equal proxies would hash differently.
    covers_frozenset: bool,
}

impl ValueHash {
    /// A hash that covers no frozenset.
    pub(super) fn plain(hash: u64) -> Self {
        Self {
            hash,
            covers_frozenset: false,
        }
    }
}

/// Why a proxy cannot be hashed, small enough to cache one per proxy.
pub(super) enum HashFailure {
    /// The `TypeError` of an unhashable class or field value, shared by every proxy it stops.
    Unhashable(PyErr),
    /// An instance of `class` never set the hashed field at index `field`.
    /// The `AttributeError` is built per raise: its message names the class, whose name the sandbox chose.
    MissingField { class: Arc<ClassHeader>, field: usize },
}

impl HashFailure {
    /// The exception `hash()` raises.
    pub(super) fn to_err(&self, py: Python<'_>) -> PyErr {
        match self {
            Self::Unhashable(err) => err.clone_ref(py),
            Self::MissingField { class, field } => class.missing_hashed_field_error(*field),
        }
    }

    fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Self::Unhashable(err) => Self::Unhashable(err.clone_ref(py)),
            Self::MissingField { class, field } => Self::MissingField {
                class: Arc::clone(class),
                field: *field,
            },
        }
    }
}

/// `hash(proxy)`: hashes the proxies below it first, so the depth of the value costs no native stack.
pub(super) fn hash_proxy(proxy: &Bound<'_, PyMontyClassProxy>) -> PyResult<u64> {
    let py = proxy.py();
    let this = proxy.get();
    let outcome = if let Some(outcome) = this.known_hash(py) {
        outcome
    } else {
        HashWalk::run(proxy.as_any())?;
        this.known_hash(py).ok_or_else(unhashed_error)?
    };
    match outcome {
        Ok(hashed) => Ok(hashed.hash),
        Err(failure) => Err(failure.to_err(py)),
    }
}

/// Hashes every proxy that `hash(value)` would reach through tuples, so that CPython's own hash of `value` finds
/// each of them cached. Fails only where hashing could not finish, not where a proxy is unhashable.
pub(super) fn hash_reachable_proxies(value: &Bound<'_, PyAny>) -> PyResult<()> {
    if !nests(value) {
        return Ok(());
    }
    let mut pending = vec![value.clone()];
    // tuples that hold tuples: a shared one is searched once
    let mut searched: HashSet<usize> = HashSet::new();
    while let Some(value) = pending.pop() {
        if let Ok(proxy) = value.cast::<PyMontyClassProxy>() {
            if proxy.get().known_hash(value.py()).is_none() {
                HashWalk::run(&value)?;
            }
        } else if let Ok(tuple) = value.cast::<PyTuple>() {
            let holds_tuples = tuple.iter().any(|item| item.is_instance_of::<PyTuple>());
            if !holds_tuples || searched.insert(address(&value)) {
                pending.extend(tuple.iter().filter(nests));
            }
        }
    }
    Ok(())
}

/// One step of the leaf-first walk.
enum Step<'py> {
    /// Schedule a value's proxies and tuples, then the value itself.
    Enter(Bound<'py, PyAny>),
    /// Hash a tuple whose items are all hashed.
    Tuple(Bound<'py, PyTuple>),
    /// Hash and cache a proxy from its hashed field values, which are all hashed.
    Proxy(Bound<'py, PyMontyClassProxy>, Vec<Bound<'py, PyAny>>),
}

/// The walk that hashes one value's proxies leaf first.
struct HashWalk<'py> {
    py: Python<'py>,
    stack: Vec<Step<'py>>,
    /// The outcome of each tuple hashed, by address.
    /// Tuples have no hash cache before CPython 3.14, so the walk keeps its own: a shared tuple is hashed once.
    tuples: HashMap<usize, HashOutcome>,
}

impl<'py> HashWalk<'py> {
    /// Hashes and caches every field-hashed proxy under `root`, `root` included.
    fn run(root: &Bound<'py, PyAny>) -> PyResult<()> {
        let mut walk = Self {
            py: root.py(),
            stack: vec![Step::Enter(root.clone())],
            tuples: HashMap::new(),
        };
        while let Some(step) = walk.stack.pop() {
            match step {
                Step::Enter(value) => walk.enter(value)?,
                Step::Tuple(tuple) => {
                    let outcome = walk.combine(tuple.iter(), false)?;
                    walk.tuples.insert(address(&tuple), outcome);
                }
                Step::Proxy(proxy, values) => {
                    let this = proxy.get();
                    let outcome = walk.combine(values.into_iter(), this.skips_unhashable_fields())?;
                    this.cache_hash(outcome);
                }
            }
        }
        Ok(())
    }

    /// Schedules `value` after the proxies and tuples it holds. A value already hashed, or one that hashes
    /// without them, schedules nothing.
    fn enter(&mut self, value: Bound<'py, PyAny>) -> PyResult<()> {
        match value.cast_into::<PyMontyClassProxy>() {
            Ok(proxy) => {
                let this = proxy.get();
                if this.known_hash(self.py).is_none() {
                    match this.hashed_values(self.py)? {
                        Ok(values) => {
                            let nested: Vec<_> = values.iter().filter(|value| nests(value)).cloned().collect();
                            self.stack.push(Step::Proxy(proxy.clone(), values));
                            self.stack.extend(nested.into_iter().map(Step::Enter));
                        }
                        Err(failure) => this.cache_hash(Err(failure)),
                    }
                }
            }
            Err(not_proxy) => {
                if let Ok(tuple) = not_proxy.into_inner().cast_into::<PyTuple>()
                    && !self.tuples.contains_key(&address(&tuple))
                {
                    self.stack.push(Step::Tuple(tuple.clone()));
                    self.stack.extend(tuple.iter().filter(nests).map(Step::Enter));
                }
            }
        }
        Ok(())
    }

    /// Combines the hashes of `values` in order. The first one without a hash decides the outcome, unless
    /// `skip_unhashable` leaves out the values that raise `TypeError`, and with them those a frozenset is part of.
    fn combine(
        &self,
        values: impl ExactSizeIterator<Item = Bound<'py, PyAny>>,
        skip_unhashable: bool,
    ) -> PyResult<HashOutcome> {
        let mut hasher = DefaultHasher::new();
        values.len().hash(&mut hasher);
        let mut covers_frozenset = false;
        for value in values {
            match self.outcome(&value)? {
                Ok(hashed) if skip_unhashable && hashed.covers_frozenset => {}
                Ok(hashed) => {
                    hashed.hash.hash(&mut hasher);
                    covers_frozenset |= hashed.covers_frozenset;
                }
                Err(HashFailure::Unhashable(_)) if skip_unhashable => {}
                Err(failure) => return Ok(Err(failure)),
            }
        }
        Ok(Ok(ValueHash {
            hash: hasher.finish(),
            covers_frozenset,
        }))
    }

    /// The outcome for one value: a proxy's or tuple's from this walk, anything else's from `hash()`.
    fn outcome(&self, value: &Bound<'py, PyAny>) -> PyResult<HashOutcome> {
        let py = self.py;
        if let Ok(proxy) = value.cast::<PyMontyClassProxy>() {
            copy_outcome(py, proxy.get().known_hash(py))
        } else if value.is_instance_of::<PyTuple>() {
            copy_outcome(py, self.tuples.get(&address(value)))
        } else {
            match value.hash() {
                Ok(hash) => Ok(Ok(ValueHash {
                    hash: hash.cast_unsigned() as u64,
                    covers_frozenset: value.is_instance_of::<PyFrozenSet>(),
                })),
                Err(err) if err.is_instance_of::<PyTypeError>(py) => Ok(Err(HashFailure::Unhashable(err))),
                Err(err) => Err(err),
            }
        }
    }
}

/// A copy of the outcome of a value hashed earlier in the walk.
fn copy_outcome(py: Python<'_>, known: Option<&HashOutcome>) -> PyResult<HashOutcome> {
    match known {
        Some(Ok(hashed)) => Ok(Ok(*hashed)),
        Some(Err(failure)) => Ok(Err(failure.clone_ref(py))),
        None => Err(unhashed_error()),
    }
}

/// Whether hashing `value` reaches further values: only tuples (namedtuples included) and proxies do.
/// A frozenset hashed its items when it was built.
fn nests(value: &Bound<'_, PyAny>) -> bool {
    value.is_instance_of::<PyTuple>() || value.is_instance_of::<PyMontyClassProxy>()
}

/// The object's address, its identity while the walk's root keeps it alive.
fn address<T>(value: &Bound<'_, T>) -> usize {
    value.as_ptr() as usize
}

/// A proxy or tuple was not hashed before its holder, which the leaf-first order rules out.
fn unhashed_error() -> PyErr {
    PyRuntimeError::new_err("a value was hashed before the values it holds")
}
