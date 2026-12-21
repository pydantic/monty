//! EXPERIMENTAL optimistic native compiler for hot loops and functions (`jit` feature).
//!
//! The bytecode compiler puts a `TryNative` instruction at every loop header, and the call path
//! checks every function entry. Once one is hot, [`translate::compile`] turns the bytecode reachable from
//! it into native code over unboxed `i64` / `f64` / `bool` / `None` values, specialised to the
//! types its variables held when it was compiled. The VM enters that code from `TryNative`
//! whenever the live values still pass its guards, and otherwise runs the bytecode.
//!
//! Generated code writes only one scratch array and calls other compiled Python functions
//! directly. It reads list, tuple and dict items through helpers; in a loop region, helpers in
//! the VM also append to lists and store dict entries. Anything it cannot do
//! exactly as the interpreter would (an int leaving the `i64` range, division by zero, an opcode
//! it does not translate, an unexpected type) is an *exit*: it returns to the VM, which pushes
//! the operand-stack values native code held and resumes at that instruction's bytecode.
//! `range` objects, their iterators and tuples exist only as registers until an exit builds them.
//!
//! ASCII strings are read in place: native code holds the address and length of bytes the
//! interpreter keeps alive for the call, so `len`, indexing, iteration, `ord`, comparison,
//! `in`, `strip`, `startswith`, `endswith` and `int()` need no allocation. `+`, `lower` and
//! `split` build their results in an arena that lasts for one native call and holds at most
//! 1 MiB, which the resource tracker does not count. An exit returns the original object for
//! a whole string that came from a variable or container, and copies any other string into a
//! new `str`. Other strings fail the entry guard and run in the interpreter.

mod translate;

use std::{
    env, fmt,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
};

pub(crate) use translate::{
    Action, Arena, Builtin, Compiled, Helpers, Iterating, Kind, Lent, Materialize, Observed, Query, Request, SITE_DONE,
    SITE_EXHAUSTED, SITE_LEFT, SITE_REFUSED, Site, SlotInfo, SlotKind, borrowed_bytes, compile, loop_can_run_natively,
    type_tag, worth_compiling,
};

use crate::intern::FunctionId;

/// Unboxed value types native code works with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Ty {
    Int,
    Float,
    Bool,
    None,
    /// An ASCII string as the address and length of its bytes, borrowed from the interpreter.
    /// Only variables and operand-stack entries have this type; it takes two words.
    Str,
    /// A list of ASCII strings native code built: the address and count of its
    /// `(address, length)` pairs, which live in the call's `Arena`. Two words, like `Str`.
    Strs,
}

/// A variable a loop reads or writes: a slot of the current frame or of the module globals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SlotRef {
    Local(u16),
    Global(u16),
    /// A constant of the frame's code, or of the given function's when native code called it.
    Const(Option<FunctionId>, u16),
}

/// Back-edges native code may take before returning so the interpreter can check its limits.
pub(crate) const FUEL: i64 = 50_000;
/// Calls and back-edges a natively called function may take between time-limit polls.
pub(crate) const POLL_INTERVAL: i64 = 20_000;
/// Deepest chain of native calls, whatever the recursion limit, to bound native stack use.
pub(crate) const MAX_NATIVE_DEPTH: usize = 2000;

/// `Region::hits` value of a loop the compiler has given up on.
const DISABLED: u32 = u32::MAX;

/// The execution count at which a region's bytecode is checked for anything worth compiling.
/// Code that runs only once is never checked; a loop that cannot run natively stops counting.
const PROBE_AT: u32 = 1;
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

/// Native-compiler state for every loop of one `Code`, indexed by `TryNative`'s operand,
/// followed by one entry for calls of the code as a function.
///
/// Copies of a `Code` share it, so a clone of a program keeps what was compiled.
#[derive(Default, Clone)]
pub(crate) struct Regions(Arc<[Region]>);

impl Regions {
    pub(crate) fn new(count: u16) -> Self {
        Self((0..=count).map(|_| Region::default()).collect())
    }

    /// State for entering the code natively when it is called as a function.
    pub(crate) fn entry(&self) -> Option<&Region> {
        self.0.last()
    }

    pub(crate) fn get(&self, index: u16) -> Option<&Region> {
        // The last entry is the function entry's, which no `TryNative` operand names.
        self.0.split_last()?.1.get(usize::from(index))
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
    compiled: Option<Arc<Compiled>>,
    /// Specialisations compiled so far.
    versions: u8,
}

impl Region {
    /// Counts one execution of the loop header or function entry and reports whether the VM
    /// should call `run_native`: once early, to probe the bytecode, then every time once hot.
    #[inline]
    pub(crate) fn is_hot(&self) -> bool {
        let hits = self.hits.load(Ordering::Relaxed);
        if hits == DISABLED {
            false
        } else if hits < hot_threshold() {
            self.hits.store(hits + 1, Ordering::Relaxed);
            hits == PROBE_AT
        } else {
            true
        }
    }

    /// Whether the region is still counting executions, so the VM was called to probe it.
    pub(crate) fn probing(&self) -> bool {
        self.hits.load(Ordering::Relaxed) < hot_threshold()
    }

    /// Stops the VM from counting or entering this region again.
    pub(crate) fn disable(&self) {
        self.hits.store(DISABLED, Ordering::Relaxed);
    }

    /// Returns the loop's native code, calling `compile` if there is none yet.
    ///
    /// A failed compile, or one past the version limit, disables the loop for good.
    pub(crate) fn compiled(&self, compile: impl FnOnce() -> Option<Compiled>) -> Option<Arc<Compiled>> {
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

    /// Records whether a native entry did useful work: completed a loop iteration, or ran a
    /// function to its return.
    ///
    /// A region that keeps leaving at once has something native code cannot run on its hot path
    /// and costs more than it saves, so it goes back to bytecode for good. (A change of type
    /// shows up as guard failures instead, which recompile.)
    pub(crate) fn exited(&self, productive: bool) {
        if productive {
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
