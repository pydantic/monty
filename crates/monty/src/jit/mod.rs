//! EXPERIMENTAL optimistic native compiler for hot int/float loops (`jit` feature).
//!
//! The bytecode compiler puts a `TryNative` instruction at every loop header. Once a loop is hot,
//! [`translate::compile`] turns the bytecode reachable from that header into one native function
//! over unboxed `i64` / `f64` / `bool` values, specialised to the types the loop's variables held
//! when it was compiled. The VM then enters that function from `TryNative` whenever the live
//! values still have those types, and otherwise just runs the bytecode.
//!
//! Native code never touches the heap or the VM. It reads and writes one scratch array, and
//! returns the bytecode offset the interpreter must resume at. Anything it cannot do exactly as
//! the interpreter would (an int leaving the `i64` range, division by zero, an opcode it does not
//! translate, an unexpected type) is a *side exit* to the last instruction boundary where the
//! operand stack was empty. The code in between is pure, so the interpreter can simply run it again
//! and produce the long int or raise the exception itself.

mod translate;

use std::{
    env, fmt,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
};

pub(crate) use translate::{CompiledLoop, Observed, compile};

/// Unboxed value types native code works with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ty {
    Int,
    Float,
    Bool,
}

/// A variable a loop reads or writes: a slot of the current frame or of the module globals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotRef {
    Local(u16),
    Global(u16),
}

/// Back-edges native code may take before returning so the interpreter can check its limits.
pub(crate) const FUEL: i64 = 50_000;

/// `Region::hits` value of a loop the compiler has given up on.
const DISABLED: u32 = u32::MAX;
/// Specialisations tried per loop before giving up on it.
const MAX_VERSIONS: u8 = 3;
/// Entry type mismatches after which a loop is recompiled for the types it now sees.
const MAX_GUARD_FAILURES: u32 = 8;
/// Consecutive entries that left before completing one iteration, after which a loop is disabled.
const MAX_UNPRODUCTIVE: u32 = 32;

/// `TryNative` executions before a loop is compiled; `MONTY_JIT_THRESHOLD` overrides it for experiments.
fn hot_threshold() -> u32 {
    static THRESHOLD: OnceLock<u32> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        env::var("MONTY_JIT_THRESHOLD")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1000)
    })
}

/// Whether `MONTY_JIT_DEBUG` asks for compile decisions on stderr.
pub(crate) fn debug_enabled() -> bool {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| env::var_os("MONTY_JIT_DEBUG").is_some())
}

/// Native-compiler state for every loop of one `Code`, indexed by `TryNative`'s operand.
#[derive(Default)]
pub(crate) struct Regions(Box<[Region]>);

impl Regions {
    pub(crate) fn new(count: u16) -> Self {
        Self((0..count).map(|_| Region::default()).collect())
    }

    /// Number of loops, which a copy of the `Code` needs fresh state for.
    pub(crate) fn len(&self) -> u16 {
        u16::try_from(self.0.len()).expect("region count came from a u16")
    }

    pub(crate) fn get(&self, index: u16) -> Option<&Region> {
        self.0.get(usize::from(index))
    }
}

impl fmt::Debug for Regions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Regions({})", self.0.len())
    }
}

/// One loop's hotness counter and compiled code.
///
/// `Code` is shared between runner clones, hence the atomics and the lock.
#[derive(Default)]
pub(crate) struct Region {
    /// `TryNative` executions so far, saturating at the threshold; [`DISABLED`] once given up.
    hits: AtomicU32,
    /// Consecutive native entries that completed no iteration.
    unproductive: AtomicU32,
    /// Entries refused because a live value had the wrong type, for the current version.
    guard_failures: AtomicU32,
    state: Mutex<RegionState>,
}

#[derive(Default)]
struct RegionState {
    compiled: Option<Arc<CompiledLoop>>,
    /// Specialisations compiled so far.
    versions: u8,
}

impl Region {
    /// Counts one execution of the loop header and reports whether the loop is hot.
    #[inline]
    pub(crate) fn is_hot(&self) -> bool {
        let hits = self.hits.load(Ordering::Relaxed);
        if hits == DISABLED {
            false
        } else if hits < hot_threshold() {
            self.hits.store(hits + 1, Ordering::Relaxed);
            false
        } else {
            true
        }
    }

    /// Returns the loop's native code, calling `compile` if there is none yet.
    ///
    /// A failed compile, or one past the version limit, disables the loop for good.
    pub(crate) fn compiled(&self, compile: impl FnOnce() -> Option<CompiledLoop>) -> Option<Arc<CompiledLoop>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.compiled.is_none() {
            let compiled = if state.versions < MAX_VERSIONS { compile() } else { None };
            match compiled {
                Some(compiled) => {
                    state.versions += 1;
                    state.compiled = Some(Arc::new(compiled));
                }
                None => self.hits.store(DISABLED, Ordering::Relaxed),
            }
        }
        state.compiled.clone()
    }

    /// Records an entry refused by a type guard; enough of them discard this specialisation.
    pub(crate) fn guard_failed(&self) {
        if self.guard_failures.fetch_add(1, Ordering::Relaxed) >= MAX_GUARD_FAILURES {
            self.discard();
        }
    }

    /// Records how many iterations a native entry completed.
    ///
    /// A loop that keeps leaving at once has something native code cannot run on its hot path
    /// and costs more than it saves, so it goes back to bytecode for good. (A change of type
    /// shows up as guard failures instead, which recompile.)
    pub(crate) fn exited(&self, back_edges: i64) {
        if back_edges > 0 {
            self.unproductive.store(0, Ordering::Relaxed);
        } else if self.unproductive.fetch_add(1, Ordering::Relaxed) >= MAX_UNPRODUCTIVE {
            self.hits.store(DISABLED, Ordering::Relaxed);
            self.discard();
        }
    }

    /// Drops the current specialisation so the next hot entry compiles for the types it sees.
    fn discard(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).compiled = None;
        self.guard_failures.store(0, Ordering::Relaxed);
        self.unproductive.store(0, Ordering::Relaxed);
    }
}
