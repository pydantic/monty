//! EXPERIMENTAL optimistic native compiler for hot loops and functions (`jit` feature).
//!
//! The VM counts every backward `Jump`, which closes a loop, and every function entry in a side
//! table of the `Code` ([`Regions`]); the bytecode itself has no trace of the compiler. Once a
//! loop header or function entry is hot, [`translate::compile`] turns the bytecode reachable from
//! it into native code over unboxed `i64` / `f64` / `bool` / `None` values, specialised to the
//! types its variables held when it was compiled. The VM enters that code from the jump or the
//! call whenever the live values still pass its guards, and otherwise runs the bytecode.
//!
//! Native code never suspends and is never dumped. A dump records which regions were hot or
//! given up on, so a restored session compiles the hot ones again at their next execution.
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
    cell::Cell,
    env, fmt,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
pub(crate) use translate::{
    Action, Arena, Builtin, Compiled, Helpers, Intrinsic, Iterating, Kind, Lent, Materialize, Observed, Query, Request,
    SITE_DONE, SITE_EXHAUSTED, SITE_LEFT, SITE_REFUSED, Site, SlotInfo, SlotKind, borrowed_bytes, compile, type_tag,
    worth_compiling,
};

use crate::{bytecode::Opcode, intern::FunctionId};

thread_local! {
    static NATIVE_RUNS: Cell<u64> = const { Cell::new(0) };
}

/// Calls of native code this thread has made, for tests: nothing else a host sees tells
/// native execution from the interpreter's.
#[doc(hidden)]
#[must_use]
pub fn native_runs() -> u64 {
    NATIVE_RUNS.get()
}

pub(crate) fn count_native_run() {
    NATIVE_RUNS.set(NATIVE_RUNS.get() + 1);
}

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

/// Executions before a loop or function is compiled; `MONTY_JIT_THRESHOLD` overrides it for experiments.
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

/// Native-compiler state of one `Code`: its function entry and its loops.
///
/// A loop is found by the offset its closing backward `Jump` targets, so the bytecode is the
/// same with or without the `jit` feature. The table is built from the bytecode on first use;
/// copies of a `Code` share it, so a clone of a program keeps what was compiled.
#[derive(Default)]
pub(crate) struct Regions {
    table: OnceLock<Arc<Table>>,
    /// Marks read from a dump, applied when the table is built.
    restored: Marks,
}

impl Regions {
    /// State for entering the code natively when it is called as a function.
    #[inline]
    pub(crate) fn entry(&self, bytecode: &[u8]) -> &Region {
        &self.table(bytecode).entry
    }

    /// State of the loop whose first instruction is at `header`.
    #[inline]
    pub(crate) fn loop_at(&self, bytecode: &[u8], header: usize) -> Option<&Region> {
        let table = self.table(bytecode);
        let index = table.headers.binary_search(&u32::try_from(header).ok()?).ok()?;
        table.loops.get(index)
    }

    /// A copy for a clone of the code, sharing the regions.
    pub(crate) fn share(&self, bytecode: &[u8]) -> Self {
        Self {
            table: OnceLock::from(Arc::clone(self.shared(bytecode))),
            restored: Marks::default(),
        }
    }

    /// Whether a dump has nothing to record: no region is hot or disabled.
    pub(crate) fn is_cold(&self) -> bool {
        let marks = self.marks();
        marks.hot.is_empty() && marks.disabled.is_empty()
    }

    #[inline]
    fn table(&self, bytecode: &[u8]) -> &Table {
        self.shared(bytecode)
    }

    #[inline]
    fn shared(&self, bytecode: &[u8]) -> &Arc<Table> {
        self.table
            .get_or_init(|| Arc::new(Table::discover(bytecode, &self.restored)))
    }

    /// The regions a dump should record: the table's if it is built, else those restored.
    fn marks(&self) -> Marks {
        match self.table.get() {
            Some(table) => table.marks(),
            None => self.restored.clone(),
        }
    }
}

impl fmt::Debug for Regions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.table.get() {
            Some(table) => write!(f, "Regions({} loops)", table.headers.len()),
            None => f.write_str("Regions(unbuilt)"),
        }
    }
}

impl Serialize for Regions {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.marks().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Regions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            table: OnceLock::new(),
            restored: Marks::deserialize(deserializer)?,
        })
    }
}

/// The regions of one `Code`, with the loop headers sorted for lookup by offset.
struct Table {
    entry: Region,
    headers: Box<[u32]>,
    /// One region per entry of `headers`.
    loops: Box<[Region]>,
}

impl Table {
    /// Finds every loop header of `bytecode`, the target of a backward `Jump`, and marks the
    /// regions a dump recorded.
    fn discover(bytecode: &[u8], marks: &Marks) -> Self {
        let mut headers = Vec::new();
        let mut ip = 0;
        while let Some(len) = Opcode::instruction_len(bytecode, ip) {
            if bytecode[ip] == Opcode::Jump as u8
                && let Some(&[low, high]) = bytecode.get(ip + 1..ip + 3)
                && let offset = i16::from_le_bytes([low, high])
                && offset < 0
                && let Some(target) = (ip + 3).checked_add_signed(offset.into())
                && let Ok(target) = u32::try_from(target)
            {
                headers.push(target);
            }
            ip += len;
        }
        headers.sort_unstable();
        headers.dedup();
        let table = Self {
            entry: Region::default(),
            loops: headers.iter().map(|_| Region::default()).collect(),
            headers: headers.into(),
        };
        for (keys, hits) in [(&marks.hot, hot_threshold()), (&marks.disabled, DISABLED)] {
            for key in keys {
                if let Some(region) = table.region(*key) {
                    region.hits.store(hits, Ordering::Relaxed);
                }
            }
        }
        table
    }

    /// The region a dump names by `key`: a loop header, or [`ENTRY_MARK`].
    fn region(&self, key: u32) -> Option<&Region> {
        if key == ENTRY_MARK {
            Some(&self.entry)
        } else {
            self.loops.get(self.headers.binary_search(&key).ok()?)
        }
    }

    fn marks(&self) -> Marks {
        let mut marks = Marks::default();
        let keys = self.headers.iter().copied().chain([ENTRY_MARK]);
        for (key, region) in keys.zip(self.loops.iter().chain([&self.entry])) {
            let hits = region.hits.load(Ordering::Relaxed);
            if hits == DISABLED {
                marks.disabled.push(key);
            } else if hits >= hot_threshold() {
                marks.hot.push(key);
            }
        }
        marks
    }
}

/// Key of the function entry in [`Marks`]; a loop header is a smaller bytecode offset.
const ENTRY_MARK: u32 = u32::MAX;

/// What a dump keeps of a code's regions, each named by its loop header or [`ENTRY_MARK`].
///
/// A restored session compiles a hot region at its next execution and never tries a disabled
/// one again. Keys that name no region of the bytecode are ignored.
#[derive(Default, Clone, Serialize, Deserialize)]
struct Marks {
    #[serde(rename = "H", default, skip_serializing_if = "Vec::is_empty")]
    hot: Vec<u32>,
    #[serde(rename = "D", default, skip_serializing_if = "Vec::is_empty")]
    disabled: Vec<u32>,
}

/// One loop's hotness counter and compiled code.
///
/// `Code` is shared between runner clones, hence the atomics and the lock.
#[derive(Default)]
pub(crate) struct Region {
    /// Executions so far, saturating at the threshold; [`DISABLED`] once given up.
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
