//! Translates bytecode into Cranelift functions.
//!
//! A [`Unit`] is one compile: the function the VM calls plus every Python function that code
//! calls natively, all in one `JITModule`. Two kinds of function are translated:
//!
//! - A *region* ([`Mode::Region`]) is entered at a loop's first instruction. It keeps the frame's
//!   variables in registers and can leave at any instruction: an [`Exit`] records the bytecode
//!   offset to resume at and the operand-stack values the VM must push first.
//! - A *direct* function ([`Mode::Direct`]) is a whole Python function with unboxed arguments,
//!   called from other native code. It has no exits. Anything it cannot do returns a "bail"
//!   status, every native caller passes that on, and the outermost region exits *before* the
//!   call. That is sound because direct functions write nothing but their own locals: an
//!   instruction that would change a list or dict rejects the whole direct function.
//!
//! The function the VM calls has the signature `extern "C" fn(scratch: *mut i64) -> i64`.
//! Generated code itself loads and stores only in `scratch` (see [`Compiled`] for the layout);
//! every other read or write is made by a helper it calls: the functions in this module, which
//! read strings and fill the call's [`Arena`], and the VM's [`Helpers`], which read and change
//! lists and dicts. The result is an index into [`Compiled::exits`].

#![expect(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env, mem, ptr,
    rc::Rc,
    slice, str,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use cranelift_codegen::{
    Context,
    ir::{
        AbiParam, Block, InstBuilder, InstructionData, MemFlagsData, Opcode as IrOpcode, Signature, Type, UserFuncName,
        Value as Ssa, ValueDef,
        condcodes::{FloatCC, IntCC},
        types::{F64, I8, I64},
    },
    isa::OwnedTargetIsa,
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, default_libcall_names};
use monty_types::{BuiltinsFunctions, ResourceTracker};

use super::{POLL_INTERVAL, SlotRef, Ty};
use crate::{
    bytecode::{Code, FORMAT_VALUE_HAS_SPEC, Opcode},
    function::ExactPositionalCall,
    heap::HeapId,
    intern::{FunctionId, Interns, StaticStrings, StringId},
    types::{
        Dict, Type as PyType,
        str::{
            InlineStr,
            native::{split, strip},
        },
        r#type::native_int_from_str,
    },
    value::{Value, float_pow},
};

/// Reachable instructions one function may hold before the compiler gives up on it.
const MAX_INSTRUCTIONS: usize = 4000;
/// Largest magnitude an int may have for `float(int)` to be exact.
const EXACT_FLOAT_INT: i64 = 1 << 53;
/// Python functions one unit may compile, bounding compile time on deep call graphs.
const MAX_DIRECT_FUNCTIONS: usize = 16;
/// Compile attempts per unit while guessing the return types of recursive functions.
const MAX_ATTEMPTS: usize = 12;

/// Why something was not compiled; only reported under `MONTY_JIT_DEBUG`.
type Reject = &'static str;

/// A recursive call guessed a return type the function turned out not to have: compile again.
const RETRY: Reject = "retry with a different return type";

/// What the VM is asked about a variable when a unit is compiled.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Query {
    /// The value in a slot.
    Slot(SlotRef),
    /// What a `LoadGlobalCallable` of this global slot and name would push.
    Callable { slot: u16, name: StringId },
    /// The first item of the first item of the list or tuple in a slot.
    Nested(SlotRef),
    /// Attribute `name` of the module in a slot, if native code can call it; `pure` asks
    /// only for functions with no effect, which may be called twice.
    ModuleFn { slot: SlotRef, name: StringId, pure: bool },
}

/// A builtin native code has its own code for, besides `range`, `len` and `ord`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Builtin {
    Int,
    Float,
    Abs,
    Min,
    Max,
}

/// What a variable held when its unit was compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Observed {
    Typed(Ty),
    /// A plain `def` function.
    Function(FunctionId),
    /// An unbound global whose name is the builtin `range`.
    BuiltinRange,
    /// An unbound global whose name is the builtin `len`.
    BuiltinLen,
    /// An unbound global whose name is the builtin `ord`.
    BuiltinOrd,
    /// An unbound global whose name is this builtin.
    Builtin(Builtin),
    /// A module function native code calls through [`Helpers::module_call`], with its result type.
    ModuleFn(Ty, Option<(Intrinsic, i64)>),
    /// A tuple, with the type of its first item if native code can hold that.
    Sequence(Option<Ty>),
    /// A list, likewise.
    List(Option<Ty>),
    /// A dict, with the type of its first value if native code can hold that.
    Dict(Option<Ty>),
    /// Any other assigned value, which native code only holds as an object.
    Object,
    /// Unassigned.
    Other,
}

/// What a compiled unit requires of a slot at entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotKind {
    /// Not known yet: the region has not stored it.
    Pending,
    Typed(Ty),
    /// A global that must still hold a function with this ID and
    /// [fingerprint](crate::function::Function::jit_fingerprint), which native code calls directly.
    Function(FunctionId, u64),
    /// A global that must still be unbound, so its name means the builtin.
    Unbound,
    /// Must hold a list or tuple. Its scratch words are the address and count of its items,
    /// which native code reads through [`seq_item`]. A region may append to a list, after
    /// which the VM rewrites both words.
    Sequence,
    /// Must hold a dict. Its scratch words are the address of the `Dict` and its length. Native
    /// code reads it through helpers, and a region may store entries the same way.
    Dict,
    /// Holds any assigned value, which stays in the frame: native code reads and writes it
    /// through the VM's [`Site`] helper.
    Obj,
}

/// A module function native code emits itself, with no call into the VM except for a draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intrinsic {
    Sqrt,
    Fabs,
    Floor,
    Ceil,
    Trunc,
    /// `random.random()`: one call to [`Helpers::random_next`].
    Random,
}

/// The iterator on top of the operand stack when a `for` loop is entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Iterating {
    /// Nothing native code can advance.
    Other,
    Range,
    /// A list or tuple iterator, with the type of its next item if native code can hold that.
    Sequence(Option<Ty>),
    /// An iterator over an ASCII string.
    Str,
    /// A list or tuple iterator whose next item is a list or tuple of two values of these
    /// types, as `zip` and `enumerate` build; native code reads both items when the loop
    /// unpacks them.
    Pairs(Ty, Ty),
    /// A `zip` of two list or tuple iterators, or an `enumerate` of one, whose next pair has
    /// these types. Native code reads the sources through the [`Compiled::LAZY`] words; no
    /// tuple is built when the loop unpacks the pair.
    Lazy(Ty, Ty),
    /// An `enumerate` of a list or tuple iterator whose next item has this type, with an
    /// `int` count; read as [`Self::Lazy`] is.
    Counted(Ty),
}

/// A variable of a compiled unit and how the VM moves it in and out of `scratch`.
#[derive(Debug, Clone, Copy)]
#[expect(clippy::struct_excessive_bools, reason = "independent facts about one slot")]
pub(crate) struct SlotInfo {
    pub slot: SlotRef,
    pub kind: SlotKind,
    /// The VM checks the slot against `kind` at entry, and copies a typed value in.
    pub live_in: bool,
    /// Written by the region: the VM copies it back at exit, if its flag says it was assigned.
    pub stored: bool,
    /// Read from `scratch` by direct functions, so the region must not keep it in a register.
    pinned: bool,
    /// For a sequence: the item type its subscripts are compiled for.
    elem: Option<Ty>,
    /// A sequence that must be a list, because native code calls a list method on it.
    pub list: bool,
    /// An object slot whose scratch word the VM keeps as the code of the bundled module it
    /// holds, or 0: native code checks it before an [`Intrinsic`].
    pub bundled: bool,
}

/// An operand-stack value the VM rebuilds when native code leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Materialize {
    /// One scratch word, except `None` which needs none.
    Value(Ty),
    /// `next`, `step`, `remaining`: a `range` iterator native code held in registers.
    RangeIter,
    /// `start`, `stop`, `step` of a `range` not yet iterated.
    Range,
    /// The items of a tuple native code never allocated.
    Tuple(Vec<Self>),
    /// A copy of a global: the function a call was about to use.
    Global(u16),
    /// The builtin `range` type.
    BuiltinRange,
    /// The builtin `len` function.
    BuiltinLen,
    /// The builtin `ord` function.
    BuiltinOrd,
    Builtin(Builtin),
    /// A copy of a variable: a list or tuple native code was reading.
    Slot(SlotRef),
    /// A [`type_tag`] word then a value word: the result of a function with several return types.
    Dynamic,
    /// The address and length of ASCII bytes the VM copies into a new string.
    Str,
    /// The target `PrepareCallAttr` pushes for this method of the value pushed just before.
    Method(StringId),
    /// The address and count of string pairs the VM copies into a new list of strings.
    Strs,
    /// As `Strs`, for the rest of a list being iterated: the VM pushes an iterator over it.
    StrsIter,
    /// A value a [`Site`] left on the interpreter's stack, in the same order as here.
    OnStack,
}

/// What the VM does for native code at a [`Site`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Runs the bytecode instruction at the site's offset on the operands. `layout` is set
    /// when the instruction may push a frame or address the stack by depth, so the stack
    /// below the operands must have the interpreter's layout. `mutates` is set when it can
    /// change a list or dict without running Python code.
    Step { layout: bool, mutates: bool },
    /// Advances the iterator on top of the stack as `ForIter` does.
    ForIter,
    /// The truth of the operand, in `TEMP`; with `keep` an operand on the stack stays there.
    Truth { keep: bool },
    /// Moves the operand to `TEMP` if it has the type of the one result, else refuses.
    Unbox,
    /// Stores the operand in this entry of the unit's slots.
    Store(usize),
    /// Puts the operand on the stack below this many values already there.
    Pin(usize),
    /// Discards the operand.
    Drop,
}

/// A place where native code calls the VM to work on values it cannot hold unboxed.
///
/// Native code writes the words of `operands` from [`Compiled::EXIT_STACK`], as for an exit,
/// and calls [`Helpers::site`]. The result says how the site ended, see the `SITE_*` constants.
#[derive(Debug, Clone)]
pub(crate) struct Site {
    /// Offset of the instruction being translated.
    pub ip: usize,
    pub action: Action,
    /// The operand-stack entries the action consumes, bottom first.
    pub operands: Vec<Materialize>,
    /// The entries below them, bottom first, without the region's own iterator.
    pub below: Vec<Materialize>,
    /// What the action leaves, bottom first. `None` stays on the interpreter's stack. A value
    /// of the given type goes to the two words of its index from [`Compiled::EXIT_STACK`];
    /// when one has another type they all stay on the stack and native code leaves.
    pub results: Vec<Option<Ty>>,
}

/// How many instructions of native work a region needs for each of its sites. Measured on
/// `pyperformance_nbody`: a site takes about as long as 3.6 interpreted instructions and
/// replaces one or two, while a native operation replaces two or three.
/// `MONTY_JIT_SITE_COST` overrides it; 0 compiles every loop, to test the sites.
fn site_cost() -> usize {
    static COST: OnceLock<usize> = OnceLock::new();
    *COST.get_or_init(|| {
        env::var("MONTY_JIT_SITE_COST")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(2)
    })
}

/// The site finished and native code carries on.
pub(crate) const SITE_DONE: i64 = 0;
/// Nothing changed and the interpreter must run the instruction.
pub(crate) const SITE_REFUSED: i64 = 2;
/// The VM recorded how to continue; native code leaves with the stack below the operands.
pub(crate) const SITE_LEFT: i64 = 3;
/// `ForIter` found its iterator exhausted and popped it.
pub(crate) const SITE_EXHAUSTED: i64 = 4;

/// Where native code leaves and what the VM must push before resuming there.
#[derive(Debug, Clone)]
pub(crate) struct Exit {
    pub resume: usize,
    /// Bottom first; the words are consecutive from [`Compiled::EXIT_STACK`].
    pub stack: Vec<Materialize>,
}

/// What native code is compiled for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A `for` or `while` loop.
    Loop,
    /// The start of this function's body.
    Function(FunctionId),
}

/// Everything a compile needs from the VM.
pub(crate) struct Request<'a> {
    pub code: &'a Code,
    /// Offset of the loop's first instruction, or 0 for a function.
    pub header: usize,
    pub kind: Kind,
    pub interns: &'a Interns,
    /// The iterator on top of the operand stack.
    pub iterator: Iterating,
    /// Operand-stack values of the frame at the header, as a local index: a comprehension
    /// loads its variables as locals at or above it.
    pub stack_top: usize,
    pub observe: &'a dyn Fn(Query) -> Observed,
    pub helpers: &'a Helpers,
}

/// Addresses of the VM's `extern "C"` helpers, each taking the scratch pointer first.
///
/// They are the only native calls that change the heap, and only regions make them: a direct
/// function must be able to bail having changed nothing.
pub(crate) struct Helpers {
    /// `(scratch, slot, tag, bits, len) -> status`: appends a value to the list in a slot.
    pub list_append: extern "C" fn(*mut i64, i64, i64, i64, i64) -> i64,
    /// `(scratch, items, len, index) -> tag`: [`seq_item`] for a sequence of strings; the
    /// address and length go to `TEMP` and `TEMP_LEN`.
    pub seq_str_item: extern "C" fn(*mut i64, *const Value, i64, i64) -> i64,
    /// `(scratch, slot, key tag, key bits, key len) -> tag`: looks an int or string key up in
    /// the dict in a slot. -1 leaves it to the interpreter, -2 is a missing key and -3 a
    /// value native code cannot hold.
    pub dict_lookup: extern "C" fn(*mut i64, i64, i64, i64, i64) -> i64,
    /// `(scratch, slot, key tag, bits, len, value tag, bits, len) -> status`: `dict[key] = value`.
    pub dict_store: extern "C" fn(*mut i64, i64, i64, i64, i64, i64, i64, i64) -> i64,
    /// `(scratch, site) -> SITE_*`: performs [`Compiled::sites`]`[site]`.
    pub site: extern "C" fn(*mut i64, i64) -> i64,
    /// `(scratch, items, len, index) -> tags`: reads the two items of the pair at `index` into
    /// `TEMP` and `TEMP_LEN`, returning 16 times the first [`type_tag`] plus the second, or -1.
    pub pair_item: extern "C" fn(*mut i64, *const Value, i64, i64) -> i64,
    /// `(scratch) -> status`: draws `random.random()` from the seeded module generator into
    /// `TEMP` as float bits; -1 with nothing drawn when it is not seeded.
    pub random_next: extern "C" fn(*mut i64) -> i64,
    /// `(scratch, slot, name, count, tag, bits, tag, bits) -> tag`: calls attribute `name` of
    /// the module in a slot with up to two unboxed arguments, leaving the result as
    /// `dict_lookup` does; -1 when nothing was called and the interpreter must make the call.
    pub module_call: extern "C" fn(*mut i64, i64, i64, i64, i64, i64, i64, i64) -> i64,
    /// `(scratch, slot, index, tag, bits) -> status`: `list[index] = value` for the list in a slot.
    pub list_store: extern "C" fn(*mut i64, i64, i64, i64, i64) -> i64,
    /// `(scratch, slot, outer, inner) -> tag`: reads `slot[outer][inner]` into `TEMP`, as
    /// `dict_lookup` does; -1 leaves it to the interpreter.
    pub nested_item: extern "C" fn(*mut i64, i64, i64, i64) -> i64,
    /// `(scratch, slot, outer, inner, tag, bits) -> status`: `slot[outer][inner] = value`.
    pub nested_store: extern "C" fn(*mut i64, i64, i64, i64, i64, i64) -> i64,
}

/// Most bytes one native call may hold in strings and string lists it built.
const ARENA_LIMIT: usize = 1 << 20;

/// The strings and string lists native code builds during one [`Compiled::run`].
///
/// Native code holds their addresses, so a block never moves or is freed before the arena is
/// dropped, which the VM does after copying what the exit kept. Once [`ARENA_LIMIT`] is
/// reached allocation fails and native code leaves, which bounds this untracked memory.
#[derive(Default)]
pub(crate) struct Arena {
    blocks: Vec<Box<[u64]>>,
    bytes: usize,
    /// Whole strings lent to native code, so one that leaves again is the same object.
    lent: Vec<((i64, i64), Lent)>,
    /// `lent[..indexed]` by address and length, built when the first string leaves.
    index: HashMap<(i64, i64), Lent>,
    indexed: usize,
    /// Values a helper replaced, kept alive because native code may hold their bytes.
    replaced: Vec<Value>,
    /// Whether the VM keeps each heap string it lends alive, see [`Self::new`].
    pins: bool,
    /// Set once native code has returned, see [`Self::remember_copies`].
    remembers: bool,
}

impl Arena {
    /// Records that the bytes at `address` are the whole of `string`; `false` when full.
    pub(crate) fn lend(&mut self, address: i64, len: i64, string: Lent) -> bool {
        let total = self.bytes + size_of::<((i64, i64), Lent)>();
        let room = total <= ARENA_LIMIT;
        if room {
            self.bytes = total;
            self.lent.push(((address, len), string));
        }
        room
    }

    /// The string whose whole contents are these bytes, if native code was lent it.
    pub(crate) fn lent(&mut self, address: i64, len: i64) -> Option<Lent> {
        self.index.extend(self.lent[self.indexed..].iter().copied());
        self.indexed = self.lent.len();
        self.index.get(&(address, len)).copied()
    }

    /// Has the VM record each string it copies out from now on, so that the same bytes leaving
    /// twice are one object. Only for after native code has returned: a record owns no reference.
    pub(crate) fn remember_copies(&mut self) {
        self.remembers = true;
    }

    pub(crate) fn remembers(&self) -> bool {
        self.remembers
    }

    /// Keeps a value a helper took out of a container alive until the VM drops it.
    pub(crate) fn keep(&mut self, value: Value) {
        self.bytes += size_of::<Value>();
        self.replaced.push(value);
    }

    /// An arena for one native call. With `pins`, the VM keeps every heap string it lends
    /// alive until the call ends, for units whose sites can free them.
    pub(crate) fn new(pins: bool) -> Self {
        Self {
            pins,
            ..Self::default()
        }
    }

    pub(crate) fn pins(&self) -> bool {
        self.pins
    }

    /// Whether the arena may still [`Self::keep`] a value by choice.
    pub(crate) fn has_room(&self) -> bool {
        self.bytes < ARENA_LIMIT
    }

    /// The values [`Self::keep`] holds, for the VM to drop once native code has returned.
    pub(crate) fn take_replaced(&mut self) -> Vec<Value> {
        mem::take(&mut self.replaced)
    }

    /// Zeroed storage for `len` bytes, aligned for `i64`; `None` when the arena is full.
    pub(crate) fn alloc(&mut self, len: usize) -> Option<&mut [u8]> {
        let total = self.bytes.checked_add(len).filter(|total| *total <= ARENA_LIMIT)?;
        let mut block = vec![0u64; len.div_ceil(8).max(1)].into_boxed_slice();
        let start = block.as_mut_ptr().cast::<u8>();
        self.blocks.push(block);
        self.bytes = total;
        // SAFETY: the block holds at least `len` bytes and its storage does not move when the
        // box does; the borrow of `self` keeps it from being freed.
        Some(unsafe { slice::from_raw_parts_mut(start, len) })
    }

    /// Copies `parts` end to end into new storage and returns its address, or 0 when full.
    fn copy(&mut self, parts: &[&[u8]]) -> i64 {
        let len = parts.iter().map(|part| part.len()).sum();
        match self.alloc(len) {
            Some(block) => {
                let mut at = 0;
                for part in parts {
                    block[at..at + part.len()].copy_from_slice(part);
                    at += part.len();
                }
                address_of(block.as_ptr())
            }
            None => 0,
        }
    }
}

/// A string a container lent to native code, which has an identity a copy would lose.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Lent {
    Heap(HeapId),
    Intern(StringId),
}

/// An address as native code holds it.
fn address_of<T>(pointer: *const T) -> i64 {
    pointer.expose_provenance().cast_signed() as i64
}

/// Native code for one loop or function, with the layout the VM needs to call it.
///
/// `scratch` is an array of `i64` words: a header (the named constants), [`Self::EXIT_WORDS`]
/// words for the operand stack of the exit taken, then three words per entry of `slots`: its
/// value, a flag that is non-zero when native code assigned a slot that is not live-in, and
/// the length of a string value.
pub(crate) struct Compiled {
    func: unsafe extern "C" fn(*mut i64) -> i64,
    pub slots: Vec<SlotInfo>,
    pub exits: Vec<Exit>,
    pub sites: Vec<Site>,
    /// Indexes of the slots holding a list, tuple or dict, whose words the VM rewrites after
    /// anything that may have changed one.
    pub containers: Vec<usize>,
    /// What the region's `for` iterates, which says how the VM fills the `ITER_*` words:
    /// for a sequence they are the index, the item count and the address of the items.
    pub iterator: Iterating,
    /// Whether this is a function entry, whose exit [`Self::BAIL_EXIT`] means nothing ran.
    pub function_entry: bool,
    /// Run-time counts, kept only under `MONTY_JIT_DEBUG` and printed when the unit is dropped.
    stats: Option<Box<Stats>>,
    /// Owns the executable memory behind `func`; `None` only while dropping.
    module: Option<JITModule>,
}

/// How often a unit was entered, and left by each exit, and called each site.
struct Stats {
    label: String,
    entries: AtomicU64,
    back_edges: AtomicU64,
    /// A description and a count per exit, then per site.
    exits: Vec<(String, AtomicU64)>,
    sites: Vec<(String, AtomicU64)>,
}

impl Stats {
    fn new(request: &Request<'_>, exits: &[Exit], sites: &[Site]) -> Self {
        let opcode = |ip: usize| {
            request
                .code
                .bytecode()
                .get(ip)
                .and_then(|byte| Opcode::from_repr(*byte))
        };
        Self {
            label: format!("{:?} at {}", request.kind, request.header),
            entries: AtomicU64::new(0),
            back_edges: AtomicU64::new(0),
            exits: exits
                .iter()
                .map(|exit| (format!("{} {:?}", exit.resume, opcode(exit.resume)), AtomicU64::new(0)))
                .collect(),
            sites: sites
                .iter()
                .map(|site| {
                    (
                        format!("{} {:?} {:?}", site.ip, opcode(site.ip), site.action),
                        AtomicU64::new(0),
                    )
                })
                .collect(),
        }
    }

    fn print(&self) {
        let entries = self.entries.load(Ordering::Relaxed);
        let back_edges = self.back_edges.load(Ordering::Relaxed);
        eprintln!("jit: ran {}: {entries} entries, {back_edges} back-edges", self.label);
        for (kind, counts) in [("exit to", &self.exits), ("site at", &self.sites)] {
            for (what, count) in counts {
                let count = count.load(Ordering::Relaxed);
                if count > 0 {
                    eprintln!("jit:   {count:>10} {kind} {what}");
                }
            }
        }
    }
}

// SAFETY: after `finalize_definitions` the module is never touched again except to free its
// memory on drop, and the generated code has no state beyond the scratch array it is given.
unsafe impl Send for Compiled {}
// SAFETY: as above; `run` takes `&self` and the code it calls is immutable.
unsafe impl Sync for Compiled {}

impl Drop for Compiled {
    fn drop(&mut self) {
        if let Some(stats) = &self.stats {
            stats.print();
        }
        if let Some(module) = self.module.take() {
            // SAFETY: `func` is the only pointer into the module's memory and it dies with `self`;
            // `Region` hands the code out behind an `Arc`, so no call can be in progress.
            unsafe {
                module.free_memory();
            }
        }
    }
}

impl Compiled {
    /// Back-edges the region may still take; the VM sets it and reads how many were taken.
    pub(crate) const FUEL: usize = 0;
    pub(crate) const ITER_NEXT: usize = 1;
    pub(crate) const ITER_REMAINING: usize = 2;
    pub(crate) const ITER_STEP: usize = 3;
    /// Calls and back-edges direct functions may take before polling the time limit.
    pub(crate) const POLL_FUEL: usize = 4;
    /// Address of the `ResourceTracker` the poll checks.
    pub(crate) const TRACKER: usize = 5;
    /// Native call depth at which direct functions bail, leaving room under the recursion limit.
    pub(crate) const DEPTH_LIMIT: usize = 6;
    /// Where [`seq_item`] writes the item it read.
    pub(crate) const TEMP: usize = 7;
    /// A second result word: the length of a string a helper returned.
    pub(crate) const TEMP_LEN: usize = 8;
    /// Address of the `VM`, for the helpers in [`Helpers`].
    pub(crate) const VM: usize = 9;
    /// Address of this `Compiled`, for the same helpers.
    pub(crate) const UNIT: usize = 10;
    /// Address of the [`Arena`] holding strings native code built.
    pub(crate) const ARENA: usize = 11;
    /// Bit per slot the VM already holds the current value of: an exit must not write it back.
    pub(crate) const KEEP: usize = 12;
    /// Non-zero when native code appended to a list without telling it: the VM takes the
    /// items in before it does anything else, see `VM::sync_appends`.
    pub(crate) const PENDING: usize = 13;
    /// Six words for a `zip` or `enumerate` being iterated: the items address, item count
    /// and next index of each of two sources. An `enumerate` keeps its count in the last.
    pub(crate) const LAZY: usize = 14;
    pub(crate) const EXIT_STACK: usize = 20;
    pub(crate) const EXIT_WORDS: usize = 24;
    pub(crate) const SLOTS: usize = Self::EXIT_STACK + Self::EXIT_WORDS;
    /// The exit a function entry takes when its body bailed, having changed nothing.
    pub(crate) const BAIL_EXIT: usize = 0;

    /// Records one run that left by `exit` after `back_edges` iterations, for the debug report.
    pub(crate) fn count_run(&self, exit: usize, back_edges: i64) {
        if let Some(stats) = &self.stats {
            stats.entries.fetch_add(1, Ordering::Relaxed);
            stats
                .back_edges
                .fetch_add(back_edges.cast_unsigned(), Ordering::Relaxed);
            if let Some((_, count)) = stats.exits.get(exit) {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Records one call of site `index`, for the debug report.
    pub(crate) fn count_site(&self, index: usize) {
        if let Some(stats) = &self.stats
            && let Some((_, count)) = stats.sites.get(index)
        {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Words of scratch memory the native code reads and writes.
    pub(crate) fn scratch_len(&self) -> usize {
        Self::SLOTS + 3 * self.slots.len()
    }

    /// Index of the value of `slots[index]`. The next word is its flag, or a sequence's item
    /// count; the one after is a string's length, or the item count native code may append
    /// a list up to.
    pub(crate) fn slot_word(index: usize) -> usize {
        Self::SLOTS + 3 * index
    }

    /// Runs the native code and returns the index in `exits` of the exit it took.
    pub(crate) fn run(&self, scratch: &mut [i64]) -> usize {
        assert!(scratch.len() >= self.scratch_len(), "jit scratch too small");
        // SAFETY: `func` was generated by this module, whose only memory accesses are loads and
        // stores at constant offsets below `scratch_len()` words from this pointer. Everything
        // else is a call to a helper, given addresses the VM stored in `scratch` or that an
        // earlier helper returned. The VM touches the heap only inside its own helpers, which
        // rewrite the container words they invalidate before returning.
        let exit = unsafe { (self.func)(scratch.as_mut_ptr()) };
        usize::try_from(exit).expect("jit returned a negative exit index")
    }
}

/// Reports whether the time limit has passed; called by direct functions every
/// [`POLL_INTERVAL`] calls and back-edges, since they never return to the interpreter's checks.
///
/// Returns non-zero to make native code bail, after which the interpreter's own check raises.
extern "C" fn poll(tracker: *const ResourceTracker) -> i64 {
    // SAFETY: native code passes `scratch[TRACKER]`, which the VM set to the address of its
    // tracker immediately before calling `Compiled::run` and which outlives that call.
    let tracker = unsafe { &*tracker };
    i64::from(tracker.check_time().is_err())
}

/// Where native code finds the tag and payload of a [`Value`] it reads or writes in place.
///
/// `Value` has no fixed layout, so [`value_layout`] reads this one from sample values.
#[derive(Clone, Copy)]
struct ValueLayout {
    /// Offset of the byte that tells the variants apart.
    tag: i32,
    /// The tag byte and payload offset of each variant native code holds unboxed.
    int: (u8, i32),
    float: (u8, i32),
    bool: (u8, i32),
    none: u8,
}

impl ValueLayout {
    /// The tag of `ty`'s variant; strings have several representations and none here.
    fn tag_of(self, ty: Ty) -> Option<u8> {
        match ty {
            Ty::Int => Some(self.int.0),
            Ty::Float => Some(self.float.0),
            Ty::Bool => Some(self.bool.0),
            Ty::None => Some(self.none),
            Ty::Str | Ty::Strs => None,
        }
    }
}

/// The layout of the [`Value`] variants native code holds unboxed, or `None` when this build's
/// `Value` is not laid out as [`probe_value_layout`] requires: item access then uses helpers.
fn value_layout() -> Option<ValueLayout> {
    static LAYOUT: OnceLock<Option<ValueLayout>> = OnceLock::new();
    *LAYOUT.get_or_init(probe_value_layout)
}

/// Finds the tag byte of [`Value`] and the payload offsets of its numeric variants.
///
/// An inline string has no padding and is as large as `Value`, so the enum's tag is a niche
/// in one of its bytes: the one byte that differs between `''` and `'\0'`, which is
/// initialised in every variant. Each other variant is one value of that byte.
fn probe_value_layout() -> Option<ValueLayout> {
    const SIZE: usize = size_of::<Value>();
    if size_of::<InlineStr>() != SIZE || align_of::<InlineStr>() != 1 {
        return None;
    }
    let bytes = |text: &str| {
        let value = Value::InlineString(InlineStr::new(text)?);
        // SAFETY: an inline string fills the whole `Value` and has no padding (checked
        // above), so all `SIZE` bytes are initialised.
        Some(unsafe { *ptr::from_ref(&value).cast::<[u8; SIZE]>() })
    };
    let (empty, nul) = (bytes("")?, bytes("\0")?);
    let mut differing = (0..SIZE).filter(|&at| empty[at] != nul[at]);
    let (tag, None) = (differing.next()?, differing.next()) else {
        return None;
    };
    let tag_of = |value: &Value| {
        // SAFETY: `tag` is inside the value, and the byte holding the enum's niche is
        // initialised whichever variant is stored.
        unsafe { *ptr::from_ref(value).cast::<u8>().add(tag) }
    };
    let offset = |value: &Value, payload: usize, size: usize| {
        let offset = payload.checked_sub(ptr::from_ref(value).addr())?;
        // A payload over the tag byte would mean the tag is not what tells this variant apart.
        (offset + size <= SIZE && !(offset..offset + size).contains(&tag)).then(|| i32::try_from(offset).ok())?
    };
    let (int, float, bool, none) = (Value::Int(0), Value::Float(0.0), Value::Bool(false), Value::None);
    let (Value::Int(int_payload), Value::Float(float_payload), Value::Bool(bool_payload)) = (&int, &float, &bool)
    else {
        return None;
    };
    let layout = ValueLayout {
        tag: i32::try_from(tag).ok()?,
        int: (tag_of(&int), offset(&int, ptr::from_ref(int_payload).addr(), 8)?),
        float: (tag_of(&float), offset(&float, ptr::from_ref(float_payload).addr(), 8)?),
        bool: (tag_of(&bool), offset(&bool, ptr::from_ref(bool_payload).addr(), 1)?),
        none: tag_of(&none),
    };
    // The four tags must differ from each other and from the other variants sampled here.
    let others = [
        Value::Undefined,
        Value::Ellipsis,
        Value::NotImplemented,
        Value::Bool(true),
        Value::Int(-1),
        Value::Float(f64::NAN),
    ];
    let tags = [layout.int.0, layout.float.0, layout.bool.0, layout.none];
    let distinct = tags.iter().enumerate().all(|(at, tag)| !tags[..at].contains(tag));
    let consistent = tag_of(&others[3]) == layout.bool.0
        && tag_of(&others[4]) == layout.int.0
        && tag_of(&others[5]) == layout.float.0
        && others[..3].iter().all(|other| !tags.contains(&tag_of(other)))
        && !tags.contains(&empty[tag])
        && !tags.contains(&nul[tag]);
    (distinct && consistent).then_some(layout)
}

/// Reads item `index` of a list or tuple for native code, which checks the returned
/// [`type_tag`] against the type it was compiled for; negative indexes count from the end.
///
/// Returns -1 for an index out of range or an item native code cannot hold.
extern "C" fn seq_item(items: *const Value, len: i64, index: i64, out: *mut i64) -> i64 {
    let index = if index < 0 { index + len } else { index };
    match usize::try_from(index) {
        Ok(offset) if index < len => {
            // SAFETY: `items` and `len` are a slice of a live list or tuple that the VM wrote to
            // `scratch` before calling `Compiled::run`, and nothing changes the heap until that
            // returns; `offset` is below `len`.
            let item = unsafe { &*items.add(offset) };
            // SAFETY: `out` is the address of `scratch[TEMP]`, which native code computed from
            // the scratch pointer it was called with.
            unsafe { write_item(item, out) }
        }
        _ => -1,
    }
}

/// `base ** exp` for floats passed as their bits. Returns 0 with the result's bits in `out`,
/// or -1 where the interpreter raises or produces a `complex`, see `float_pow_value`.
extern "C" fn float_pow_bits(base: i64, exp: i64, out: *mut i64) -> i64 {
    let (base, exp) = (
        f64::from_bits(base.cast_unsigned()),
        f64::from_bits(exp.cast_unsigned()),
    );
    let complex = base < 0.0 && base.is_finite() && exp.is_finite() && exp.fract() != 0.0;
    match float_pow(base, exp) {
        Ok(result) if !complex => {
            // SAFETY: `out` is the address of `scratch[TEMP]`.
            unsafe { *out = result.to_bits().cast_signed() };
            0
        }
        _ => -1,
    }
}

/// `base ** exp` for ints. Returns 0 with the result in `out`, or -1 for a negative exponent
/// or a result that does not fit an `i64`.
extern "C" fn int_pow(base: i64, exp: i64, out: *mut i64) -> i64 {
    match u32::try_from(exp).ok().and_then(|exp| base.checked_pow(exp)) {
        Some(result) => {
            // SAFETY: `out` is the address of `scratch[TEMP]`.
            unsafe { *out = result };
            0
        }
        None => -1,
    }
}

/// Writes an item native code can hold to `out` and returns its [`type_tag`], else -1.
///
/// # Safety
/// `out` must be valid for writing one `i64`.
unsafe fn write_item(item: &Value, out: *mut i64) -> i64 {
    let (ty, word) = match item {
        Value::Int(value) => (Ty::Int, *value),
        Value::Float(value) => (Ty::Float, value.to_bits().cast_signed()),
        Value::Bool(value) => (Ty::Bool, i64::from(*value)),
        Value::None => (Ty::None, 0),
        _ => return -1,
    };
    // SAFETY: the caller's contract.
    unsafe { *out = word };
    type_tag(ty)
}

/// Reads `dict[key]` for an int key, like [`seq_item`]. Returns -1 for a missing key, a value
/// native code cannot hold, or a lookup only the interpreter can decide.
extern "C" fn dict_item(dict: *const Dict, key: i64, out: *mut i64) -> i64 {
    // SAFETY: `dict` is a live dict whose address the VM wrote to `scratch` before calling
    // `Compiled::run`, and nothing changes the heap until that returns.
    match unsafe { &*dict }.get_int_native(key) {
        // SAFETY: `out` is the address of `scratch[TEMP]`, as in `seq_item`.
        Ok(Some(value)) => unsafe { write_item(value, out) },
        _ => -1,
    }
}

/// Whether an int key is in a dict, as 1 or 0, or -1 if only the interpreter can decide.
extern "C" fn dict_contains(dict: *const Dict, key: i64) -> i64 {
    // SAFETY: as in `dict_item`.
    match unsafe { &*dict }.get_int_native(key) {
        Ok(found) => i64::from(found.is_some()),
        Err(()) => -1,
    }
}

/// Orders two ASCII strings for native code: negative, zero or positive as `a` is less than,
/// equal to or greater than `b`. Byte order is code point order for ASCII.
extern "C" fn str_cmp(a: *const u8, a_len: i64, b: *const u8, b_len: i64) -> i64 {
    // SAFETY: both are the address and length of bytes inside strings the VM borrowed for the
    // duration of `Compiled::run`; native code only narrows them within their bounds.
    let (a, b) = unsafe { (borrowed_bytes(a, a_len), borrowed_bytes(b, b_len)) };
    a.cmp(b) as i64
}

/// Whether the ASCII string `needle` occurs in `haystack`, as 1 or 0, for native code.
extern "C" fn str_contains(needle: *const u8, needle_len: i64, haystack: *const u8, haystack_len: i64) -> i64 {
    // SAFETY: as in `str_cmp`.
    let (needle, haystack) = unsafe {
        (
            borrowed_bytes(needle, needle_len),
            borrowed_bytes(haystack, haystack_len),
        )
    };
    let found = match needle {
        [] => true,
        [byte] => haystack.contains(byte),
        _ => haystack.windows(needle.len()).any(|window| window == needle),
    };
    i64::from(found)
}

/// `a + b` for two ASCII strings: the address of the result in the arena, or 0 when it is full.
extern "C" fn str_concat(arena: *mut Arena, a: *const u8, a_len: i64, b: *const u8, b_len: i64) -> i64 {
    // SAFETY: `arena` is `scratch[ARENA]`, which the VM set to an arena it does not touch
    // during the call; the strings are as in `str_cmp`.
    let (arena, a, b) = unsafe { (&mut *arena, borrowed_bytes(a, a_len), borrowed_bytes(b, b_len)) };
    arena.copy(&[a, b])
}

/// `str.lower()` for an ASCII string: the address of the result in the arena, or 0 when it is
/// full. It is always a copy, as the method always returns a new string.
extern "C" fn str_lower(arena: *mut Arena, text: *const u8, len: i64) -> i64 {
    // SAFETY: as in `str_concat`.
    let (arena, bytes) = unsafe { (&mut *arena, borrowed_bytes(text, len)) };
    match arena.alloc(bytes.len()) {
        Some(block) => {
            block.copy_from_slice(bytes);
            block.make_ascii_lowercase();
            address_of(block.as_ptr())
        }
        None => 0,
    }
}

/// `str.strip()` for an ASCII string: returns the new length and writes the new address to `out`.
extern "C" fn str_strip(text: *const u8, len: i64, out: *mut i64) -> i64 {
    // SAFETY: as in `str_cmp`; `out` is the address of `scratch[TEMP]`.
    unsafe {
        let stripped = strip(borrowed_str(text, len));
        *out = address_of(stripped.as_ptr());
        i64::try_from(stripped.len()).unwrap_or(0)
    }
}

/// `text.startswith(affix)`, or `endswith` when `end` is non-zero, as 1 or 0.
extern "C" fn str_affix(text: *const u8, len: i64, affix: *const u8, affix_len: i64, end: i64) -> i64 {
    // SAFETY: as in `str_cmp`.
    let (text, affix) = unsafe { (borrowed_bytes(text, len), borrowed_bytes(affix, affix_len)) };
    i64::from(if end == 0 {
        text.starts_with(affix)
    } else {
        text.ends_with(affix)
    })
}

/// `int(text)` for an ASCII string: writes the value to `out` and returns 0, or returns -1
/// when the interpreter must convert it or raise.
extern "C" fn str_to_int(text: *const u8, len: i64, out: *mut i64) -> i64 {
    // SAFETY: as in `str_strip`.
    match native_int_from_str(unsafe { borrowed_str(text, len) }) {
        Some(value) => {
            // SAFETY: as in `str_strip`.
            unsafe { *out = value };
            0
        }
        None => -1,
    }
}

/// `text.split(sep)`, or `text.split()` when `sep_len` is negative: writes the address of the
/// parts' `(address, length)` pairs to `out` and returns their count. The parts borrow from
/// `text`. Returns -1 for an empty separator or a full arena.
extern "C" fn str_split(
    arena: *mut Arena,
    text: *const u8,
    len: i64,
    sep: *const u8,
    sep_len: i64,
    out: *mut i64,
) -> i64 {
    // SAFETY: as in `str_concat`.
    let (arena, text) = unsafe { (&mut *arena, borrowed_str(text, len)) };
    // SAFETY: as in `str_cmp`.
    let sep = (sep_len >= 0).then(|| unsafe { borrowed_str(sep, sep_len) });
    if sep == Some("") {
        return -1;
    }
    let mut count = 0usize;
    split(text, sep, |_| count += 1);
    let Some(block) = arena.alloc(count * 16) else {
        return -1;
    };
    let mut pairs = block.as_chunks_mut::<16>().0.iter_mut();
    split(text, sep, |part| {
        if let Some(pair) = pairs.next() {
            pair[..8].copy_from_slice(&address_of(part.as_ptr()).to_ne_bytes());
            pair[8..].copy_from_slice(&i64::try_from(part.len()).unwrap_or(0).to_ne_bytes());
        }
    });
    // SAFETY: `out` is the address of `scratch[TEMP]`.
    unsafe { *out = address_of(block.as_ptr()) };
    i64::try_from(count).unwrap_or(-1)
}

/// The text native code holds for a string, which is always ASCII.
///
/// # Safety
/// As [`borrowed_bytes`], and the bytes must be ASCII.
unsafe fn borrowed_str<'a>(ptr: *const u8, len: i64) -> &'a str {
    // SAFETY: the caller's contract; ASCII is valid UTF-8.
    unsafe { str::from_utf8_unchecked(borrowed_bytes(ptr, len)) }
}

/// The bytes native code holds for a string.
///
/// # Safety
/// `ptr` and `len` must be a range of bytes that stays valid and unchanged for `'a`.
pub(crate) unsafe fn borrowed_bytes<'a>(ptr: *const u8, len: i64) -> &'a [u8] {
    // SAFETY: the caller's contract.
    unsafe { slice::from_raw_parts(ptr, usize::try_from(len).unwrap_or(0)) }
}

/// The tag a direct function returns when it could not finish and changed nothing.
const BAILED: i64 = -1;

/// The bit for `ty` in a set of types.
fn type_bit(ty: Ty) -> u8 {
    match ty {
        Ty::Int => 1,
        Ty::Float => 2,
        Ty::Bool => 4,
        Ty::None => 8,
        Ty::Str => 16,
        Ty::Strs => 32,
    }
}

/// The type in a set of [`type_bit`]s that holds exactly one.
fn single_type(types: u8) -> Option<Ty> {
    [Ty::Int, Ty::Float, Ty::Bool, Ty::None]
        .into_iter()
        .find(|ty| type_bit(*ty) == types)
}

/// The value [`seq_item`] and direct functions return for a value of type `ty`.
pub(crate) fn type_tag(ty: Ty) -> i64 {
    match ty {
        Ty::Int => 0,
        Ty::Float => 1,
        Ty::Bool => 2,
        Ty::None => 3,
        Ty::Str => 4,
        Ty::Strs => 5,
    }
}

/// The host's Cranelift target, built once.
fn host_isa() -> Result<OwnedTargetIsa, Reject> {
    static ISA: OnceLock<Result<OwnedTargetIsa, Reject>> = OnceLock::new();
    ISA.get_or_init(|| {
        let mut flags = settings::builder();
        for (name, value) in [
            ("opt_level", "speed"),
            ("use_colocated_libcalls", "false"),
            ("is_pic", "false"),
        ] {
            flags.set(name, value).map_err(|_| "unsupported cranelift flag")?;
        }
        cranelift_native::builder()
            .map_err(|_| "host not supported by cranelift")?
            .finish(settings::Flags::new(flags))
            .map_err(|_| "cranelift target setup failed")
    })
    .clone()
}

/// Whether the bytecode alone allows native code for it: a loop needs a path back to its
/// header made of instructions the translator knows, a function a call or a loop.
pub(crate) fn worth_compiling(code: &Code, interns: &Interns, header: usize, kind: Kind) -> bool {
    Cfg::discover(Bytecode::of(code, interns), header).is_ok_and(|cfg| match kind {
        Kind::Loop => cfg.loops_to_header && cfg.work,
        Kind::Function(_) => cfg.calls_or_loops,
    })
}

/// Looks up the text of a string ID.
pub(crate) trait Names {
    fn name(&self, id: StringId) -> &str;
}

impl Names for Interns {
    fn name(&self, id: StringId) -> &str {
        self.get_str(id)
    }
}

/// Whether native code can call a method of this name on some receiver. Any other method call
/// is an instruction the translator does not know, so a loop that needs it is not compiled.
fn native_method(name: &str) -> bool {
    matches!(
        name,
        "append" | "get" | "strip" | "lower" | "split" | "startswith" | "endswith"
    ) || module_function(name)
}

/// Whether `name` is a `math` or `random` function native code calls through a helper.
fn module_function(name: &str) -> bool {
    matches!(
        name,
        "random"
            | "sqrt"
            | "cbrt"
            | "pow"
            | "exp"
            | "exp2"
            | "expm1"
            | "log"
            | "log1p"
            | "log2"
            | "log10"
            | "fabs"
            | "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "atan2"
            | "sinh"
            | "cosh"
            | "tanh"
            | "hypot"
            | "fmod"
            | "degrees"
            | "radians"
            | "copysign"
            | "floor"
            | "ceil"
            | "trunc"
    )
}

/// The instructions and constants of a code object, finished or still being built.
#[derive(Clone, Copy)]
struct Bytecode<'a> {
    bytes: &'a [u8],
    constants: &'a [Value],
    names: &'a dyn Names,
}

impl<'a> Bytecode<'a> {
    fn of(code: &'a Code, names: &'a Interns) -> Self {
        Self {
            bytes: code.bytecode(),
            constants: code.constants(),
            names,
        }
    }
}

/// Compiles native code for the loop or function a request describes, specialised to the
/// types its variables hold right now.
pub(crate) fn compile(request: &Request<'_>) -> Option<Compiled> {
    let mut hints = Hints::default();
    let mut result = Err(RETRY);
    for _ in 0..MAX_ATTEMPTS {
        let (attempt, learned) = Unit::compile(request, hints);
        hints = learned;
        result = attempt;
        if !matches!(result, Err(RETRY)) {
            break;
        }
    }
    let header = request.header;
    match result {
        Ok(compiled) => {
            if super::debug_enabled() {
                eprintln!(
                    "jit: compiled {:?} at {header} ({} variables, {} exits)",
                    request.kind,
                    compiled.slots.len(),
                    compiled.exits.len()
                );
            }
            Some(compiled)
        }
        Err(reason) => {
            if super::debug_enabled() {
                eprintln!("jit: rejected {:?} at {header}: {reason}", request.kind);
            }
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Binary {
    Add,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Mod,
    And,
    Or,
    Xor,
    LShift,
    RShift,
    Pow,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Compare {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Is,
    IsNot,
    In,
    NotIn,
}

impl Compare {
    fn int_cc(self) -> IntCC {
        match self {
            Self::Eq | Self::Is | Self::In => IntCC::Equal,
            Self::Ne | Self::IsNot | Self::NotIn => IntCC::NotEqual,
            Self::Lt => IntCC::SignedLessThan,
            Self::Le => IntCC::SignedLessThanOrEqual,
            Self::Gt => IntCC::SignedGreaterThan,
            Self::Ge => IntCC::SignedGreaterThanOrEqual,
        }
    }

    /// IEEE comparisons, which is what Python uses: every one but `!=` is false for NaN.
    fn float_cc(self) -> FloatCC {
        match self {
            Self::Eq | Self::Is | Self::In => FloatCC::Equal,
            Self::Ne | Self::IsNot | Self::NotIn => FloatCC::NotEqual,
            Self::Lt => FloatCC::LessThan,
            Self::Le => FloatCC::LessThanOrEqual,
            Self::Gt => FloatCC::GreaterThan,
            Self::Ge => FloatCC::GreaterThanOrEqual,
        }
    }
}

/// The subset of bytecode the translator understands.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Ins {
    /// A comprehension's `ListAppend`, with its depth operand.
    ListAppend(usize),
    /// `LiftToTop`: moves the value this many below the top to the top.
    Lift(usize),
    Nop,
    Pop,
    Dup,
    Dup2,
    Rot2,
    Rot3,
    Int(i64),
    Float(f64),
    Bool(bool),
    None,
    /// A string constant, by its index in the code's constants.
    Str(u16),
    Load(SlotRef),
    Store(SlotRef),
    /// `LoadGlobalCallable`: global slot and name.
    Callable(u16, StringId),
    /// `CallFunction` with this many positional arguments.
    Call(usize),
    BuildTuple(usize),
    Unpack(usize),
    GetIter,
    Return,
    /// `BinarySubscr`.
    Subscript,
    /// A call of the builtin `len` with one argument.
    Len,
    /// `ord()` of the value on top of the stack.
    Ord,
    /// `PrepareCallAttr`: the method name.
    Method(StringId),
    /// `CallPreparedAttr` with this many positional arguments and no keywords.
    CallMethod(usize),
    /// `CallAttr`: the method name and how many positional arguments follow the receiver.
    CallAttr(StringId, usize),
    /// A constant native code cannot hold unboxed.
    Const(u16),
    /// An instruction the VM runs for native code, see [`step_effect`].
    Step,
    /// `int()` of the value on top of the stack.
    IntOf,
    /// `StoreSubscr`: the value, the container, then the key on top.
    StoreSubscript,
    Binary(Binary),
    Compare(Compare),
    Not,
    Neg,
    Pos,
    Invert,
    ToBool,
    Jump(usize),
    /// Jump when the top of stack's truth is `when`; `keep` leaves it on the stack when jumping.
    JumpIf {
        when: bool,
        keep: bool,
        target: usize,
    },
    /// Push the iterator's next value, or pop it and jump when exhausted.
    ForIter(usize),
    /// Anything else: native code leaves before it.
    Unsupported,
}

/// Decodes the instruction at `ip`, returning it with the offset of the next one.
///
/// The next offset is meaningless for [`Ins::Unsupported`], whose length is not decoded.
fn decode(code: Bytecode<'_>, ip: usize) -> (Ins, usize) {
    let bytes = code.bytes;
    let Some(opcode) = bytes.get(ip).and_then(|byte| Opcode::from_repr(*byte)) else {
        return (Ins::Unsupported, ip);
    };
    let u8_at = |at: usize| bytes.get(at).copied().unwrap_or(0);
    let u16_at = |at: usize| u16::from_le_bytes([u8_at(at), u8_at(at + 1)]);
    // Jump operands are relative to the end of the three-byte instruction.
    let target = || {
        let offset = i16::from_le_bytes([u8_at(ip + 1), u8_at(ip + 2)]);
        (ip + 3).wrapping_add_signed(isize::from(offset))
    };
    let local = |slot: u16| Ins::Load(SlotRef::Local(slot));
    match opcode {
        Opcode::Nop => (Ins::Nop, ip + 1),
        Opcode::Pop => (Ins::Pop, ip + 1),
        Opcode::Dup => (Ins::Dup, ip + 1),
        Opcode::Dup2 => (Ins::Dup2, ip + 1),
        Opcode::Rot2 => (Ins::Rot2, ip + 1),
        Opcode::Rot3 => (Ins::Rot3, ip + 1),
        Opcode::LoadTrue => (Ins::Bool(true), ip + 1),
        Opcode::LoadFalse => (Ins::Bool(false), ip + 1),
        Opcode::LoadNone => (Ins::None, ip + 1),
        Opcode::LoadSmallInt => (Ins::Int(i64::from(u8_at(ip + 1).cast_signed())), ip + 2),
        Opcode::LoadConst => {
            let Some(constant) = code.constants.get(usize::from(u16_at(ip + 1))) else {
                return (Ins::Unsupported, ip + 3);
            };
            let ins = match constant {
                Value::Int(value) => Ins::Int(*value),
                Value::Float(value) => Ins::Float(*value),
                Value::Bool(value) => Ins::Bool(*value),
                Value::None => Ins::None,
                Value::InternString(_) | Value::InlineString(_) => Ins::Str(u16_at(ip + 1)),
                _ => Ins::Const(u16_at(ip + 1)),
            };
            (ins, ip + 3)
        }
        Opcode::LoadLocal0 => (local(0), ip + 1),
        Opcode::LoadLocal1 => (local(1), ip + 1),
        Opcode::LoadLocal2 => (local(2), ip + 1),
        Opcode::LoadLocal3 => (local(3), ip + 1),
        Opcode::LoadLocal => (local(u16::from(u8_at(ip + 1))), ip + 2),
        Opcode::LoadLocalW => (local(u16_at(ip + 1)), ip + 3),
        Opcode::StoreLocal => (Ins::Store(SlotRef::Local(u16::from(u8_at(ip + 1)))), ip + 2),
        Opcode::StoreLocalW => (Ins::Store(SlotRef::Local(u16_at(ip + 1))), ip + 3),
        Opcode::LoadGlobal => (Ins::Load(SlotRef::Global(u16_at(ip + 1))), ip + 3),
        Opcode::StoreGlobal => (Ins::Store(SlotRef::Global(u16_at(ip + 1))), ip + 3),
        Opcode::LoadGlobalCallable => (
            Ins::Callable(u16_at(ip + 1), StringId::from_index(u16_at(ip + 3))),
            ip + 5,
        ),
        Opcode::CallFunction => (Ins::Call(usize::from(u8_at(ip + 1))), ip + 2),
        Opcode::BuildTuple => (Ins::BuildTuple(usize::from(u16_at(ip + 1))), ip + 3),
        Opcode::UnpackSequence => (Ins::Unpack(usize::from(u8_at(ip + 1))), ip + 2),
        Opcode::ListAppend => (Ins::ListAppend(usize::from(u8_at(ip + 1))), ip + 2),
        Opcode::LiftToTop => (Ins::Lift(usize::from(u8_at(ip + 1))), ip + 2),
        Opcode::GetIter => (Ins::GetIter, ip + 1),
        Opcode::BinarySubscr => (Ins::Subscript, ip + 1),
        Opcode::CallBuiltinFunction if (u8_at(ip + 1), u8_at(ip + 2)) == (BuiltinsFunctions::Ord as u8, 1) => {
            (Ins::Ord, ip + 3)
        }
        Opcode::CallBuiltinFunction if (u8_at(ip + 1), u8_at(ip + 2)) == (BuiltinsFunctions::Len as u8, 1) => {
            (Ins::Len, ip + 3)
        }
        Opcode::CallAttr if native_method(code.names.name(StringId::from_index(u16_at(ip + 1)))) => (
            Ins::CallAttr(StringId::from_index(u16_at(ip + 1)), usize::from(u8_at(ip + 3))),
            ip + 4,
        ),
        Opcode::PrepareCallAttr if native_method(code.names.name(StringId::from_index(u16_at(ip + 1)))) => {
            (Ins::Method(StringId::from_index(u16_at(ip + 1))), ip + 3)
        }
        Opcode::CallPreparedAttr if u8_at(ip + 4) == 0 => (Ins::CallMethod(usize::from(u8_at(ip + 3))), ip + 5),
        Opcode::CallBuiltinType
            if PyType::callable_from_u8(u8_at(ip + 1)) == Some(PyType::Int) && u8_at(ip + 2) == 1 =>
        {
            (Ins::IntOf, ip + 3)
        }
        Opcode::StoreSubscr => (Ins::StoreSubscript, ip + 1),
        Opcode::ReturnValue => (Ins::Return, ip + 1),
        Opcode::BinaryAdd | Opcode::InplaceAdd => (Ins::Binary(Binary::Add), ip + 1),
        Opcode::BinarySub | Opcode::InplaceSub => (Ins::Binary(Binary::Sub), ip + 1),
        Opcode::BinaryMul | Opcode::InplaceMul => (Ins::Binary(Binary::Mul), ip + 1),
        Opcode::BinaryDiv | Opcode::InplaceDiv => (Ins::Binary(Binary::Div), ip + 1),
        Opcode::BinaryFloorDiv | Opcode::InplaceFloorDiv => (Ins::Binary(Binary::FloorDiv), ip + 1),
        Opcode::BinaryMod | Opcode::InplaceMod => (Ins::Binary(Binary::Mod), ip + 1),
        Opcode::BinaryAnd | Opcode::InplaceAnd => (Ins::Binary(Binary::And), ip + 1),
        Opcode::BinaryOr | Opcode::InplaceOr => (Ins::Binary(Binary::Or), ip + 1),
        Opcode::BinaryXor | Opcode::InplaceXor => (Ins::Binary(Binary::Xor), ip + 1),
        Opcode::BinaryPow | Opcode::InplacePow => (Ins::Binary(Binary::Pow), ip + 1),
        Opcode::BinaryLShift | Opcode::InplaceLShift => (Ins::Binary(Binary::LShift), ip + 1),
        Opcode::BinaryRShift | Opcode::InplaceRShift => (Ins::Binary(Binary::RShift), ip + 1),
        Opcode::CompareEq => (Ins::Compare(Compare::Eq), ip + 1),
        Opcode::CompareNe => (Ins::Compare(Compare::Ne), ip + 1),
        Opcode::CompareLt => (Ins::Compare(Compare::Lt), ip + 1),
        Opcode::CompareLe => (Ins::Compare(Compare::Le), ip + 1),
        Opcode::CompareGt => (Ins::Compare(Compare::Gt), ip + 1),
        Opcode::CompareGe => (Ins::Compare(Compare::Ge), ip + 1),
        Opcode::CompareIs => (Ins::Compare(Compare::Is), ip + 1),
        Opcode::CompareIsNot => (Ins::Compare(Compare::IsNot), ip + 1),
        Opcode::CompareIn => (Ins::Compare(Compare::In), ip + 1),
        Opcode::CompareNotIn => (Ins::Compare(Compare::NotIn), ip + 1),
        Opcode::UnaryNot => (Ins::Not, ip + 1),
        Opcode::UnaryNeg => (Ins::Neg, ip + 1),
        Opcode::UnaryPos => (Ins::Pos, ip + 1),
        Opcode::UnaryInvert => (Ins::Invert, ip + 1),
        Opcode::ToBool => (Ins::ToBool, ip + 1),
        Opcode::Jump => (Ins::Jump(target()), ip + 3),
        Opcode::JumpIfTrue | Opcode::JumpIfFalse | Opcode::JumpIfTrueOrPop | Opcode::JumpIfFalseOrPop => {
            let ins = Ins::JumpIf {
                when: matches!(opcode, Opcode::JumpIfTrue | Opcode::JumpIfTrueOrPop),
                keep: matches!(opcode, Opcode::JumpIfTrueOrPop | Opcode::JumpIfFalseOrPop),
                target: target(),
            };
            (ins, ip + 3)
        }
        Opcode::ForIter => (Ins::ForIter(target()), ip + 3),
        _ => match step_effect(code, ip) {
            Some(effect) => (Ins::Step, ip + effect.len),
            None => (Ins::Unsupported, ip),
        },
    }
}

impl Ins {
    /// Whether native code may do this without the VM, which is what makes a loop worth
    /// compiling: arithmetic, comparisons, subscripts and the calls it has its own code for.
    fn is_work(self) -> bool {
        matches!(
            self,
            Self::Binary(_)
                | Self::Compare(_)
                | Self::Subscript
                | Self::StoreSubscript
                | Self::Neg
                | Self::Invert
                | Self::Len
                | Self::Ord
                | Self::IntOf
                | Self::Call(_)
                | Self::CallMethod(_)
                | Self::CallAttr(..)
        )
    }
}

/// How the instruction at `ip` changes the operand stack when the VM runs it for native code.
#[derive(Debug, Clone, Copy)]
#[expect(clippy::struct_excessive_bools, reason = "independent facts about one instruction")]
struct Effect {
    pops: usize,
    pushes: usize,
    /// It may push a frame, so the stack below its operands needs the interpreter's layout.
    layout: bool,
    /// It addresses the stack by depth, so values below its operands must really be there.
    exact: bool,
    /// Its one result is a bool unless a class says otherwise, so native code takes it unboxed.
    truth: bool,
    /// It can change a list or dict without running Python code.
    mutates: bool,
    /// Bytes the instruction takes.
    len: usize,
}

/// The stack effect of an instruction a [`Site`] can run, `None` for any other.
///
/// This is every instruction whose handler works on the operand stack alone and either
/// finishes, raises, or returns a `CallResult` the VM can act on after native code has left.
fn step_effect(code: Bytecode<'_>, ip: usize) -> Option<Effect> {
    let bytes = code.bytes;
    let opcode = bytes.get(ip).and_then(|byte| Opcode::from_repr(*byte))?;
    let u8_at = |at: usize| usize::from(bytes.get(at).copied().unwrap_or(0));
    let u16_at = |at: usize| u8_at(at) | (u8_at(at + 1) << 8);
    let effect = |pops: usize, pushes: usize, len: usize| Effect {
        pops,
        pushes,
        layout: false,
        exact: false,
        truth: false,
        mutates: false,
        len,
    };
    let mutating = |pops: usize, pushes: usize, len: usize| Effect {
        mutates: true,
        ..effect(pops, pushes, len)
    };
    let call = |pops: usize, pushes: usize, len: usize| Effect {
        layout: true,
        ..mutating(pops, pushes, len)
    };
    let exact = |pops: usize, len: usize| Effect {
        exact: true,
        ..call(pops, 0, len)
    };
    Some(match opcode {
        Opcode::Pop => effect(1, 0, 1),
        Opcode::Dup => effect(1, 2, 1),
        Opcode::Dup2 => effect(2, 4, 1),
        Opcode::Rot2 => effect(2, 2, 1),
        Opcode::Rot3 => effect(3, 3, 1),
        Opcode::BinaryAdd
        | Opcode::BinarySub
        | Opcode::BinaryMul
        | Opcode::BinaryDiv
        | Opcode::BinaryFloorDiv
        | Opcode::BinaryMod
        | Opcode::BinaryPow
        | Opcode::BinaryAnd
        | Opcode::BinaryOr
        | Opcode::BinaryXor
        | Opcode::BinaryLShift
        | Opcode::BinaryRShift
        | Opcode::BinaryMatMul
        | Opcode::BinarySubscr => effect(2, 1, 1),
        Opcode::InplaceAdd
        | Opcode::InplaceSub
        | Opcode::InplaceMul
        | Opcode::InplaceDiv
        | Opcode::InplaceFloorDiv
        | Opcode::InplaceMod
        | Opcode::InplacePow
        | Opcode::InplaceAnd
        | Opcode::InplaceOr
        | Opcode::InplaceXor
        | Opcode::InplaceLShift
        | Opcode::InplaceRShift => mutating(2, 1, 1),
        Opcode::CompareEq
        | Opcode::CompareLt
        | Opcode::CompareLe
        | Opcode::CompareGt
        | Opcode::CompareGe
        | Opcode::CompareIs
        | Opcode::CompareIsNot => Effect {
            truth: true,
            ..effect(2, 1, 1)
        },
        Opcode::CompareNe | Opcode::CompareIn | Opcode::CompareNotIn => Effect {
            truth: true,
            ..call(2, 1, 1)
        },
        Opcode::UnaryNot => Effect {
            truth: true,
            ..effect(1, 1, 1)
        },
        Opcode::ToBool => Effect {
            truth: true,
            ..call(1, 1, 1)
        },
        Opcode::UnaryNeg | Opcode::UnaryPos | Opcode::UnaryInvert => effect(1, 1, 1),
        Opcode::GetIter => call(1, 1, 1),
        Opcode::StoreSubscr => mutating(3, 0, 1),
        Opcode::DeleteSubscr => mutating(2, 0, 1),
        Opcode::BuildList | Opcode::BuildTuple | Opcode::BuildSet | Opcode::BuildFString => {
            effect(u16_at(ip + 1), 1, 3)
        }
        Opcode::BuildDict => effect(2 * u16_at(ip + 1), 1, 3),
        Opcode::BuildSlice => effect(3, 1, 1),
        Opcode::FormatValue => effect(
            1 + usize::from(u8_at(ip + 1) & usize::from(FORMAT_VALUE_HAS_SPEC) != 0),
            1,
            2,
        ),
        Opcode::ListAppend | Opcode::SetAdd => exact(1, 2),
        Opcode::DictSetItem => exact(2, 2),
        Opcode::UnpackSequence => effect(1, u8_at(ip + 1), 2),
        Opcode::UnpackEx => effect(1, u8_at(ip + 1) + u8_at(ip + 2) + 1, 3),
        Opcode::LoadAttr => call(1, 1, 3),
        Opcode::StoreAttr => call(2, 0, 3),
        Opcode::PrepareCallAttr => call(1, 2, 3),
        Opcode::LoadGlobalCallable => effect(0, 1, 5),
        Opcode::CallFunction => call(u8_at(ip + 1) + 1, 1, 2),
        Opcode::CallBuiltinFunction | Opcode::CallBuiltinType => call(u8_at(ip + 2), 1, 3),
        Opcode::CallFunctionKw => {
            let (pos, kw) = (u8_at(ip + 1), u8_at(ip + 2));
            call(1 + pos + kw, 1, 3 + 2 * kw)
        }
        Opcode::CallAttr => call(u8_at(ip + 3) + 1, 1, 4),
        Opcode::CallAttrKw | Opcode::CallPreparedAttr => {
            let (pos, kw) = (u8_at(ip + 3), u8_at(ip + 4));
            let receiver = if opcode == Opcode::CallPreparedAttr { 2 } else { 1 };
            call(receiver + pos + kw, 1, 5 + 2 * kw)
        }
        _ => return None,
    })
}

/// The instructions reachable from a start offset without passing an unsupported one.
#[expect(clippy::struct_excessive_bools, reason = "independent facts about one loop")]
struct Cfg {
    /// Where translation starts: a loop's first instruction, or offset 0 of a function.
    header: usize,
    /// Whether the header's first instruction is `ForIter`.
    for_iter: bool,
    /// Reachable instructions by offset, each with the offset of its successor in address order.
    instructions: BTreeMap<usize, (Ins, usize)>,
    /// Offsets that start a basic block.
    leaders: BTreeSet<usize>,
    /// Every variable the code loads or stores; a region's index here is its scratch index.
    slots: Vec<SlotRef>,
    /// Bit `i` set when `slots[i]` may be loaded before the code stores it.
    live_in: u64,
    /// Whether some path jumps back to the header.
    loops_to_header: bool,
    /// Whether the loop body has enough instructions native code can do itself to pay for
    /// the ones it would call the VM for, see [`site_cost`].
    work: bool,
    /// Offset of the last jump back to the header: the loop body ends there, and code after
    /// it is only translated until the first instruction native code cannot do itself.
    loop_end: usize,
    /// Whether the code holds a call or a backward jump, the work worth compiling a function for.
    calls_or_loops: bool,
}

impl Cfg {
    /// Explores the bytecode from `header`, tracking per instruction which variables may still
    /// hold their value from before the code was entered.
    fn discover(code: Bytecode<'_>, header: usize) -> Result<Self, Reject> {
        let mut cfg = Self {
            header,
            for_iter: matches!(decode(code, header).0, Ins::ForIter(_)),
            instructions: BTreeMap::new(),
            leaders: BTreeSet::from([header]),
            slots: Vec::new(),
            live_in: 0,
            loops_to_header: false,
            work: false,
            loop_end: 0,
            calls_or_loops: false,
        };
        // Per offset, the variables that may be unwritten there; absent means not reached yet.
        let mut unwritten: BTreeMap<usize, u64> = BTreeMap::new();
        let mut worklist = vec![(header, u64::MAX)];
        while let Some((ip, incoming)) = worklist.pop() {
            let mut mask = match unwritten.get(&ip) {
                Some(seen) if seen | incoming == *seen => continue,
                Some(seen) => seen | incoming,
                None => incoming,
            };
            unwritten.insert(ip, mask);
            let (ins, next) = decode(code, ip);
            if ins == Ins::Unsupported && super::debug_enabled() {
                eprintln!(
                    "jit: unsupported at {ip}: {:?}",
                    code.bytes.get(ip).and_then(|byte| Opcode::from_repr(*byte))
                );
            }
            cfg.instructions.insert(ip, (ins, next));
            if cfg.instructions.len() > MAX_INSTRUCTIONS {
                return Err("too many instructions");
            }
            match ins {
                Ins::Unsupported | Ins::Return => {}
                Ins::Jump(target) => {
                    if target == header {
                        cfg.loops_to_header = true;
                        cfg.loop_end = cfg.loop_end.max(ip);
                    }
                    cfg.calls_or_loops |= target <= ip;
                    cfg.leaders.insert(target);
                    worklist.push((target, mask));
                }
                Ins::JumpIf { target, .. } => {
                    cfg.leaders.extend([target, next]);
                    worklist.extend([(target, mask), (next, mask)]);
                }
                Ins::ForIter(target) => {
                    cfg.leaders.insert(target);
                    worklist.extend([(target, mask), (next, mask)]);
                }
                Ins::Load(slot) => {
                    cfg.live_in |= mask & (1 << cfg.slot_index(slot)?);
                    worklist.push((next, mask));
                }
                Ins::Store(slot) => {
                    mask &= !(1 << cfg.slot_index(slot)?);
                    worklist.push((next, mask));
                }
                _ => {
                    cfg.calls_or_loops |= matches!(ins, Ins::Call(_));
                    worklist.push((next, mask));
                }
            }
        }
        let (mut work, mut sites) = (0, 0);
        // A function entry has no loop: its range is empty.
        let body = header..cfg.loop_end.max(header) + 1;
        for (ins, _) in cfg.instructions.range(body).map(|(_, entry)| entry) {
            work += usize::from(ins.is_work());
            sites += usize::from(matches!(ins, Ins::Step | Ins::Const(_)));
        }
        cfg.work = work > 0 && work >= site_cost() * sites;
        Ok(cfg)
    }

    fn slot_index(&mut self, slot: SlotRef) -> Result<usize, Reject> {
        match self.slots.iter().position(|known| *known == slot) {
            Some(index) => Ok(index),
            None if self.slots.len() < 64 => {
                self.slots.push(slot);
                Ok(self.slots.len() - 1)
            }
            None => Err("more than 64 variables"),
        }
    }
}

/// The iterator kind native code advances itself for a region: a sequence of objects goes
/// through the VM, as do pairs the loop does not unpack at once.
fn native_iterator(request: &Request<'_>, cfg: &Cfg) -> Iterating {
    if request.kind != Kind::Loop || !cfg.for_iter {
        return Iterating::Other;
    }
    let after = |ip: usize| cfg.instructions.get(&ip).map(|(_, next)| *next);
    // The header is the loop's `ForIter`.
    let unpacked = after(cfg.header)
        .is_some_and(|ip| matches!(cfg.instructions.get(&ip), Some((Ins::Unpack(2), _))) && !cfg.leaders.contains(&ip));
    match request.iterator {
        Iterating::Sequence(None) => Iterating::Other,
        Iterating::Pairs(..) | Iterating::Lazy(..) | Iterating::Counted(_) if !unpacked => Iterating::Other,
        // Their items are read in place, which needs the layout of a `Value`.
        Iterating::Lazy(..) | Iterating::Counted(_) if value_layout().is_none() => Iterating::Other,
        other => other,
    }
}

/// What a `LoadGlobalCallable` pushed, when native code knows how to call it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Callee {
    Function(FunctionId),
    Range,
    Len,
    Ord,
    Builtin(Builtin),
}

/// A method native code can call on a value it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    /// `list.append`.
    Append,
    /// `dict.get`.
    Get,
    Strip,
    Lower,
    Split,
    Startswith,
    Endswith,
    /// A function of a module, with its result type and name.
    Module(Ty, StringId, Option<(Intrinsic, i64)>),
}

/// An operand-stack entry during translation.
#[derive(Debug, Clone)]
enum StackValue {
    /// The region's `for` iterator, which stays on the interpreter's stack.
    Iter,
    Value(Ty, Ssa),
    /// A `range` iterator that exists only as these three values.
    RangeIter {
        next: Ssa,
        step: Ssa,
        remaining: Ssa,
    },
    /// A `range` that exists only as these three values.
    Range {
        start: Ssa,
        stop: Ssa,
        step: Ssa,
    },
    /// The callee of a call being assembled, loaded from this global slot.
    Callable(Callee, u16),
    /// The target of a method call being assembled; the receiver is the entry below.
    Method(Method, StringId),
    /// A tuple that exists only as its items.
    Tuple(Rc<[Self]>),
    /// The list or tuple in this entry of the unit's slots.
    Sequence(usize),
    /// ASCII bytes borrowed from a string the interpreter keeps alive, or in the call's arena.
    Str {
        ptr: Ssa,
        len: Ssa,
    },
    /// A list of strings native code built: `count` `(address, length)` pairs at `ptr`.
    Strs {
        ptr: Ssa,
        count: Ssa,
    },
    /// An iterator over such a list: the address of the next pair and how many are left.
    StrsIter {
        next: Ssa,
        remaining: Ssa,
    },
    /// The result of a function with several return types: one of the types in the `types`
    /// set, with its [`type_tag`] and its value as 64 bits.
    Dynamic {
        types: u8,
        tag: Ssa,
        bits: Ssa,
    },
    /// A value on the interpreter's stack, where a [`Site`] left it. These are in the same
    /// order there as here.
    Obj,
    /// The value of this entry of the unit's slots, an [`SlotKind::Obj`] variable, read when used.
    Var(usize),
    /// This constant of the code, which native code cannot hold unboxed.
    Const(u16),
    /// Item `index` of the sequence in this entry of the unit's slots, itself a list or tuple
    /// whose items had type `ty`. It is only read once the next subscript uses it: an exit
    /// before that resumes at `resume`, the subscript that produced it.
    Item {
        slot: usize,
        index: Ssa,
        ty: Ty,
        resume: usize,
    },
}

impl StackValue {
    /// Whether this is a value native code can copy, reorder and put in a tuple.
    fn is_plain(&self) -> bool {
        matches!(
            self,
            Self::Value(..) | Self::Str { .. } | Self::Strs { .. } | Self::Var(_) | Self::Const(_)
        )
    }

    /// Whether this is an object native code only knows by where the VM keeps it.
    fn is_boxed(&self) -> bool {
        matches!(self, Self::Obj | Self::Var(_) | Self::Const(_))
    }

    /// The type a boxed operand is unboxed to when this is the other operand.
    fn natural_ty(&self) -> Option<Ty> {
        match self {
            Self::Value(ty @ (Ty::Int | Ty::Float), _) => Some(*ty),
            Self::Str { .. } => Some(Ty::Str),
            _ => None,
        }
    }
}

/// The shape of an operand-stack entry, which every predecessor of a block must agree on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StackTy {
    Iter,
    Value(Ty),
    RangeIter,
    Callable(Callee, u16),
    Method(Method, StringId),
    Sequence(usize),
    Dynamic(u8),
    Str,
    Strs,
    StrsIter,
    Obj,
    Var(usize),
    Const(u16),
}

/// How a variable is held in native code.
#[derive(Debug, Clone, Copy)]
struct SlotVar {
    ty: Ty,
    /// Index of the unit slot whose scratch words hold the variable, instead of registers.
    home: Option<usize>,
    value: Variable,
    /// A string's length.
    extra: Option<Variable>,
    /// Run-time "was assigned" flag, for a variable not known to be assigned at entry.
    flag: Option<Variable>,
}

/// A Python function compiled for native callers with these argument types.
#[derive(Debug, Clone, Copy)]
struct Direct {
    id: FuncId,
    /// The types it returns, as a set of [`type_bit`]s.
    ret: u8,
}

type DirectKey = (FunctionId, Vec<Ty>);

/// What failed attempts at a unit learned, so the next attempt does not repeat them.
#[derive(Default)]
struct Hints {
    /// Return types seen, as [`type_bit`]s, for calls translated before a return of their callee.
    returns: HashMap<DirectKey, u8>,
    /// Functions that cannot be compiled, which callers leave to the interpreter.
    rejected: HashMap<DirectKey, Reject>,
    /// Stack entries, by function, block and depth, that reach a block with different types
    /// on different paths, with the set of those types.
    widen: HashMap<(Option<DirectKey>, usize, usize), u8>,
    /// The region has sites, so its typed globals live in `scratch`, where the VM can read
    /// and replace them if a site runs Python code.
    home_globals: bool,
    /// Variables of the region that hold values of several types and so stay in the frame.
    obj_slots: HashSet<SlotRef>,
}

/// One compile: the module, the slots its code reads from `scratch`, and its exits.
struct Unit<'a> {
    request: &'a Request<'a>,
    module: JITModule,
    slots: Vec<SlotInfo>,
    /// How many of `slots` belong to the region and are loaded into registers at entry.
    region_slots: usize,
    /// The local index a region's code uses for the bottom of its operand stack.
    stack_local: usize,
    exits: Vec<Exit>,
    sites: Vec<Site>,
    /// What each region slot held when the unit was compiled.
    observed: Vec<Observed>,
    /// Instructions translated to native work rather than to a site or an exit.
    native_ops: usize,
    direct: HashMap<DirectKey, Direct>,
    hints: Hints,
}

impl<'a> Unit<'a> {
    /// Makes one attempt at the request, returning the hints for the next one with the result.
    fn compile(request: &'a Request<'a>, hints: Hints) -> (Result<Compiled, Reject>, Hints) {
        let (isa, cfg) = match (host_isa(), Self::discover(request)) {
            (Ok(isa), Ok(cfg)) => (isa, cfg),
            (Err(reason), _) | (_, Err(reason)) => return (Err(reason), hints),
        };
        let module = JITModule::new(JITBuilder::with_isa(isa, default_libcall_names()));
        let mut unit = Unit {
            request,
            module,
            slots: Vec::new(),
            region_slots: 0,
            stack_local: usize::MAX,
            exits: Vec::new(),
            sites: Vec::new(),
            observed: Vec::new(),
            native_ops: 0,
            direct: HashMap::new(),
            hints,
        };
        let iterator = native_iterator(request, &cfg);
        match unit.entry(cfg) {
            Ok(func) => {
                let containers = (0..unit.slots.len())
                    .filter(|index| matches!(unit.slots[*index].kind, SlotKind::Sequence | SlotKind::Dict))
                    .collect();
                let stats = super::debug_enabled().then(|| Box::new(Stats::new(request, &unit.exits, &unit.sites)));
                let compiled = Compiled {
                    func,
                    stats,
                    containers,
                    slots: unit.slots,
                    exits: unit.exits,
                    sites: unit.sites,
                    iterator,
                    function_entry: matches!(request.kind, Kind::Function(_)),
                    module: Some(unit.module),
                };
                (Ok(compiled), unit.hints)
            }
            Err(reason) => (Err(reason), unit.hints),
        }
    }

    /// Explores the request's bytecode and rejects what cannot pay for a Cranelift compile.
    fn discover(request: &Request<'_>) -> Result<Cfg, Reject> {
        let cfg = Cfg::discover(Bytecode::of(request.code, request.interns), request.header)?;
        if super::debug_enabled() {
            eprintln!(
                "jit: {:?} at {}: slots {:?}, live-in {:#b}",
                request.kind, request.header, cfg.slots, cfg.live_in
            );
            for (ip, (ins, _)) in &cfg.instructions {
                let opcode = request
                    .code
                    .bytecode()
                    .get(*ip)
                    .and_then(|byte| Opcode::from_repr(*byte));
                eprintln!("jit:   {ip:4} {ins:?} ({opcode:?})");
            }
        }
        match request.kind {
            Kind::Loop if !cfg.loops_to_header => Err("no path back to the loop header"),
            Kind::Function(_) if !cfg.calls_or_loops => Err("function has no call or loop"),
            _ => Ok(cfg),
        }
    }

    /// Defines the function the VM calls and everything it calls, and returns its address.
    fn entry(&mut self, cfg: Cfg) -> Result<unsafe extern "C" fn(*mut i64) -> i64, Reject> {
        if self.module.target_config().pointer_type() != I64 {
            return Err("only 64-bit hosts are supported");
        }
        let mut ctx = self.module.make_context();
        ctx.func.signature.params.push(AbiParam::new(I64));
        ctx.func.signature.returns.push(AbiParam::new(I64));
        let entry = self
            .module
            .declare_function("entry", Linkage::Local, &ctx.func.signature)
            .map_err(|_| "cranelift declare failed")?;
        ctx.func.name = UserFuncName::user(0, entry.as_u32());
        match self.request.kind {
            Kind::Loop => self.region(&mut ctx, cfg)?,
            Kind::Function(function) => self.function_entry(&mut ctx, function, &cfg)?,
        }
        self.define(entry, &mut ctx)?;
        self.module
            .finalize_definitions()
            .map_err(|_| "cranelift finalize failed")?;
        let pointer = self.module.get_finalized_function(entry);
        // SAFETY: `pointer` is the entry of the function defined above, whose Cranelift signature
        // is one pointer argument and one `i64` result in the platform C calling convention.
        Ok(unsafe { mem::transmute::<*const u8, unsafe extern "C" fn(*mut i64) -> i64>(pointer) })
    }

    fn define(&mut self, id: FuncId, ctx: &mut Context) -> Result<(), Reject> {
        if super::debug_enabled() {
            eprintln!("{}", ctx.func.display());
        }
        self.module
            .define_function(id, ctx)
            .map_err(|_| "cranelift codegen failed")
    }

    /// Translates a loop region into the entry function.
    fn region(&mut self, ctx: &mut Context, cfg: Cfg) -> Result<(), Reject> {
        let observe = self.request.observe;
        for (index, slot) in cfg.slots.iter().enumerate() {
            // Only a typed live-in variable is known at entry; the rest take their first store's type.
            let live_in = cfg.live_in & (1 << index) != 0;
            let observed = observe(Query::Slot(*slot));
            let (kind, elem) = match observed {
                _ if self.hints.obj_slots.contains(slot) => (SlotKind::Obj, None),
                Observed::Typed(ty) if live_in => (SlotKind::Typed(ty), None),
                Observed::Sequence(elem) | Observed::List(elem) if live_in => (SlotKind::Sequence, elem),
                Observed::Dict(elem) if live_in => (SlotKind::Dict, elem),
                Observed::Object if live_in => (SlotKind::Obj, None),
                _ => (SlotKind::Pending, None),
            };
            let list = matches!(observed, Observed::List(_));
            self.observed.push(observed);
            self.slots.push(SlotInfo {
                slot: *slot,
                kind,
                live_in: live_in && kind != SlotKind::Pending,
                stored: false,
                pinned: false,
                elem,
                list: live_in && list,
                bundled: false,
            });
        }
        self.region_slots = cfg.slots.len();
        // A `for` loop's iterator is the first value of the region's stack.
        self.stack_local = self.request.stack_top.saturating_sub(usize::from(cfg.for_iter));
        let mut builder_ctx = FunctionBuilderContext::new();
        let fb = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
        let mode = Mode::Region {
            iterator: native_iterator(self.request, &cfg),
            live_in: cfg.live_in,
        };
        let translator = Translator::new(self, fb, cfg, mode);
        let back_edges = translator.translate()?;
        if back_edges == 0 {
            Err("no iteration can complete natively")
        } else if self.sites.len() * site_cost() > self.native_ops {
            // A site costs several interpreted instructions, so a loop made mostly of them
            // runs slower natively than in the interpreter.
            Err("too little of the loop runs natively")
        } else {
            Ok(())
        }
    }

    /// Fills the entry function for a call of `function`: run its direct form on the frame's
    /// arguments, then leave at a `ReturnValue` with the result, or at the body's start if it bailed.
    fn function_entry(&mut self, ctx: &mut Context, function: FunctionId, cfg: &Cfg) -> Result<(), Reject> {
        let request = self.request;
        let Some(ExactPositionalCall::Sync(params)) = request.interns.get_function(function).exact_positional_call()
        else {
            return Err("function needs argument binding");
        };
        let mut types = Vec::with_capacity(params);
        for index in 0..params {
            let slot = SlotRef::Local(u16::try_from(index).map_err(|_| "too many parameters")?);
            let ty = match (request.observe)(Query::Slot(slot)) {
                Observed::Typed(ty) if ty != Ty::Str => ty,
                _ => return Err("argument is not an int, float, bool or None"),
            };
            types.push(ty);
            self.slots.push(SlotInfo {
                slot,
                kind: SlotKind::Typed(ty),
                live_in: true,
                stored: false,
                pinned: false,
                elem: None,
                list: false,
                bundled: false,
            });
        }
        let direct = self.direct(function, &types)?;
        let returns = cfg
            .instructions
            .iter()
            .find(|(_, (ins, _))| *ins == Ins::Return)
            .map(|(ip, _)| *ip)
            .ok_or("function has no reachable return")?;

        let mut builder_ctx = FunctionBuilderContext::new();
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
        let entry = fb.create_block();
        fb.append_block_params_for_function_params(entry);
        fb.switch_to_block(entry);
        let scratch = fb.block_params(entry)[0];
        let depth = fb.ins().iconst(I64, 1);
        let mut args = vec![scratch, depth];
        for (index, ty) in types.iter().enumerate() {
            let word = Compiled::slot_word(index);
            args.push(load_word(&mut fb, scratch, *ty, word));
        }
        let callee = self.module.declare_func_in_func(direct.id, fb.func);
        let call = fb.ins().call(callee, &args);
        let (tag, bits) = (fb.inst_results(call)[0], fb.inst_results(call)[1]);
        let bailed = fb.create_block();
        let returned = fb.create_block();
        let failed = fb.ins().icmp_imm_s(IntCC::Equal, tag, BAILED);
        fb.ins().brif(failed, bailed, &[], returned, &[]);

        // Exit `BAIL_EXIT`: nothing happened, so the interpreter runs the body from its start.
        fb.switch_to_block(bailed);
        self.exits.push(Exit {
            resume: request.header,
            stack: Vec::new(),
        });
        let exit = fb.ins().iconst(I64, 0);
        fb.ins().return_(&[exit]);

        fb.switch_to_block(returned);
        store_word(&mut fb, scratch, Ty::Int, tag, Compiled::EXIT_STACK);
        store_word(&mut fb, scratch, Ty::Int, bits, Compiled::EXIT_STACK + 1);
        self.exits.push(Exit {
            resume: returns,
            stack: vec![Materialize::Dynamic],
        });
        let exit = fb.ins().iconst(I64, 1);
        fb.ins().return_(&[exit]);
        fb.seal_all_blocks();
        fb.finalize(self.module.target_config());
        Ok(())
    }

    /// Returns the direct form of `function` for these argument types, translating it first if
    /// this unit has not yet.
    fn direct(&mut self, function: FunctionId, types: &[Ty]) -> Result<Direct, Reject> {
        let key = (function, types.to_vec());
        if let Some(direct) = self.direct.get(&key) {
            return Ok(*direct);
        }
        if self.direct.len() >= MAX_DIRECT_FUNCTIONS {
            return Err("too many functions in one unit");
        }
        if let Some(reason) = self.hints.rejected.get(&key) {
            return Err(reason);
        }
        let python = self.request.interns.get_function(function);
        if python.exact_positional_call() != Some(ExactPositionalCall::Sync(types.len())) {
            return Err("call needs argument binding");
        }
        let cfg = Cfg::discover(Bytecode::of(&python.code, self.request.interns), 0)?;
        // A recursive call is translated before the function's returns: guess, and retry the
        // whole unit if a return disagrees.
        let ret = self.hints.returns.get(&key).copied().unwrap_or(type_bit(Ty::Int));
        let mut signature = self.module.make_signature();
        signature.params.extend([AbiParam::new(I64), AbiParam::new(I64)]);
        signature
            .params
            .extend(types.iter().map(|ty| AbiParam::new(cranelift_type(*ty))));
        signature.returns.extend([AbiParam::new(I64), AbiParam::new(I64)]);
        let name = format!("f{}_{}", function.index(), self.direct.len());
        let id = self
            .module
            .declare_function(&name, Linkage::Local, &signature)
            .map_err(|_| "cranelift declare failed")?;
        let direct = Direct { id, ret };
        self.direct.insert(key.clone(), direct);

        let mut ctx = self.module.make_context();
        ctx.func.signature = signature;
        ctx.func.name = UserFuncName::user(0, id.as_u32());
        let mut builder_ctx = FunctionBuilderContext::new();
        let fb = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
        let mode = Mode::Direct {
            key: key.clone(),
            ret,
            params: types.to_vec(),
        };
        let translated = Translator::new(self, fb, cfg, mode).translate();
        match translated.and_then(|_| self.define(id, &mut ctx)) {
            Ok(()) => Ok(direct),
            Err(RETRY) => Err(RETRY),
            // Other functions may already call the declaration: start the unit again without it.
            Err(reason) => {
                self.hints.rejected.insert(key, reason);
                Err(RETRY)
            }
        }
    }

    /// Returns the scratch index of a global that native code requires to be `kind` at entry.
    ///
    /// `None` when the unit already treats the slot differently, or holds it in a register.
    fn guarded_global(&mut self, slot: u16, kind: SlotKind, pin: bool) -> Option<usize> {
        self.guarded(SlotRef::Global(slot), kind, pin)
    }

    /// [`Self::guarded_global`] for any variable or constant.
    fn guarded(&mut self, slot: SlotRef, kind: SlotKind, pin: bool) -> Option<usize> {
        if let Some(index) = self.slots.iter().position(|info| info.slot == slot) {
            let info = &mut self.slots[index];
            let usable = info.kind == kind && info.live_in && !(pin && info.stored);
            info.pinned |= pin && usable;
            usable.then_some(index)
        } else {
            self.slots.push(SlotInfo {
                slot,
                kind,
                live_in: true,
                stored: false,
                pinned: pin,
                elem: None,
                list: false,
                bundled: false,
            });
            Some(self.slots.len() - 1)
        }
    }
}

/// Which kind of function a [`Translator`] is filling.
#[derive(Debug, Clone)]
enum Mode {
    /// A loop region entered from the VM, with exits.
    Region {
        /// What the loop's iterator, on the interpreter's stack below everything else, iterates.
        iterator: Iterating,
        /// Bit per region slot: may be read before the region writes it.
        live_in: u64,
    },
    /// A whole Python function called from native code, which bails instead of exiting.
    Direct { key: DirectKey, ret: u8, params: Vec<Ty> },
}

struct Translator<'u, 'a, 'f> {
    unit: &'u mut Unit<'a>,
    fb: FunctionBuilder<'f>,
    cfg: Cfg,
    mode: Mode,
    scratch: Ssa,
    /// The direct function being translated, `None` in a region: the scope of block offsets.
    ctx: Option<DirectKey>,
    /// Native call depth of this function; the constant 0 in a region.
    depth: Ssa,
    /// Region: the block that copies registers back to `scratch`. Direct: the bail block.
    leave_block: Block,
    /// Region only: index of the exit the shared exit block returns.
    exit_index: Variable,
    fuel: Variable,
    iter_next: Variable,
    iter_remaining: Variable,
    iter_step: Variable,
    slot_vars: HashMap<SlotRef, SlotVar>,
    /// Variables known to be assigned at this point of the current block.
    assigned_here: HashSet<SlotRef>,
    blocks: BTreeMap<usize, Block>,
    edges: BTreeMap<usize, Vec<StackTy>>,
    /// Leaders whose block has been translated, so a backward jump may target them.
    translated: BTreeSet<usize>,
    /// Variables carrying operand-stack entries across block boundaries, by depth and role.
    stack_vars: HashMap<(usize, u8), Variable>,
    /// `None` in dead code, between an unconditional exit or jump and the next reached leader.
    stack: Option<Vec<StackValue>>,
    /// Offset and operand stack at the start of the instruction being translated, which is
    /// where a guard inside it resumes.
    ins_ip: usize,
    ins_stack: Vec<StackValue>,
    /// Back-edges to the header translated so far.
    back_edges: usize,
    /// How the VM can run the instruction being translated, until native code or a site does.
    step_effect: Option<Effect>,
    /// Set while only the shape of a stack value is wanted, so `materialize` stores no words.
    dry: bool,
}

impl<'u, 'a, 'f> Translator<'u, 'a, 'f> {
    fn new(unit: &'u mut Unit<'a>, mut fb: FunctionBuilder<'f>, cfg: Cfg, mode: Mode) -> Self {
        let entry = fb.create_block();
        fb.append_block_params_for_function_params(entry);
        fb.switch_to_block(entry);
        let scratch = fb.block_params(entry)[0];
        let depth = match mode {
            Mode::Region { .. } => fb.ins().iconst(I64, 0),
            Mode::Direct { .. } => fb.block_params(entry)[1],
        };
        let leave_block = fb.create_block();
        fb.set_cold_block(leave_block);
        let ctx = match &mode {
            Mode::Region { .. } => None,
            Mode::Direct { key, .. } => Some(key.clone()),
        };
        Self {
            ctx,
            unit,
            exit_index: fb.declare_var(I64),
            fuel: fb.declare_var(I64),
            iter_next: fb.declare_var(I64),
            iter_remaining: fb.declare_var(I64),
            iter_step: fb.declare_var(I64),
            fb,
            cfg,
            mode,
            scratch,
            depth,
            leave_block,
            slot_vars: HashMap::new(),
            assigned_here: HashSet::new(),
            blocks: BTreeMap::new(),
            edges: BTreeMap::new(),
            translated: BTreeSet::new(),
            stack_vars: HashMap::new(),
            stack: None,
            ins_ip: 0,
            ins_stack: Vec::new(),
            back_edges: 0,
            step_effect: None,
            dry: false,
        }
    }

    /// Fills the function and returns how many back-edges to the header it holds.
    fn translate(mut self) -> Result<usize, Reject> {
        self.prologue()?;
        self.body()?;
        self.epilogue();
        self.fb.seal_all_blocks();
        let config = self.unit.module.target_config();
        self.fb.finalize(config);
        Ok(self.back_edges)
    }

    /// Fills the entry block, then enters the header.
    fn prologue(&mut self) -> Result<(), Reject> {
        let stack = match self.mode.clone() {
            Mode::Region { iterator, .. } => {
                for (var, index) in [
                    (self.fuel, Compiled::FUEL),
                    (self.iter_next, Compiled::ITER_NEXT),
                    (self.iter_remaining, Compiled::ITER_REMAINING),
                    (self.iter_step, Compiled::ITER_STEP),
                ] {
                    let value = load_word(&mut self.fb, self.scratch, Ty::Int, index);
                    self.fb.def_var(var, value);
                }
                for index in 0..self.unit.region_slots {
                    let info = self.unit.slots[index];
                    if let (true, SlotKind::Typed(ty)) = (info.live_in, info.kind) {
                        let word = Compiled::slot_word(index);
                        let home = self.homed(info.slot).then_some(index);
                        let var = self.fb.declare_var(cranelift_type(ty));
                        if home.is_none() {
                            let value = load_word(&mut self.fb, self.scratch, ty, word);
                            self.fb.def_var(var, value);
                        }
                        let extra = (ty == Ty::Str).then(|| {
                            let var = self.fb.declare_var(I64);
                            if home.is_none() {
                                let len = load_word(&mut self.fb, self.scratch, Ty::Int, word + 2);
                                self.fb.def_var(var, len);
                            }
                            var
                        });
                        self.slot_vars.insert(
                            info.slot,
                            SlotVar {
                                ty,
                                home,
                                value: var,
                                extra,
                                flag: None,
                            },
                        );
                    }
                }
                let _ = iterator;
                if self.cfg.for_iter {
                    vec![StackValue::Iter]
                } else {
                    Vec::new()
                }
            }
            Mode::Direct { params, .. } => {
                let entry = self.fb.current_block().expect("prologue runs in the entry block");
                for (index, ty) in params.iter().enumerate() {
                    let value = self.fb.block_params(entry)[2 + index];
                    let var = self.fb.declare_var(cranelift_type(*ty));
                    self.fb.def_var(var, value);
                    let slot = SlotRef::Local(u16::try_from(index).map_err(|_| "too many parameters")?);
                    self.slot_vars.insert(
                        slot,
                        SlotVar {
                            ty: *ty,
                            home: None,
                            value: var,
                            extra: None,
                            flag: None,
                        },
                    );
                }
                // Bail rather than recurse past the limit; the interpreter raises RecursionError.
                let limit = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::DEPTH_LIMIT);
                let too_deep = self.fb.ins().icmp(IntCC::SignedGreaterThanOrEqual, self.depth, limit);
                self.branch_to_leave(too_deep);
                self.poll();
                Vec::new()
            }
        };
        // The code may hold instructions at lower addresses than its header (an enclosing
        // loop), so enter the header explicitly rather than falling into the first block.
        self.stack = Some(stack);
        let header = self.edge(self.cfg.header)?;
        self.fb.ins().jump(header, &[]);
        self.stack = None;
        Ok(())
    }

    /// Translates every reachable instruction once, in address order.
    fn body(&mut self) -> Result<(), Reject> {
        let instructions: Vec<_> = self.cfg.instructions.iter().map(|(ip, ins)| (*ip, *ins)).collect();
        for (ip, (ins, next)) in instructions {
            if self.cfg.leaders.contains(&ip) {
                self.start_block(ip)?;
            }
            let Some(stack) = &self.stack else { continue };
            self.ins_ip = ip;
            self.ins_stack.clone_from(stack);
            self.step_effect = match self.mode {
                Mode::Region { .. } => step_effect(Bytecode::of(self.unit.request.code, self.unit.request.interns), ip),
                Mode::Direct { .. } => None,
            };
            self.instruction(ip, ins, next)?;
            // Still set: neither a site nor the interpreter was asked to run the instruction.
            if ins.is_work() && self.step_effect.is_some() {
                self.unit.native_ops += 1;
            }
            // Falling off the reachable instructions can only follow an exit or a jump.
            if self.stack.is_some() && !self.cfg.instructions.contains_key(&next) {
                return Err("control falls out of the translated code");
            }
        }
        if self.stack.is_some() {
            Err("code does not end in an exit")
        } else {
            Ok(())
        }
    }

    /// Fills the block every exit or bail goes through.
    fn epilogue(&mut self) {
        self.fb.switch_to_block(self.leave_block);
        match &self.mode {
            Mode::Region { .. } => {
                for (var, index) in [
                    (self.fuel, Compiled::FUEL),
                    (self.iter_next, Compiled::ITER_NEXT),
                    (self.iter_remaining, Compiled::ITER_REMAINING),
                ] {
                    let value = self.fb.use_var(var);
                    store_word(&mut self.fb, self.scratch, Ty::Int, value, index);
                }
                for index in 0..self.unit.region_slots {
                    let info = self.unit.slots[index];
                    if let (true, Some(var)) = (info.stored, self.slot_vars.get(&info.slot).copied())
                        && var.home.is_none()
                    {
                        let word = Compiled::slot_word(index);
                        let value = self.fb.use_var(var.value);
                        store_word(&mut self.fb, self.scratch, var.ty, value, word);
                        if let Some(extra) = var.extra {
                            let len = self.fb.use_var(extra);
                            store_word(&mut self.fb, self.scratch, Ty::Int, len, word + 2);
                        }
                        if let Some(flag) = var.flag {
                            let flag = self.fb.use_var(flag);
                            store_word(&mut self.fb, self.scratch, Ty::Bool, flag, word + 1);
                        }
                    }
                }
                let exit = self.fb.use_var(self.exit_index);
                self.fb.ins().return_(&[exit]);
            }
            Mode::Direct { .. } => {
                let tag = self.fb.ins().iconst(I64, BAILED);
                let bits = self.fb.ins().iconst(I64, 0);
                self.fb.ins().return_(&[tag, bits]);
            }
        }
    }

    /// Ends the current block, if live, with a jump to the leader at `ip`, then continues in
    /// that leader's block with the stack its predecessors agreed on.
    fn start_block(&mut self, ip: usize) -> Result<(), Reject> {
        if self.stack.is_some() {
            let block = self.edge(ip)?;
            self.fb.ins().jump(block, &[]);
        }
        self.assigned_here.clear();
        self.stack = match self.edges.get(&ip).cloned() {
            Some(edge) => {
                let block = self.block(ip);
                self.fb.switch_to_block(block);
                self.translated.insert(ip);
                let mut stack = Vec::with_capacity(edge.len());
                for (depth, ty) in edge.iter().enumerate() {
                    stack.push(match *ty {
                        StackTy::Iter => StackValue::Iter,
                        StackTy::Sequence(index) => StackValue::Sequence(index),
                        StackTy::Str | StackTy::Strs | StackTy::StrsIter => {
                            let [first, second] = [1, 2].map(|role| {
                                let var = self.stack_var(depth, role, I64);
                                self.fb.use_var(var)
                            });
                            match *ty {
                                StackTy::Str => StackValue::Str {
                                    ptr: first,
                                    len: second,
                                },
                                StackTy::Strs => StackValue::Strs {
                                    ptr: first,
                                    count: second,
                                },
                                _ => StackValue::StrsIter {
                                    next: first,
                                    remaining: second,
                                },
                            }
                        }
                        StackTy::Dynamic(types) => {
                            let [tag, bits] = [1, 2].map(|role| {
                                let var = self.stack_var(depth, role, I64);
                                self.fb.use_var(var)
                            });
                            StackValue::Dynamic { types, tag, bits }
                        }
                        StackTy::Callable(callee, slot) => StackValue::Callable(callee, slot),
                        StackTy::Method(method, name) => StackValue::Method(method, name),
                        StackTy::Obj => StackValue::Obj,
                        StackTy::Var(index) => StackValue::Var(index),
                        StackTy::Const(index) => StackValue::Const(index),
                        StackTy::Value(ty) => {
                            let var = self.stack_var(depth, 0, cranelift_type(ty));
                            StackValue::Value(ty, self.fb.use_var(var))
                        }
                        StackTy::RangeIter => {
                            let [next, step, remaining] = [1, 2, 3].map(|role| {
                                let var = self.stack_var(depth, role, I64);
                                self.fb.use_var(var)
                            });
                            StackValue::RangeIter { next, step, remaining }
                        }
                    });
                }
                Some(stack)
            }
            // Only reachable through code the translator turned into an exit.
            None => None,
        };
        Ok(())
    }

    fn instruction(&mut self, ip: usize, ins: Ins, next: usize) -> Result<(), Reject> {
        // Only tests against `None` and of truth work on a value of several possible types.
        let operands = match ins {
            Ins::Dup | Ins::Store(_) | Ins::Neg | Ins::Pos | Ins::Invert | Ins::ListAppend(_) => 1,
            Ins::Dup2 | Ins::Rot2 | Ins::Binary(_) | Ins::Subscript => 2,
            Ins::Rot3 | Ins::StoreSubscript => 3,
            Ins::Lift(below) => below + 1,
            Ins::Call(count) | Ins::BuildTuple(count) | Ins::CallMethod(count) | Ins::CallAttr(_, count) => count,
            _ => 0,
        };
        if !self.narrow(operands)? {
            return Ok(());
        }
        match ins {
            Ins::Nop => {}
            Ins::Pos => {
                if !matches!(self.top()?, StackValue::Value(Ty::Int | Ty::Float, _)) {
                    self.leave()?;
                }
            }
            Ins::Pop => match self.top()? {
                // `break` pops the region's iterator; the interpreter must do that.
                StackValue::Iter => self.exit_here()?,
                StackValue::Obj => self.leave()?,
                _ => {
                    self.pop()?;
                }
            },
            Ins::Dup => match self.top()? {
                top if top.is_plain() => self.push(top),
                _ => self.leave()?,
            },
            Ins::Dup2 => match &self.live()?[..] {
                [.., first, second]
                    if [first, second]
                        .iter()
                        .all(|value| matches!(value, StackValue::Value(..) | StackValue::Sequence(_))) =>
                {
                    let pair = [first.clone(), second.clone()];
                    self.live()?.extend(pair);
                }
                _ => self.leave()?,
            },
            Ins::Rot2 | Ins::Rot3 => {
                let count = if ins == Ins::Rot2 { 2 } else { 3 };
                let stack = self.live()?;
                let start = stack.len().checked_sub(count).ok_or("stack underflow")?;
                // Values on the interpreter's stack keep their order there if only one moves.
                let on_stack = stack[start..]
                    .iter()
                    .filter(|value| matches!(value, StackValue::Obj))
                    .count();
                if on_stack <= 1
                    && stack[start..]
                        .iter()
                        .all(|value| value.is_plain() || matches!(value, StackValue::Obj | StackValue::Sequence(_)))
                {
                    stack[start..].rotate_right(1);
                } else {
                    self.leave()?;
                }
            }
            Ins::Int(value) => {
                let value = self.fb.ins().iconst(I64, value);
                self.push(StackValue::Value(Ty::Int, value));
            }
            Ins::Float(value) => {
                let value = self.fb.ins().f64const(value);
                self.push(StackValue::Value(Ty::Float, value));
            }
            Ins::Bool(value) => {
                let value = self.fb.ins().iconst(I8, i64::from(value));
                self.push(StackValue::Value(Ty::Bool, value));
            }
            Ins::None => {
                let value = zero(&mut self.fb, Ty::None);
                self.push(StackValue::Value(Ty::None, value));
            }
            Ins::Str(constant) => {
                let slot = SlotRef::Const(self.ctx.as_ref().map(|key| key.0), constant);
                match (self.borrowed_str(slot), &self.mode) {
                    (Some(value), _) => self.push(value),
                    (None, Mode::Region { .. }) if self.in_loop() => self.push(StackValue::Const(constant)),
                    (None, _) => self.exit_here()?,
                }
            }
            Ins::Const(constant) => match self.mode {
                Mode::Region { .. } if self.in_loop() => self.push(StackValue::Const(constant)),
                _ => self.exit_here()?,
            },
            Ins::Step => self.leave()?,
            Ins::Load(SlotRef::Local(local)) if self.stack_index(local).is_some() => {
                // A comprehension variable: a copy of a value already on the operand stack.
                let index = self.stack_index(local).unwrap_or_default();
                match self.live()?.get(index).cloned() {
                    Some(value) if value.is_plain() => self.push(value),
                    _ => self.leave()?,
                }
            }
            Ins::ListAppend(depth) => self.list_append(depth)?,
            Ins::Lift(below) => {
                let stack = self.live()?;
                match stack.len().checked_sub(below + 1) {
                    Some(start) if stack[start..].iter().all(StackValue::is_plain) => stack[start..].rotate_left(1),
                    _ => self.leave()?,
                }
            }
            Ins::Load(slot) => self.load(slot)?,
            Ins::Store(slot) => self.store(slot)?,
            Ins::Callable(slot, name) => self.callable(slot, name)?,
            Ins::Call(args) => self.call(args)?,
            Ins::Method(name) => self.method(name)?,
            Ins::CallMethod(args) => self.call_method(args)?,
            Ins::CallAttr(name, args) => self.call_attr(name, args)?,
            Ins::BuildTuple(count) => {
                let stack = self.live()?;
                let start = stack.len().checked_sub(count).ok_or("stack underflow")?;
                // A tuple holds its items' values, so not a variable that may be stored to.
                if stack[start..]
                    .iter()
                    .all(|value| value.is_plain() && !matches!(value, StackValue::Var(_)))
                {
                    let items: Rc<[StackValue]> = stack.drain(start..).collect();
                    self.push(StackValue::Tuple(items));
                } else {
                    self.leave()?;
                }
            }
            Ins::Unpack(count) => match self.top()? {
                StackValue::Tuple(items) if items.len() == count => {
                    self.pop()?;
                    // The first item ends up on top.
                    for item in items.iter().rev() {
                        self.push(item.clone());
                    }
                }
                _ => self.leave()?,
            },
            Ins::GetIter => self.get_iter()?,
            Ins::Subscript => self.subscript()?,
            Ins::Ord => match self.top()? {
                StackValue::Str { ptr, len } => {
                    let code = self.ord(ptr, len)?;
                    self.pop()?;
                    self.push(StackValue::Value(Ty::Int, code));
                }
                _ => self.leave()?,
            },
            Ins::Len => match self.top()? {
                StackValue::Sequence(index) => {
                    self.pop()?;
                    let len = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::slot_word(index) + 1);
                    self.push(StackValue::Value(Ty::Int, len));
                }
                StackValue::Str { len, .. } | StackValue::Strs { count: len, .. } => {
                    self.pop()?;
                    self.push(StackValue::Value(Ty::Int, len));
                }
                _ => self.leave()?,
            },
            Ins::IntOf => self.int_of()?,
            Ins::StoreSubscript => self.store_subscript()?,
            Ins::Return => self.return_value()?,
            Ins::Binary(op) => self.binary(op)?,
            Ins::Compare(op) => self.compare(op)?,
            Ins::Not | Ins::ToBool => match self.top_truth()? {
                Some(truth) => {
                    self.pop()?;
                    let result = if ins == Ins::Not {
                        self.fb.ins().bxor_imm_s(truth, 1)
                    } else {
                        truth
                    };
                    self.push(StackValue::Value(Ty::Bool, result));
                }
                None => self.leave()?,
            },
            Ins::Neg => match self.top()? {
                StackValue::Value(Ty::Int, value) => {
                    // `-i64::MIN` is a long int.
                    let overflow = self.fb.ins().icmp_imm_s(IntCC::Equal, value, i64::MIN);
                    self.guard(overflow)?;
                    self.pop()?;
                    let negated = self.fb.ins().ineg(value);
                    self.push(StackValue::Value(Ty::Int, negated));
                }
                StackValue::Value(Ty::Float, value) => {
                    self.pop()?;
                    let negated = self.fb.ins().fneg(value);
                    self.push(StackValue::Value(Ty::Float, negated));
                }
                _ => self.leave()?,
            },
            Ins::Invert => match self.top()? {
                StackValue::Value(Ty::Int, value) => {
                    self.pop()?;
                    let inverted = self.fb.ins().bnot(value);
                    self.push(StackValue::Value(Ty::Int, inverted));
                }
                _ => self.leave()?,
            },
            Ins::Jump(target) => self.jump(ip, target)?,
            Ins::JumpIf { when, keep, target } => self.jump_if(ip, when, keep, target, next)?,
            Ins::ForIter(target) => self.for_iter(target)?,
            Ins::Unsupported => self.exit_here()?,
        }
        Ok(())
    }

    fn load(&mut self, slot: SlotRef) -> Result<(), Reject> {
        if matches!(self.mode, Mode::Region { .. })
            && let Some(index) = self.unit.slots[..self.unit.region_slots]
                .iter()
                .position(|info| info.slot == slot && matches!(info.kind, SlotKind::Sequence | SlotKind::Dict))
        {
            self.push(StackValue::Sequence(index));
            return Ok(());
        }
        if let (Mode::Region { live_in, .. }, Some(index)) = (&self.mode, self.region_slot(slot)) {
            let info = &mut self.unit.slots[index];
            // Read before its first store in address order, though always assigned by then:
            // its type is not known here, so it stays in the frame.
            if info.kind == SlotKind::Pending && live_in & (1 << index) == 0 && !info.pinned {
                info.kind = SlotKind::Obj;
            }
            if info.kind == SlotKind::Obj {
                if !self.in_loop() {
                    return self.exit_here();
                }
                self.push(StackValue::Var(index));
                return Ok(());
            }
        }
        if let (Mode::Direct { .. }, SlotRef::Global(global)) = (&self.mode, slot) {
            // A direct function has no entry of its own to copy globals in at, and cannot
            // change them, so it reads the copy the VM checked and put in `scratch`.
            return match (self.unit.request.observe)(Query::Slot(slot)) {
                Observed::Typed(Ty::Str) => match self.borrowed_str(slot) {
                    Some(value) => {
                        self.push(value);
                        Ok(())
                    }
                    None => self.leave(),
                },
                Observed::Typed(ty) => match self.unit.guarded_global(global, SlotKind::Typed(ty), true) {
                    Some(index) => {
                        let value = load_word(&mut self.fb, self.scratch, ty, Compiled::slot_word(index));
                        self.push(StackValue::Value(ty, value));
                        Ok(())
                    }
                    None => self.leave(),
                },
                observed @ (Observed::Sequence(elem) | Observed::List(elem) | Observed::Dict(elem)) => {
                    let kind = if matches!(observed, Observed::Dict(_)) {
                        SlotKind::Dict
                    } else {
                        SlotKind::Sequence
                    };
                    match self.unit.guarded_global(global, kind, true) {
                        Some(index) => {
                            self.unit.slots[index].elem = elem;
                            self.unit.slots[index].list = matches!(observed, Observed::List(_));
                            self.push(StackValue::Sequence(index));
                            Ok(())
                        }
                        None => self.leave(),
                    }
                }
                // A module, when the next instruction calls one of its functions natively.
                Observed::Object if self.module_call_follows(slot) => {
                    match self.unit.guarded_global(global, SlotKind::Obj, true) {
                        Some(index) => {
                            self.push(StackValue::Var(index));
                            Ok(())
                        }
                        None => self.leave(),
                    }
                }
                _ => self.leave(),
            };
        }
        match self.slot_vars.get(&slot).copied() {
            Some(var) => {
                if var.flag.is_some() && !self.assigned_here.contains(&slot) {
                    // Not assigned on this path: the interpreter raises the unbound-name error.
                    let flag = self.var_part(var, 1);
                    let unassigned = self.fb.ins().icmp_imm_s(IntCC::Equal, flag, 0);
                    self.guard(unassigned)?;
                    self.assigned_here.insert(slot);
                }
                let value = self.var_part(var, 0);
                match (var.extra, var.ty) {
                    (Some(_), Ty::Strs) => {
                        let count = self.var_part(var, 2);
                        self.push(StackValue::Strs { ptr: value, count });
                    }
                    (Some(_), _) => {
                        let len = self.var_part(var, 2);
                        self.push(StackValue::Str { ptr: value, len });
                    }
                    (None, _) => self.push(StackValue::Value(var.ty, value)),
                }
                Ok(())
            }
            None => self.exit_here(),
        }
    }

    fn store(&mut self, slot: SlotRef) -> Result<(), Reject> {
        if let (Mode::Region { live_in, .. }, Some(index)) = (&self.mode, self.region_slot(slot)) {
            let (live_in, info, top) = (live_in & (1 << index) != 0, self.unit.slots[index], self.top()?);
            let object = top.is_boxed() || matches!(top, StackValue::Sequence(_) | StackValue::Tuple(_));
            match info.kind {
                _ if !self.in_loop() && (object || info.kind == SlotKind::Obj) => return self.exit_here(),
                SlotKind::Obj => return self.store_obj(index),
                // A variable of one type so far takes an object only if it has that type.
                SlotKind::Typed(ty) if top.is_boxed() && !info.pinned => {
                    if !self.coerce(0, ty)? {
                        // It holds `None` or a list of strings at times and objects at
                        // others: compile again with the variable left in the frame.
                        self.unit.hints.obj_slots.insert(slot);
                        return Err(RETRY);
                    }
                }
                SlotKind::Pending if object && !live_in && !info.pinned && !self.slot_vars.contains_key(&slot) => {
                    // Its value from the last iteration says what type to expect.
                    let expected = match self.unit.observed[index] {
                        Observed::Typed(ty) if top.is_boxed() && ty != Ty::Strs => Some(ty),
                        _ => None,
                    };
                    if !matches!(expected, Some(ty) if self.coerce(0, ty)?) {
                        self.unit.slots[index].kind = SlotKind::Obj;
                        return self.store_obj(index);
                    }
                }
                _ => {}
            }
        }
        let (ty, value, len) = match self.top()? {
            StackValue::Value(ty, value) => (ty, value, None),
            StackValue::Str { ptr, len } => (Ty::Str, ptr, Some(len)),
            StackValue::Strs { ptr, count } => (Ty::Strs, ptr, Some(count)),
            _ => return self.leave(),
        };
        // Where a region's slot lives in `scratch`; a direct function's locals are registers only.
        let region_index = match (&self.mode, slot) {
            (Mode::Direct { .. }, SlotRef::Global(_) | SlotRef::Const(..)) => return self.leave(),
            (Mode::Direct { .. }, SlotRef::Local(_)) => None,
            (Mode::Region { .. }, _) => {
                let index = self.unit.slots[..self.unit.region_slots]
                    .iter()
                    .position(|info| info.slot == slot)
                    .ok_or("store to a slot discovery missed")?;
                let info = self.unit.slots[index];
                // A direct function reads this slot from `scratch`, or the slot has a
                // non-value guard (a function): the interpreter does the store.
                if info.pinned || !matches!(info.kind, SlotKind::Pending | SlotKind::Typed(_)) {
                    return self.leave();
                }
                Some(index)
            }
        };
        let var = if let Some(var) = self.slot_vars.get(&slot).copied() {
            var
        } else {
            // A live-in variable that held something else when the region was compiled.
            if let (Some(index), Mode::Region { live_in, .. }) = (region_index, &self.mode)
                && live_in & (1 << index) != 0
            {
                return self.leave();
            }
            // First store, in address order, of a variable written before it is read.
            let var = SlotVar {
                ty,
                home: region_index.filter(|_| self.homed(slot)),
                value: self.fb.declare_var(cranelift_type(ty)),
                extra: len.map(|_| self.fb.declare_var(I64)),
                flag: Some(self.fb.declare_var(I8)),
            };
            self.slot_vars.insert(slot, var);
            var
        };
        if var.ty == ty {
            self.pop()?;
            self.set_var_part(var, 0, value);
            if let (Some(_), Some(len)) = (var.extra, len) {
                self.set_var_part(var, 2, len);
            }
            if var.flag.is_some() {
                let one = self.fb.ins().iconst(I8, 1);
                self.set_var_part(var, 1, one);
            }
            if let Some(index) = region_index {
                let info = &mut self.unit.slots[index];
                info.stored = true;
                info.kind = SlotKind::Typed(ty);
            }
            self.assigned_here.insert(slot);
            Ok(())
        } else {
            // The variable changes type here; a later specialisation may suit it better.
            self.leave()
        }
    }

    /// `LoadGlobalCallable`: push the callee if native code can call it.
    fn callable(&mut self, slot: u16, name: StringId) -> Result<(), Reject> {
        let (callee, kind) = match (self.unit.request.observe)(Query::Callable { slot, name }) {
            Observed::Function(function) => {
                let fingerprint = self.unit.request.interns.get_function(function).jit_fingerprint();
                (Callee::Function(function), SlotKind::Function(function, fingerprint))
            }
            Observed::BuiltinRange => (Callee::Range, SlotKind::Unbound),
            Observed::BuiltinLen => (Callee::Len, SlotKind::Unbound),
            Observed::BuiltinOrd => (Callee::Ord, SlotKind::Unbound),
            Observed::Builtin(builtin) => (Callee::Builtin(builtin), SlotKind::Unbound),
            _ => return self.leave(),
        };
        if self.unit.guarded_global(slot, kind, false).is_some() {
            self.push(StackValue::Callable(callee, slot));
            Ok(())
        } else {
            self.leave()
        }
    }

    fn call(&mut self, count: usize) -> Result<(), Reject> {
        let stack = self.live()?;
        let Some(start) = stack.len().checked_sub(count + 1) else {
            return Err("stack underflow");
        };
        let StackValue::Callable(callee, _) = stack[start] else {
            return self.leave();
        };
        if let (Callee::Len | Callee::Ord, [StackValue::Str { ptr, len }]) = (callee, &stack[start + 1..]) {
            let (ptr, len) = (*ptr, *len);
            let result = if callee == Callee::Len {
                len
            } else {
                self.ord(ptr, len)?
            };
            self.live()?.truncate(start);
            self.push(StackValue::Value(Ty::Int, result));
            return Ok(());
        }
        if let (Callee::Len, [StackValue::Strs { count, .. }]) = (callee, &stack[start + 1..]) {
            let count = *count;
            self.live()?.truncate(start);
            self.push(StackValue::Value(Ty::Int, count));
            return Ok(());
        }
        if let (Callee::Len, [StackValue::Sequence(index)]) = (callee, &stack[start + 1..]) {
            let word = Compiled::slot_word(*index) + 1;
            let len = load_word(&mut self.fb, self.scratch, Ty::Int, word);
            self.live()?.truncate(start);
            self.push(StackValue::Value(Ty::Int, len));
            return Ok(());
        }
        if (callee, count) == (Callee::Builtin(Builtin::Int), 1) {
            // `int_of` converts the top of the stack, where the callee is in the way.
            stack.remove(start);
            return self.int_of();
        }
        let mut types = Vec::with_capacity(count);
        let mut args = Vec::with_capacity(count);
        for value in &stack[start + 1..] {
            let StackValue::Value(ty, value) = value else {
                return self.leave();
            };
            types.push(*ty);
            args.push(*value);
        }
        let result = match callee {
            // `len` of anything but a sequence native code is reading.
            Callee::Len | Callee::Ord => return self.leave(),
            Callee::Builtin(builtin) => match self.builtin(builtin, &types, &args)? {
                Some(result) => result,
                None => return self.leave(),
            },
            Callee::Range => {
                if !(1..=3).contains(&count) || types.iter().any(|ty| *ty != Ty::Int) {
                    return self.leave();
                }
                let (start, stop, step) = match args[..] {
                    [stop] => (self.fb.ins().iconst(I64, 0), stop, self.fb.ins().iconst(I64, 1)),
                    [start, stop] => (start, stop, self.fb.ins().iconst(I64, 1)),
                    _ => (args[0], args[1], args[2]),
                };
                // `range(…, 0)` raises ValueError.
                let zero_step = self.fb.ins().icmp_imm_s(IntCC::Equal, step, 0);
                self.guard(zero_step)?;
                StackValue::Range { start, stop, step }
            }
            Callee::Function(function) => {
                let direct = match self.unit.direct(function, &types) {
                    Ok(direct) => direct,
                    Err(RETRY) => return Err(RETRY),
                    // The callee cannot be compiled: the interpreter makes this call.
                    Err(reason) => {
                        if super::debug_enabled() {
                            eprintln!("jit: callee {function:?} not compiled: {reason}");
                        }
                        return self.leave();
                    }
                };
                let callee = self.unit.module.declare_func_in_func(direct.id, self.fb.func);
                let depth = self.fb.ins().iadd_imm_s(self.depth, 1);
                let mut call_args = vec![self.scratch, depth];
                call_args.extend(args);
                let call = self.fb.ins().call(callee, &call_args);
                let (tag, bits) = (self.fb.inst_results(call)[0], self.fb.inst_results(call)[1]);
                // The callee bailed having changed nothing: redo the call in the interpreter.
                let bailed = self.fb.ins().icmp_imm_s(IntCC::Equal, tag, BAILED);
                self.guard(bailed)?;
                self.back_edges += usize::from(matches!(self.mode, Mode::Direct { .. }));
                match single_type(direct.ret) {
                    Some(ty) => StackValue::Value(ty, self.unpack(ty, bits)),
                    None => StackValue::Dynamic {
                        types: direct.ret,
                        tag,
                        bits,
                    },
                }
            }
        };
        self.live()?.truncate(start);
        self.push(result);
        Ok(())
    }

    /// `float`, `abs`, `min` and `max` of unboxed numbers; `None` leaves the call to the interpreter.
    fn builtin(&mut self, builtin: Builtin, types: &[Ty], args: &[Ssa]) -> Result<Option<StackValue>, Reject> {
        let result = match (builtin, types, args) {
            (Builtin::Float, [ty @ (Ty::Int | Ty::Float)], [value]) => {
                StackValue::Value(Ty::Float, self.as_float(*ty, *value))
            }
            (Builtin::Abs, [Ty::Int], [value]) => {
                // `abs(i64::MIN)` is a long int.
                let overflow = self.fb.ins().icmp_imm_s(IntCC::Equal, *value, i64::MIN);
                self.guard(overflow)?;
                StackValue::Value(Ty::Int, self.fb.ins().iabs(*value))
            }
            (Builtin::Abs, [Ty::Float], [value]) => StackValue::Value(Ty::Float, self.fb.ins().fabs(*value)),
            (Builtin::Min | Builtin::Max, [ty @ (Ty::Int | Ty::Float), other], [first, second]) if ty == other => {
                // The first argument wins unless the second is strictly smaller, or larger.
                let replace = match (builtin, ty) {
                    (Builtin::Min, Ty::Int) => self.fb.ins().icmp(IntCC::SignedLessThan, *second, *first),
                    (_, Ty::Int) => self.fb.ins().icmp(IntCC::SignedGreaterThan, *second, *first),
                    (Builtin::Min, _) => self.fb.ins().fcmp(FloatCC::LessThan, *second, *first),
                    _ => self.fb.ins().fcmp(FloatCC::GreaterThan, *second, *first),
                };
                StackValue::Value(*ty, self.fb.ins().select(replace, *second, *first))
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }

    /// `PrepareCallAttr`: push the method if native code can call it on the receiver.
    fn method(&mut self, name: StringId) -> Result<(), Reject> {
        let receiver = self.top()?;
        match self.resolve_method(name, &receiver)? {
            Some(method) => {
                self.push(StackValue::Method(method, name));
                Ok(())
            }
            None => self.leave(),
        }
    }

    /// Reads the next item of source `which` of the `zip` or `enumerate` the region iterates
    /// and returns it with the source's index after it, which the caller stores.
    fn lazy_item(&mut self, which: usize, ty: Ty) -> Result<(StackValue, Ssa), Reject> {
        let (Some(layout), base) = (value_layout(), Compiled::LAZY + 3 * which) else {
            return Err("no value layout");
        };
        let expected = layout.tag_of(ty).ok_or("not a type read in place")?;
        let index = load_word(&mut self.fb, self.scratch, Ty::Int, base + 2);
        let len = load_word(&mut self.fb, self.scratch, Ty::Int, base + 1);
        let spent = self.fb.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, index, len);
        self.guard(spent)?;
        let items = load_word(&mut self.fb, self.scratch, Ty::Int, base);
        let size = i64::try_from(size_of::<Value>()).unwrap_or_default();
        let offset = self.fb.ins().imul_imm_s(index, size);
        let address = self.fb.ins().iadd(items, offset);
        let value = self.load_item(layout, address, ty, expected)?;
        Ok((StackValue::Value(ty, value), self.fb.ins().iadd_imm_s(index, 1)))
    }

    /// The operand-stack position a region's code calls local `local`, when that is above
    /// the region's base: comprehension variables stay on the stack and load as locals.
    fn stack_index(&self, local: u16) -> Option<usize> {
        match self.mode {
            Mode::Region { .. } => usize::from(local).checked_sub(self.unit.stack_local),
            Mode::Direct { .. } => None,
        }
    }

    /// Appends `item` to the list in `slot`; `false`, with nothing emitted, for an item
    /// native code cannot box.
    fn append(&mut self, slot: usize, item: &StackValue) -> Result<bool, Reject> {
        let Some((tag, bits, len)) = self.boxable(item) else {
            return Ok(false);
        };
        // A number goes straight into the list's spare room, when the VM reported any.
        let inline = match (item, value_layout()) {
            (StackValue::Value(ty, value), Some(layout)) if layout.tag_of(*ty).is_some() => Some((layout, *ty, *value)),
            _ => None,
        };
        let (call, done) = (self.fb.create_block(), self.fb.create_block());
        if let Some((layout, ty, value)) = inline {
            let word = Compiled::slot_word(slot);
            let count = load_word(&mut self.fb, self.scratch, Ty::Int, word + 1);
            let room = load_word(&mut self.fb, self.scratch, Ty::Int, word + 2);
            let full = self.fb.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, count, room);
            let write = self.fb.create_block();
            self.fb.ins().brif(full, call, &[], write, &[]);
            self.fb.switch_to_block(write);
            let items = load_word(&mut self.fb, self.scratch, Ty::Int, word);
            let size = i64::try_from(size_of::<Value>()).unwrap_or_default();
            let offset = self.fb.ins().imul_imm_s(count, size);
            let address = self.fb.ins().iadd(items, offset);
            self.store_item(layout, address, ty, value);
            let count = self.fb.ins().iadd_imm_s(count, 1);
            store_word(&mut self.fb, self.scratch, Ty::Int, count, word + 1);
            let pending = self.fb.ins().iconst(I64, 1);
            store_word(&mut self.fb, self.scratch, Ty::Int, pending, Compiled::PENDING);
            self.fb.ins().jump(done, &[]);
            self.fb.set_cold_block(call);
        } else {
            self.fb.ins().jump(call, &[]);
        }
        self.fb.switch_to_block(call);
        let slot = self.fb.ins().iconst(I64, i64::try_from(slot).unwrap_or_default());
        let address = self.unit.request.helpers.list_append as usize;
        let status = self.call_helper(address, &[self.scratch, slot, tag, bits, len]);
        // Not a list any more, or out of memory: the interpreter redoes the instruction.
        self.guard(status)?;
        self.reload_iterator();
        self.fb.ins().jump(done, &[]);
        self.fb.switch_to_block(done);
        Ok(true)
    }

    /// A comprehension's `ListAppend`: the list is `depth` values below the item, on the
    /// operand stack under the region, where the VM reads it like a local.
    fn list_append(&mut self, depth: usize) -> Result<(), Reject> {
        let item = self.top()?;
        let below = self.live()?.len().saturating_sub(2);
        // Above the region's base the list would be one the region built itself.
        let local = (self.unit.stack_local + below)
            .checked_sub(depth)
            .filter(|local| *local < self.unit.stack_local && matches!(self.mode, Mode::Region { .. }))
            .and_then(|local| u16::try_from(local).ok());
        let slot = local.and_then(|local| {
            let slot = SlotRef::Local(local);
            let Observed::List(elem) = (self.unit.request.observe)(Query::Slot(slot)) else {
                return None;
            };
            let index = self.unit.guarded(slot, SlotKind::Sequence, false)?;
            self.unit.slots[index].elem = elem;
            self.unit.slots[index].list = true;
            Some(index)
        });
        match slot {
            Some(slot) if self.append(slot, &item)? => {
                self.pop()?;
                Ok(())
            }
            _ => self.leave(),
        }
    }

    /// The method `name` of `receiver`, if native code can call it.
    fn resolve_method(&mut self, name: StringId, receiver: &StackValue) -> Result<Option<Method>, Reject> {
        let method = match (self.unit.request.interns.static_string(name), receiver.clone()) {
            (Some(StaticStrings::Append), StackValue::Sequence(slot)) if self.unit.slots[slot].list => {
                if matches!(self.mode, Mode::Direct { .. }) {
                    return Err("a direct function cannot change a list");
                }
                Method::Append
            }
            (Some(StaticStrings::Get), StackValue::Sequence(slot)) if self.unit.slots[slot].kind == SlotKind::Dict => {
                Method::Get
            }
            (Some(StaticStrings::Strip), StackValue::Str { .. }) => Method::Strip,
            (Some(StaticStrings::Lower), StackValue::Str { .. }) => Method::Lower,
            (Some(StaticStrings::Split), StackValue::Str { .. }) => Method::Split,
            (Some(StaticStrings::Startswith), StackValue::Str { .. }) => Method::Startswith,
            (Some(StaticStrings::Endswith), StackValue::Str { .. }) => Method::Endswith,
            (_, StackValue::Var(slot)) => {
                let query = Query::ModuleFn {
                    slot: self.unit.slots[slot].slot,
                    name,
                    // A direct function may bail after the call, and the interpreter redo it.
                    pure: matches!(self.mode, Mode::Direct { .. }),
                };
                match (self.unit.request.observe)(query) {
                    Observed::ModuleFn(ty, intrinsic) => Method::Module(ty, name, intrinsic),
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(method))
    }

    /// `CallAttr`: the receiver, then `count` arguments, with the method looked up by name.
    fn call_attr(&mut self, name: StringId, count: usize) -> Result<(), Reject> {
        let stack = self.live()?;
        let Some(start) = stack.len().checked_sub(count + 1) else {
            return Err("stack underflow");
        };
        let receiver = stack[start].clone();
        let args = stack[start + 1..].to_vec();
        let Some(method) = self.resolve_method(name, &receiver)? else {
            return self.leave();
        };
        match self.invoke(method, receiver, &args)? {
            Some(result) => {
                self.live()?.truncate(start);
                self.push(result);
                Ok(())
            }
            None => self.leave(),
        }
    }

    /// `CallPreparedAttr`: the receiver, its [`StackValue::Method`], then `count` arguments.
    fn call_method(&mut self, count: usize) -> Result<(), Reject> {
        let stack = self.live()?;
        let Some(start) = stack.len().checked_sub(count + 2) else {
            return Err("stack underflow");
        };
        let StackValue::Method(method, _) = stack[start + 1] else {
            return self.leave();
        };
        let receiver = stack[start].clone();
        let args = stack[start + 2..].to_vec();
        match self.invoke(method, receiver, &args)? {
            Some(result) => {
                self.live()?.truncate(start);
                self.push(result);
                Ok(())
            }
            None => self.leave(),
        }
    }

    /// Emits a call of `method` on `receiver` and returns its result, or `None` when the
    /// interpreter must make the call.
    fn invoke(
        &mut self,
        method: Method,
        receiver: StackValue,
        args: &[StackValue],
    ) -> Result<Option<StackValue>, Reject> {
        let result = match (method, receiver, args) {
            (Method::Append, StackValue::Sequence(slot), [item]) => {
                if !self.append(slot, item)? {
                    return Ok(None);
                }
                let none = zero(&mut self.fb, Ty::None);
                StackValue::Value(Ty::None, none)
            }
            (Method::Get, StackValue::Sequence(slot), [key] | [key, _]) => {
                match self.dict_get(slot, key, args.get(1))? {
                    Some(value) => value,
                    None => return Ok(None),
                }
            }
            (Method::Strip, StackValue::Str { ptr, len }, []) => {
                self.charge(len);
                let out = self.temp_address();
                let address = str_strip as extern "C" fn(*const u8, i64, *mut i64) -> i64 as usize;
                let len = self.call_helper(address, &[ptr, len, out]);
                let ptr = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::TEMP);
                StackValue::Str { ptr, len }
            }
            (Method::Lower, StackValue::Str { ptr, len }, []) => {
                self.charge(len);
                let arena = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::ARENA);
                let address = str_lower as extern "C" fn(*mut Arena, *const u8, i64) -> i64 as usize;
                let ptr = self.call_helper(address, &[arena, ptr, len]);
                self.guard_zero(ptr)?;
                StackValue::Str { ptr, len }
            }
            (Method::Split, StackValue::Str { ptr, len }, [] | [StackValue::Str { .. }]) => {
                let (sep, sep_len) = match args[..] {
                    [StackValue::Str { ptr, len }] => (ptr, len),
                    _ => (self.fb.ins().iconst(I64, 0), self.fb.ins().iconst(I64, -1)),
                };
                self.charge(len);
                let arena = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::ARENA);
                let out = self.temp_address();
                let address =
                    str_split as extern "C" fn(*mut Arena, *const u8, i64, *const u8, i64, *mut i64) -> i64 as usize;
                let count = self.call_helper(address, &[arena, ptr, len, sep, sep_len, out]);
                // An empty separator raises, and a full arena needs the interpreter's list.
                let failed = self.fb.ins().icmp_imm_s(IntCC::SignedLessThan, count, 0);
                self.guard(failed)?;
                let ptr = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::TEMP);
                StackValue::Strs { ptr, count }
            }
            (Method::Module(_, _, Some((intrinsic, module))), StackValue::Var(slot), _)
                if matches!(
                    (intrinsic, args),
                    (Intrinsic::Random, []) | (_, [StackValue::Value(Ty::Float | Ty::Int, _)])
                ) && (intrinsic == Intrinsic::Random) == args.is_empty() =>
            {
                // Rebound since the unit was compiled: the interpreter makes the call.
                self.unit.slots[slot].bundled = true;
                let found = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::slot_word(slot));
                let rebound = self.fb.ins().icmp_imm_s(IntCC::NotEqual, found, module);
                self.guard(rebound)?;
                match (intrinsic, args) {
                    (Intrinsic::Random, _) => {
                        let address = self.unit.request.helpers.random_next as usize;
                        let status = self.call_helper(address, &[self.scratch]);
                        self.guard(status)?;
                        self.dict_value(Ty::Float)
                    }
                    // `floor`, `ceil` and `trunc` of an int are the int.
                    (Intrinsic::Floor | Intrinsic::Ceil | Intrinsic::Trunc, [StackValue::Value(Ty::Int, value)]) => {
                        StackValue::Value(Ty::Int, *value)
                    }
                    (_, [StackValue::Value(ty, value)]) => {
                        let value = if *ty == Ty::Int {
                            self.fb.ins().fcvt_from_sint(F64, *value)
                        } else {
                            *value
                        };
                        match intrinsic {
                            Intrinsic::Sqrt => {
                                // A negative input raises `ValueError`; NaN compares false and stays.
                                let zero = self.fb.ins().f64const(0.0);
                                let negative = self.fb.ins().fcmp(FloatCC::LessThan, value, zero);
                                self.guard(negative)?;
                                StackValue::Value(Ty::Float, self.fb.ins().sqrt(value))
                            }
                            Intrinsic::Fabs => StackValue::Value(Ty::Float, self.fb.ins().fabs(value)),
                            _ => {
                                let rounded = match intrinsic {
                                    Intrinsic::Floor => self.fb.ins().floor(value),
                                    Intrinsic::Ceil => self.fb.ins().ceil(value),
                                    _ => self.fb.ins().trunc(value),
                                };
                                StackValue::Value(Ty::Int, self.float_to_int(rounded)?)
                            }
                        }
                    }
                    _ => return Ok(None),
                }
            }
            (
                Method::Module(ty, name, _),
                StackValue::Var(slot),
                [] | [StackValue::Value(..)] | [StackValue::Value(..), StackValue::Value(..)],
            ) => {
                let zero = self.fb.ins().iconst(I64, 0);
                let mut words = [zero; 4];
                for (index, value) in args.iter().enumerate() {
                    let Some((tag, bits, _)) = self.boxable(value) else {
                        return Ok(None);
                    };
                    (words[2 * index], words[2 * index + 1]) = (tag, bits);
                }
                let slot = self.fb.ins().iconst(I64, i64::try_from(slot).unwrap_or_default());
                let name = self
                    .fb
                    .ins()
                    .iconst(I64, i64::try_from(name.index()).unwrap_or_default());
                let count = self.fb.ins().iconst(I64, i64::try_from(args.len()).unwrap_or_default());
                let address = self.unit.request.helpers.module_call as usize;
                let [first_tag, first, second_tag, second] = words;
                let call = [self.scratch, slot, name, count, first_tag, first, second_tag, second];
                let tag = self.call_helper(address, &call);
                // Rebound, an error, or a result of another type: the interpreter makes the call.
                let unexpected = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, type_tag(ty));
                self.guard(unexpected)?;
                self.dict_value(ty)
            }
            (
                Method::Startswith | Method::Endswith,
                StackValue::Str { ptr, len },
                [
                    StackValue::Str {
                        ptr: affix,
                        len: affix_len,
                    },
                ],
            ) => {
                let end = self.fb.ins().iconst(I64, i64::from(method == Method::Endswith));
                let address = str_affix as extern "C" fn(*const u8, i64, *const u8, i64, i64) -> i64 as usize;
                let found = self.call_helper(address, &[ptr, len, *affix, *affix_len, end]);
                let found = self.fb.ins().icmp_imm_s(IntCC::NotEqual, found, 0);
                StackValue::Value(Ty::Bool, found)
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }

    /// `dict.get(key)` or `dict.get(key, default)` for the dict in `slot`; `None` when the
    /// interpreter must make the call.
    fn dict_get(
        &mut self,
        slot: usize,
        key: &StackValue,
        default: Option<&StackValue>,
    ) -> Result<Option<StackValue>, Reject> {
        let default = match default {
            Some(value @ (StackValue::Value(..) | StackValue::Str { .. })) => value.clone(),
            Some(_) => return Ok(None),
            None => StackValue::Value(Ty::None, zero(&mut self.fb, Ty::None)),
        };
        let default_ty = match default {
            StackValue::Value(ty, _) => ty,
            _ => Ty::Str,
        };
        // A dict that was empty when the unit was compiled: expect values like the default.
        let elem = match self.unit.slots[slot].elem {
            Some(elem) => elem,
            None if default_ty != Ty::None => default_ty,
            None => return Ok(None),
        };
        let Some(tag) = self.dict_lookup(slot, key) else {
            return Ok(None);
        };
        let missing = self.fb.ins().icmp_imm_s(IntCC::Equal, tag, -2);
        let other = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, type_tag(elem));
        let present = self.fb.ins().bxor_imm_s(missing, 1);
        // Present with a value of another type, or undecided: the interpreter redoes the call.
        let unexpected = self.fb.ins().band(present, other);
        self.guard(unexpected)?;
        Ok(match (self.dict_value(elem), default) {
            (StackValue::Value(_, found), StackValue::Value(_, default)) if elem == default_ty => {
                let value = self.fb.ins().select(missing, default, found);
                Some(StackValue::Value(elem, value))
            }
            (StackValue::Value(..), StackValue::Value(_, default)) => {
                let found_tag = self.fb.ins().iconst(I64, type_tag(elem));
                let default_tag = self.fb.ins().iconst(I64, type_tag(default_ty));
                let found = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::TEMP);
                let default = self.pack(default_ty, default);
                Some(StackValue::Dynamic {
                    types: type_bit(elem) | type_bit(default_ty),
                    tag: self.fb.ins().select(missing, default_tag, found_tag),
                    bits: self.fb.ins().select(missing, default, found),
                })
            }
            (
                StackValue::Str { ptr, len },
                StackValue::Str {
                    ptr: other,
                    len: other_len,
                },
            ) => Some(StackValue::Str {
                ptr: self.fb.ins().select(missing, other, ptr),
                len: self.fb.ins().select(missing, other_len, len),
            }),
            _ => None,
        })
    }

    /// Calls the VM's dict lookup for an int or string key and returns its result tag, having
    /// left the value in `TEMP`; `None` for a key native code does not look up.
    fn dict_lookup(&mut self, slot: usize, key: &StackValue) -> Option<Ssa> {
        if !matches!(key, StackValue::Value(Ty::Int, _) | StackValue::Str { .. }) {
            return None;
        }
        let (tag, bits, len) = self.boxable(key)?;
        let slot = self.fb.ins().iconst(I64, i64::try_from(slot).unwrap_or_default());
        let address = self.unit.request.helpers.dict_lookup as usize;
        Some(self.call_helper(address, &[self.scratch, slot, tag, bits, len]))
    }

    /// The value of type `ty` a lookup helper left in `TEMP` and `TEMP_LEN`.
    fn dict_value(&mut self, ty: Ty) -> StackValue {
        let value = load_word(&mut self.fb, self.scratch, ty, Compiled::TEMP);
        if ty == Ty::Str {
            let len = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::TEMP_LEN);
            StackValue::Str { ptr: value, len }
        } else {
            StackValue::Value(ty, value)
        }
    }

    /// `dict[key] = value` for a dict in a slot, an int or string key and a value a helper can box.
    fn store_subscript(&mut self) -> Result<(), Reject> {
        let stack = self.live()?.clone();
        // `list[int] = value` and `rows[int][int] = value`, for a value held unboxed.
        let target = match &stack[..] {
            [
                ..,
                StackValue::Value(ty, value),
                StackValue::Sequence(slot),
                StackValue::Value(Ty::Int, index),
            ] if self.unit.slots[*slot].kind == SlotKind::Sequence && self.unit.slots[*slot].list => {
                Some((*ty, *value, *slot, None, *index))
            }
            [
                ..,
                StackValue::Value(ty, value),
                StackValue::Item { slot, index, .. },
                StackValue::Value(Ty::Int, inner),
            ] => Some((*ty, *value, *slot, Some(*index), *inner)),
            _ => None,
        };
        if let Some((ty, value, slot, outer, index)) = target {
            if matches!(self.mode, Mode::Direct { .. }) {
                return Err("a direct function cannot change a list");
            }
            // Write in place when the item replaced holds no reference, as in a list of numbers.
            if let (None, Some(layout)) = (outer, value_layout().filter(|layout| layout.tag_of(ty).is_some())) {
                let word = Compiled::slot_word(slot);
                let items = load_word(&mut self.fb, self.scratch, Ty::Int, word);
                let len = load_word(&mut self.fb, self.scratch, Ty::Int, word + 1);
                let address = self.item_address(items, len, index)?;
                let plain = self.holds_no_reference(layout, address);
                let reference = self.fb.ins().icmp_imm_s(IntCC::Equal, plain, 0);
                self.guard(reference)?;
                self.store_item(layout, address, ty, value);
                let len = self.live()?.len();
                self.live()?.truncate(len.saturating_sub(3));
                return Ok(());
            }
            let tag = self.fb.ins().iconst(I64, type_tag(ty));
            let bits = self.pack(ty, value);
            let slot = self.fb.ins().iconst(I64, i64::try_from(slot).unwrap_or_default());
            let helpers = self.unit.request.helpers;
            let status = match outer {
                Some(outer) => self.call_helper(
                    helpers.nested_store as usize,
                    &[self.scratch, slot, outer, index, tag, bits],
                ),
                None => self.call_helper(helpers.list_store as usize, &[self.scratch, slot, index, tag, bits]),
            };
            // Out of range or no longer a list: the interpreter redoes the store and raises.
            self.guard(status)?;
            let len = self.live()?.len();
            self.live()?.truncate(len.saturating_sub(3));
            return Ok(());
        }
        let stack = self.live()?;
        let [.., value, StackValue::Sequence(slot), key] = &stack[..] else {
            return self.leave();
        };
        let (value, slot, key) = (value.clone(), *slot, key.clone());
        if self.unit.slots[slot].kind != SlotKind::Dict
            || !matches!(key, StackValue::Value(Ty::Int, _) | StackValue::Str { .. })
        {
            return self.leave();
        }
        if matches!(self.mode, Mode::Direct { .. }) {
            return Err("a direct function cannot change a dict");
        }
        let (Some((key_tag, key_bits, key_len)), Some((tag, bits, len))) = (self.boxable(&key), self.boxable(&value))
        else {
            return self.leave();
        };
        let index = self.fb.ins().iconst(I64, i64::try_from(slot).unwrap_or_default());
        let address = self.unit.request.helpers.dict_store as usize;
        let args = [self.scratch, index, key_tag, key_bits, key_len, tag, bits, len];
        let status = self.call_helper(address, &args);
        // Out of memory: the interpreter redoes the store and raises.
        self.guard(status)?;
        // A dict that was empty when the unit was compiled: expect values like this one.
        let stored = match value {
            StackValue::Value(ty, _) => ty,
            _ => Ty::Str,
        };
        self.unit.slots[slot].elem.get_or_insert(stored);
        let len = self.live()?.len();
        self.live()?.truncate(len.saturating_sub(3));
        Ok(())
    }

    /// `int(value)` for a string, an int or a bool.
    fn int_of(&mut self) -> Result<(), Reject> {
        let value = match self.top()? {
            StackValue::Str { ptr, len } => {
                self.charge(len);
                let out = self.temp_address();
                let address = str_to_int as extern "C" fn(*const u8, i64, *mut i64) -> i64 as usize;
                let status = self.call_helper(address, &[ptr, len, out]);
                // Not a plain decimal that fits an `i64`: the interpreter converts or raises.
                self.guard(status)?;
                load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::TEMP)
            }
            StackValue::Value(Ty::Int, value) => value,
            StackValue::Value(Ty::Bool, value) => self.fb.ins().uextend(I64, value),
            StackValue::Value(Ty::Float, value) => self.float_to_int(value)?,
            _ => return self.leave(),
        };
        self.pop()?;
        self.push(StackValue::Value(Ty::Int, value));
        Ok(())
    }

    /// A float truncated to an `i64`; NaN, an infinity or a magnitude of 2^62 or more leaves
    /// for the interpreter, which converts to a long int or raises.
    fn float_to_int(&mut self, value: Ssa) -> Result<Ssa, Reject> {
        let magnitude = self.fb.ins().fabs(value);
        let limit = self.fb.ins().f64const(4_611_686_018_427_387_904.0);
        let fits = self.fb.ins().fcmp(FloatCC::LessThan, magnitude, limit);
        let too_big = self.fb.ins().bxor_imm_s(fits, 1);
        self.guard(too_big)?;
        Ok(self.fb.ins().fcvt_to_sint_sat(I64, value))
    }

    /// The integer `value` is a literal for, if it is one.
    fn int_constant(&self, value: Ssa) -> Option<i64> {
        let ValueDef::Result(instruction, _) = self.fb.func.dfg.value_def(value) else {
            return None;
        };
        match self.fb.func.dfg.insts[instruction] {
            InstructionData::UnaryImm {
                opcode: IrOpcode::Iconst,
                imm,
            } => Some(imm.bits()),
            _ => None,
        }
    }

    /// The address of `scratch[TEMP]`, where helpers write a result.
    fn temp_address(&mut self) -> Ssa {
        self.fb
            .ins()
            .iadd_imm_s(self.scratch, i64::from(scratch_offset(Compiled::TEMP)))
    }

    /// Leaves for the interpreter when `value` is zero: a helper could not allocate.
    fn guard_zero(&mut self, value: Ssa) -> Result<(), Reject> {
        let zero = self.fb.ins().icmp_imm_s(IntCC::Equal, value, 0);
        self.guard(zero)
    }

    /// A value as the [`type_tag`], bits and string length a helper boxes it from.
    fn boxable(&mut self, value: &StackValue) -> Option<(Ssa, Ssa, Ssa)> {
        match *value {
            StackValue::Value(ty, value) => {
                let tag = self.fb.ins().iconst(I64, type_tag(ty));
                let len = self.fb.ins().iconst(I64, 0);
                Some((tag, self.pack(ty, value), len))
            }
            StackValue::Str { ptr, len } => {
                // The helper hashes or copies the string.
                self.charge(len);
                let tag = self.fb.ins().iconst(I64, type_tag(Ty::Str));
                Some((tag, ptr, len))
            }
            _ => None,
        }
    }

    /// Reads the region's sequence iterator again after a helper that may have grown its list.
    fn reload_iterator(&mut self) {
        if let Mode::Region {
            iterator: Iterating::Sequence(_) | Iterating::Pairs(..),
            ..
        } = self.mode
        {
            for (var, index) in [
                (self.iter_remaining, Compiled::ITER_REMAINING),
                (self.iter_step, Compiled::ITER_STEP),
            ] {
                let value = load_word(&mut self.fb, self.scratch, Ty::Int, index);
                self.fb.def_var(var, value);
            }
        }
    }

    /// `sequence[int]`, for a list or tuple whose items had a type native code holds.
    fn subscript(&mut self) -> Result<(), Reject> {
        // An object used to index something native code reads is taken to be an int.
        if let [.., container, index] = &self.live()?[..]
            && index.is_boxed()
        {
            let indexed = match *container {
                StackValue::Str { .. } | StackValue::Strs { .. } => true,
                StackValue::Sequence(slot) => self.unit.slots[slot].kind == SlotKind::Sequence,
                _ => false,
            };
            if indexed {
                self.coerce(0, Ty::Int)?;
            }
        }
        let stack = self.live()?;
        if let [
            ..,
            StackValue::Item { slot, index, ty, .. },
            StackValue::Value(Ty::Int, inner),
        ] = stack[..]
        {
            let slot = self.fb.ins().iconst(I64, i64::try_from(slot).unwrap_or_default());
            let address = self.unit.request.helpers.nested_item as usize;
            let tag = self.call_helper(address, &[self.scratch, slot, index, inner]);
            // Out of range, not a sequence, or an item of another type.
            let unexpected = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, type_tag(ty));
            self.guard(unexpected)?;
            let value = self.dict_value(ty);
            self.pop()?;
            self.pop()?;
            self.push(value);
            return Ok(());
        }
        let rows = match stack[..] {
            [.., StackValue::Sequence(slot), StackValue::Value(Ty::Int, index)] => Some((slot, index)),
            _ => None,
        };
        if let Some((slot, index)) = rows
            && self.unit.slots[slot].kind == SlotKind::Sequence
            && self.unit.slots[slot].elem.is_none()
            && self.nested_use_follows()
            && let Observed::Typed(ty) = (self.unit.request.observe)(Query::Nested(self.unit.slots[slot].slot))
        {
            let resume = self.ins_ip;
            self.pop()?;
            self.pop()?;
            self.push(StackValue::Item {
                slot,
                index,
                ty,
                resume,
            });
            return Ok(());
        }
        let stack = self.live()?;
        if let [.., StackValue::Str { ptr, len }, StackValue::Value(Ty::Int, index)] = stack[..] {
            // One character of an ASCII string is one byte; negative indexes count from the end.
            let negative = self.fb.ins().icmp_imm_s(IntCC::SignedLessThan, index, 0);
            let wrapped = self.fb.ins().iadd(index, len);
            let offset = self.fb.ins().select(negative, wrapped, index);
            let out_of_range = self.fb.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, offset, len);
            self.guard(out_of_range)?;
            let ptr = self.fb.ins().iadd(ptr, offset);
            let len = self.fb.ins().iconst(I64, 1);
            self.pop()?;
            self.pop()?;
            self.push(StackValue::Str { ptr, len });
            return Ok(());
        }
        if let [.., StackValue::Strs { ptr, count }, StackValue::Value(Ty::Int, index)] = stack[..] {
            let negative = self.fb.ins().icmp_imm_s(IntCC::SignedLessThan, index, 0);
            let wrapped = self.fb.ins().iadd(index, count);
            let offset = self.fb.ins().select(negative, wrapped, index);
            let out_of_range = self.fb.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, offset, count);
            self.guard(out_of_range)?;
            let offset = self.fb.ins().imul_imm_s(offset, 16);
            let pair = self.fb.ins().iadd(ptr, offset);
            let ptr = self.fb.ins().load(I64, MemFlagsData::trusted(), pair, 0);
            let len = self.fb.ins().load(I64, MemFlagsData::trusted(), pair, 8);
            self.pop()?;
            self.pop()?;
            self.push(StackValue::Str { ptr, len });
            return Ok(());
        }
        // A dict with a string key or string values: the VM's lookup resolves the strings.
        let top_two = match &stack[..] {
            [.., StackValue::Sequence(slot), key] => Some((*slot, key.clone())),
            _ => None,
        };
        if let Some((slot, key)) = top_two
            && self.unit.slots[slot].kind == SlotKind::Dict
            && let Some(ty) = self.unit.slots[slot].elem
            && (ty == Ty::Str || matches!(key, StackValue::Str { .. }))
        {
            let Some(tag) = self.dict_lookup(slot, &key) else {
                return self.leave();
            };
            let unexpected = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, type_tag(ty));
            self.guard(unexpected)?;
            let value = self.dict_value(ty);
            self.pop()?;
            self.pop()?;
            self.push(value);
            return Ok(());
        }
        let [.., StackValue::Sequence(slot), StackValue::Value(Ty::Int, index)] = self.live()?[..] else {
            return self.leave();
        };
        let Some(ty) = self.unit.slots[slot].elem else {
            return self.leave();
        };
        let word = Compiled::slot_word(slot);
        let items = load_word(&mut self.fb, self.scratch, Ty::Int, word);
        let item = if self.unit.slots[slot].kind == SlotKind::Dict {
            let address = dict_item as extern "C" fn(*const Dict, i64, *mut i64) -> i64 as usize;
            let out = self
                .fb
                .ins()
                .iadd_imm_s(self.scratch, i64::from(scratch_offset(Compiled::TEMP)));
            let tag = self.call_helper(address, &[items, index, out]);
            // A missing key or a value of another type: the interpreter redoes the instruction.
            let unexpected = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, type_tag(ty));
            self.guard(unexpected)?;
            StackValue::Value(ty, load_word(&mut self.fb, self.scratch, ty, Compiled::TEMP))
        } else {
            let len = load_word(&mut self.fb, self.scratch, Ty::Int, word + 1);
            self.seq_item(items, len, index, ty)?
        };
        self.pop()?;
        self.pop()?;
        self.push(item);
        Ok(())
    }

    /// Whether `slot` holds a module and the instruction after this load looks up one of its
    /// functions that native code calls and that has no effect.
    fn module_call_follows(&self, slot: SlotRef) -> bool {
        let next = self.cfg.instructions.get(&self.ins_ip).map(|(_, next)| *next);
        let name = match next.and_then(|at| {
            self.cfg
                .instructions
                .get(&at)
                .filter(|_| !self.cfg.leaders.contains(&at))
        }) {
            Some((Ins::Method(name) | Ins::CallAttr(name, 0), _)) => *name,
            _ => return false,
        };
        let query = Query::ModuleFn { slot, name, pure: true };
        matches!((self.unit.request.observe)(query), Observed::ModuleFn(..))
    }

    /// Whether the two instructions after the one being translated push one value without
    /// side effects and then subscript, or store through a subscript, with it.
    fn nested_use_follows(&self) -> bool {
        let at = |ip: usize| {
            self.cfg
                .instructions
                .get(&ip)
                .filter(|_| !self.cfg.leaders.contains(&ip))
        };
        // `BinarySubscr` is one byte.
        match at(self.ins_ip + 1) {
            Some((Ins::Int(_) | Ins::Load(_), next)) => {
                matches!(at(*next), Some((Ins::Subscript | Ins::StoreSubscript, _)))
            }
            _ => false,
        }
    }

    /// Pushes nothing, but returns the string in `slot` as borrowed bytes if it held an ASCII
    /// string when the unit was compiled; the VM checks that again at every entry.
    fn borrowed_str(&mut self, slot: SlotRef) -> Option<StackValue> {
        if (self.unit.request.observe)(Query::Slot(slot)) != Observed::Typed(Ty::Str) {
            return None;
        }
        let index = self.unit.guarded(slot, SlotKind::Typed(Ty::Str), true)?;
        let word = Compiled::slot_word(index);
        let ptr = load_word(&mut self.fb, self.scratch, Ty::Int, word);
        let len = load_word(&mut self.fb, self.scratch, Ty::Int, word + 2);
        Some(StackValue::Str { ptr, len })
    }

    /// The code point of a one-character ASCII string; `ord` of any other length raises
    /// `TypeError`, which is left to the interpreter.
    fn ord(&mut self, ptr: Ssa, len: Ssa) -> Result<Ssa, Reject> {
        let wrong = self.fb.ins().icmp_imm_s(IntCC::NotEqual, len, 1);
        self.guard(wrong)?;
        Ok(self.fb.ins().uload8(I64, MemFlagsData::trusted(), ptr, 0))
    }

    /// Calls a Rust helper that takes `i64`-sized arguments and returns an `i64`.
    fn call_helper(&mut self, address: usize, args: &[Ssa]) -> Ssa {
        let mut signature = Signature::new(self.unit.module.isa().default_call_conv());
        signature.params.extend(args.iter().map(|_| AbiParam::new(I64)));
        signature.returns.push(AbiParam::new(I64));
        let signature = self.fb.import_signature(signature);
        let address = self.fb.ins().iconst(I64, i64::try_from(address).unwrap_or_default());
        let call = self.fb.ins().call_indirect(signature, address, args);
        self.fb.inst_results(call)[0]
    }

    /// The address of item `index` of the `len` values at `items`, with a negative index
    /// counted from the end; leaves for the interpreter when it is out of range.
    fn item_address(&mut self, items: Ssa, len: Ssa, index: Ssa) -> Result<Ssa, Reject> {
        let wrapped = self.fb.ins().iadd(index, len);
        let negative = self.fb.ins().icmp_imm_s(IntCC::SignedLessThan, index, 0);
        let index = self.fb.ins().select(negative, wrapped, index);
        // Unsigned, so an index still negative is out of range too.
        let outside = self.fb.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, index, len);
        self.guard(outside)?;
        let size = i64::try_from(size_of::<Value>()).unwrap_or_default();
        let offset = self.fb.ins().imul_imm_s(index, size);
        Ok(self.fb.ins().iadd(items, offset))
    }

    /// Reads the value of type `ty` at `address`, leaving for the interpreter when the
    /// [`Value`] there is of another type.
    fn load_item(&mut self, layout: ValueLayout, address: Ssa, ty: Ty, expected: u8) -> Result<Ssa, Reject> {
        // The list is live and nothing else runs while native code does: the VM rewrites
        // the address in `scratch` after anything that can move or change the items.
        let flags = MemFlagsData::trusted();
        let tag = self.fb.ins().uload8(I64, flags, address, layout.tag);
        let unexpected = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, i64::from(expected));
        self.guard(unexpected)?;
        Ok(match ty {
            Ty::Int => self.fb.ins().load(I64, flags, address, layout.int.1),
            Ty::Float => self.fb.ins().load(F64, flags, address, layout.float.1),
            Ty::Bool => self.fb.ins().load(I8, flags, address, layout.bool.1),
            Ty::None | Ty::Str | Ty::Strs => zero(&mut self.fb, Ty::None),
        })
    }

    /// Whether the [`Value`] at `address` is a number, bool or `None`, which a store may
    /// overwrite without releasing anything.
    fn holds_no_reference(&mut self, layout: ValueLayout, address: Ssa) -> Ssa {
        let tag = self.fb.ins().uload8(I64, MemFlagsData::trusted(), address, layout.tag);
        let mut plain = self.fb.ins().iconst(I8, 0);
        for expected in [layout.int.0, layout.float.0, layout.bool.0, layout.none] {
            let found = self.fb.ins().icmp_imm_s(IntCC::Equal, tag, i64::from(expected));
            plain = self.fb.ins().bor(plain, found);
        }
        plain
    }

    /// Writes `value` of type `ty` over the [`Value`] at `address`, which must hold no reference.
    ///
    /// The address comes from a shared borrow of the list's items that ended before native
    /// code ran; no Rust reference to them is live during the write.
    fn store_item(&mut self, layout: ValueLayout, address: Ssa, ty: Ty, value: Ssa) {
        let flags = MemFlagsData::trusted();
        let (tag, payload) = match ty {
            Ty::Int => (layout.int.0, Some(layout.int.1)),
            Ty::Float => (layout.float.0, Some(layout.float.1)),
            Ty::Bool => (layout.bool.0, Some(layout.bool.1)),
            Ty::None | Ty::Str | Ty::Strs => (layout.none, None),
        };
        let tag = self.fb.ins().iconst(I8, i64::from(tag));
        self.fb.ins().store(flags, tag, address, layout.tag);
        if let Some(offset) = payload {
            self.fb.ins().store(flags, value, address, offset);
        }
    }

    /// Reads an item of type `ty`, leaving for the interpreter when the index is out of
    /// range or the item is of another type. Strings go through [`Helpers::seq_str_item`].
    fn seq_item(&mut self, items: Ssa, len: Ssa, index: Ssa, ty: Ty) -> Result<StackValue, Reject> {
        if let Some((layout, expected)) = value_layout().and_then(|layout| Some((layout, layout.tag_of(ty)?))) {
            let address = self.item_address(items, len, index)?;
            let value = self.load_item(layout, address, ty, expected)?;
            return Ok(StackValue::Value(ty, value));
        }
        if ty == Ty::Str {
            let address = self.unit.request.helpers.seq_str_item as usize;
            let tag = self.call_helper(address, &[self.scratch, items, len, index]);
            let unexpected = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, type_tag(ty));
            self.guard(unexpected)?;
            return Ok(self.dict_value(ty));
        }
        let mut signature = Signature::new(self.unit.module.isa().default_call_conv());
        signature.params.extend([AbiParam::new(I64); 4]);
        signature.returns.push(AbiParam::new(I64));
        let signature = self.fb.import_signature(signature);
        let address = seq_item as extern "C" fn(*const Value, i64, i64, *mut i64) -> i64 as usize;
        let address = self.fb.ins().iconst(I64, i64::try_from(address).unwrap_or_default());
        let out = self
            .fb
            .ins()
            .iadd_imm_s(self.scratch, i64::from(scratch_offset(Compiled::TEMP)));
        let call = self
            .fb
            .ins()
            .call_indirect(signature, address, &[items, len, index, out]);
        let tag = self.fb.inst_results(call)[0];
        // Out of range, or an item of another type: the interpreter redoes the instruction.
        let unexpected = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, type_tag(ty));
        self.guard(unexpected)?;
        Ok(StackValue::Value(
            ty,
            load_word(&mut self.fb, self.scratch, ty, Compiled::TEMP),
        ))
    }

    /// `GetIter` on a `range` native code built: compute its length as `range.__len__` does.
    fn get_iter(&mut self) -> Result<(), Reject> {
        if let StackValue::Strs { ptr, count } = self.top()? {
            self.pop()?;
            self.push(StackValue::StrsIter {
                next: ptr,
                remaining: count,
            });
            return Ok(());
        }
        let StackValue::Range { start, stop, step } = self.top()? else {
            return self.leave();
        };
        let ascending = self.fb.ins().icmp_imm_s(IntCC::SignedGreaterThan, step, 0);
        let low = self.fb.ins().select(ascending, start, stop);
        let high = self.fb.ins().select(ascending, stop, start);
        let non_empty = self.fb.ins().icmp(IntCC::SignedLessThan, low, high);
        // The distance and the step's magnitude are taken as unsigned, so neither overflows.
        let distance = self.fb.ins().isub(high, low);
        let negated = self.fb.ins().ineg(step);
        let magnitude = self.fb.ins().select(ascending, step, negated);
        let last = self.fb.ins().iadd_imm_s(distance, -1);
        let quotient = self.fb.ins().udiv(last, magnitude);
        let count = self.fb.ins().iadd_imm_s(quotient, 1);
        let zero = self.fb.ins().iconst(I64, 0);
        let remaining = self.fb.ins().select(non_empty, count, zero);
        // More than `i64::MAX` items: the interpreter decides what that means.
        let too_long = self.fb.ins().icmp_imm_s(IntCC::SignedLessThan, remaining, 0);
        self.guard(too_long)?;
        self.pop()?;
        self.push(StackValue::RangeIter {
            next: start,
            step,
            remaining,
        });
        Ok(())
    }

    fn return_value(&mut self) -> Result<(), Reject> {
        let Mode::Direct { key, ret, .. } = self.mode.clone() else {
            // A region leaves at the `ReturnValue` with the value on the stack.
            return self.leave();
        };
        let (types, tag, bits) = match self.top()? {
            StackValue::Value(ty, value) => {
                let tag = self.fb.ins().iconst(I64, type_tag(ty));
                (type_bit(ty), tag, self.pack(ty, value))
            }
            StackValue::Dynamic { types, tag, bits } => (types, tag, bits),
            _ => return self.leave(),
        };
        if types & !ret == 0 {
            self.fb.ins().return_(&[tag, bits]);
            self.stack = None;
            Ok(())
        } else {
            // Callers translated so far were compiled for fewer return types: start again.
            *self.unit.hints.returns.entry(key).or_default() |= types;
            Err(RETRY)
        }
    }

    /// Makes the top `count` stack entries single-typed, leaving for the interpreter when a
    /// value of several possible types is not of its one type other than `None`.
    ///
    /// Returns `false` when the instruction was handed to the interpreter instead.
    fn narrow(&mut self, count: usize) -> Result<bool, Reject> {
        let len = self.live()?.len();
        for depth in len.saturating_sub(count)..len {
            if let StackValue::Dynamic { types, tag, bits } = self.live()?[depth] {
                let Some(ty) = single_type(types & !type_bit(Ty::None)) else {
                    self.leave()?;
                    return Ok(false);
                };
                let other = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tag, type_tag(ty));
                self.guard(other)?;
                let value = self.unpack(ty, bits);
                self.live()?[depth] = StackValue::Value(ty, value);
            }
        }
        Ok(true)
    }

    /// The Python truth of the top of the stack as an `i8`, if native code can compute it.
    fn top_truth(&mut self) -> Result<Option<Ssa>, Reject> {
        Ok(match self.top()? {
            StackValue::Value(ty, value) => Some(self.truth(ty, value)),
            StackValue::Str { len, .. } | StackValue::Strs { count: len, .. } => {
                Some(self.fb.ins().icmp_imm_s(IntCC::NotEqual, len, 0))
            }
            StackValue::Dynamic { types, tag, bits } => match single_type(types & !type_bit(Ty::None)) {
                // `None` is false; its bits are zero, which is false for every other type too.
                Some(ty) => {
                    let value = self.unpack(ty, bits);
                    let truth = self.truth(ty, value);
                    let is_none = self.fb.ins().icmp_imm_s(IntCC::Equal, tag, type_tag(Ty::None));
                    let never = self.fb.ins().iconst(I8, 0);
                    Some(self.fb.ins().select(is_none, never, truth))
                }
                None => None,
            },
            _ => None,
        })
    }

    /// The 64 bits a direct function returns for a value of type `ty`.
    fn pack(&mut self, ty: Ty, value: Ssa) -> Ssa {
        match ty {
            // A string is two words and is never packed.
            Ty::Int | Ty::Str | Ty::Strs => value,
            Ty::Float => self.fb.ins().bitcast(I64, MemFlagsData::new(), value),
            Ty::Bool | Ty::None => self.fb.ins().uextend(I64, value),
        }
    }

    /// The value of type `ty` a direct function returned as 64 bits.
    fn unpack(&mut self, ty: Ty, bits: Ssa) -> Ssa {
        match ty {
            Ty::Int | Ty::Str | Ty::Strs => bits,
            Ty::Float => self.fb.ins().bitcast(F64, MemFlagsData::new(), bits),
            Ty::Bool => self.fb.ins().ireduce(I8, bits),
            Ty::None => self.fb.ins().iconst(I8, 0),
        }
    }

    fn binary(&mut self, op: Binary) -> Result<(), Reject> {
        self.coerce_pair()?;
        let stack = self.live()?;
        if let [
            ..,
            StackValue::Str { ptr: lhs, len: lhs_len },
            StackValue::Str { ptr: rhs, len: rhs_len },
        ] = stack[..]
            && op == Binary::Add
        {
            let arena = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::ARENA);
            let address = str_concat as extern "C" fn(*mut Arena, *const u8, i64, *const u8, i64) -> i64 as usize;
            let ptr = self.call_helper(address, &[arena, lhs, lhs_len, rhs, rhs_len]);
            self.guard_zero(ptr)?;
            let len = self.fb.ins().iadd(lhs_len, rhs_len);
            self.charge(len);
            self.pop()?;
            self.pop()?;
            self.push(StackValue::Str { ptr, len });
            return Ok(());
        }
        let [.., StackValue::Value(lhs_ty, lhs), StackValue::Value(rhs_ty, rhs)] = stack[..] else {
            return self.leave();
        };
        let result = match (lhs_ty, rhs_ty) {
            (Ty::Int, Ty::Int) => self.int_binary(op, lhs, rhs)?,
            (Ty::Int | Ty::Float, Ty::Int | Ty::Float) => self.float_binary(op, lhs_ty, lhs, rhs_ty, rhs)?,
            _ => None,
        };
        match result {
            Some(result) => {
                self.pop()?;
                self.pop()?;
                self.push(result);
                Ok(())
            }
            None => self.leave(),
        }
    }

    /// Lowers an `int <op> int`; `None` when native code cannot match the interpreter.
    fn int_binary(&mut self, op: Binary, lhs: Ssa, rhs: Ssa) -> Result<Option<StackValue>, Reject> {
        let value = match op {
            Binary::Add | Binary::Sub | Binary::Mul => {
                let (value, overflow) = match op {
                    Binary::Add => self.fb.ins().sadd_overflow(lhs, rhs),
                    Binary::Sub => self.fb.ins().ssub_overflow(lhs, rhs),
                    _ => self.fb.ins().smul_overflow(lhs, rhs),
                };
                // The result is a long int: the interpreter redoes the operation.
                self.guard(overflow)?;
                value
            }
            Binary::Div => {
                let zero = self.fb.ins().icmp_imm_s(IntCC::Equal, rhs, 0);
                self.guard(zero)?;
                // Float division of two exactly converted ints is correctly rounded, as Python's is.
                let lhs = self.exact_float(lhs)?;
                let rhs = self.exact_float(rhs)?;
                let value = self.fb.ins().fdiv(lhs, rhs);
                return Ok(Some(StackValue::Value(Ty::Float, value)));
            }
            Binary::FloorDiv | Binary::Mod => {
                let zero = self.fb.ins().icmp_imm_s(IntCC::Equal, rhs, 0);
                self.guard(zero)?;
                // `i64::MIN // -1` overflows; leave every `-1` divisor of it to the interpreter.
                let min = self.fb.ins().icmp_imm_s(IntCC::Equal, lhs, i64::MIN);
                let minus_one = self.fb.ins().icmp_imm_s(IntCC::Equal, rhs, -1);
                let overflow = self.fb.ins().band(min, minus_one);
                self.guard(overflow)?;
                // Python rounds towards negative infinity: adjust when the remainder is
                // non-zero and its sign differs from the divisor's.
                let remainder = self.fb.ins().srem(lhs, rhs);
                let non_zero = self.fb.ins().icmp_imm_s(IntCC::NotEqual, remainder, 0);
                let signs = self.fb.ins().bxor(remainder, rhs);
                let differ = self.fb.ins().icmp_imm_s(IntCC::SignedLessThan, signs, 0);
                let adjust = self.fb.ins().band(non_zero, differ);
                if op == Binary::Mod {
                    let adjusted = self.fb.ins().iadd(remainder, rhs);
                    self.fb.ins().select(adjust, adjusted, remainder)
                } else {
                    let quotient = self.fb.ins().sdiv(lhs, rhs);
                    let adjust = self.fb.ins().uextend(I64, adjust);
                    self.fb.ins().isub(quotient, adjust)
                }
            }
            Binary::And => self.fb.ins().band(lhs, rhs),
            Binary::Or => self.fb.ins().bor(lhs, rhs),
            Binary::Xor => self.fb.ins().bxor(lhs, rhs),
            Binary::LShift => {
                // Negative counts raise, and counts of 64 or more always overflow.
                let bad_count = self.fb.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, rhs, 63);
                self.guard(bad_count)?;
                let value = self.fb.ins().ishl(lhs, rhs);
                let back = self.fb.ins().sshr(value, rhs);
                let overflow = self.fb.ins().icmp(IntCC::NotEqual, back, lhs);
                self.guard(overflow)?;
                value
            }
            // A literal exponent of 2 or 3 is one or two multiplications.
            Binary::Pow if matches!(self.int_constant(rhs), Some(2 | 3)) => {
                let (mut value, overflow) = self.fb.ins().smul_overflow(lhs, lhs);
                self.guard(overflow)?;
                if self.int_constant(rhs) == Some(3) {
                    let (cube, overflow) = self.fb.ins().smul_overflow(value, lhs);
                    self.guard(overflow)?;
                    value = cube;
                }
                value
            }
            Binary::Pow => {
                let out = self.temp_address();
                let address = int_pow as extern "C" fn(i64, i64, *mut i64) -> i64 as usize;
                let status = self.call_helper(address, &[lhs, rhs, out]);
                // A negative exponent gives a float and an overflow a long int.
                self.guard(status)?;
                load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::TEMP)
            }
            Binary::RShift => {
                let negative = self.fb.ins().icmp_imm_s(IntCC::SignedLessThan, rhs, 0);
                self.guard(negative)?;
                let limit = self.fb.ins().iconst(I64, 63);
                let count = self.fb.ins().umin(rhs, limit);
                self.fb.ins().sshr(lhs, count)
            }
        };
        Ok(Some(StackValue::Value(Ty::Int, value)))
    }

    /// Lowers an arithmetic operation with at least one float operand.
    fn float_binary(
        &mut self,
        op: Binary,
        lhs_ty: Ty,
        lhs: Ssa,
        rhs_ty: Ty,
        rhs: Ssa,
    ) -> Result<Option<StackValue>, Reject> {
        if !matches!(op, Binary::Add | Binary::Sub | Binary::Mul | Binary::Div | Binary::Pow) {
            return Ok(None);
        }
        // `x ** 2` is one correctly rounded multiplication, as `pow` is for a square; a cube
        // would round twice and can differ from `pow` in the last bit.
        let square = op == Binary::Pow && rhs_ty == Ty::Int && self.int_constant(rhs) == Some(2);
        let lhs = self.as_float(lhs_ty, lhs);
        let rhs = self.as_float(rhs_ty, rhs);
        if square {
            let value = self.fb.ins().fmul(lhs, lhs);
            // An overflow raises `OverflowError`, which the interpreter does.
            let magnitude = self.fb.ins().fabs(value);
            let infinity = self.fb.ins().f64const(f64::INFINITY);
            let infinite = self.fb.ins().fcmp(FloatCC::Equal, magnitude, infinity);
            self.guard(infinite)?;
            return Ok(Some(StackValue::Value(Ty::Float, value)));
        }
        if op == Binary::Pow {
            let (base, exp) = (self.pack(Ty::Float, lhs), self.pack(Ty::Float, rhs));
            let out = self.temp_address();
            let address = float_pow_bits as extern "C" fn(i64, i64, *mut i64) -> i64 as usize;
            let status = self.call_helper(address, &[base, exp, out]);
            // An error, or a complex result: the interpreter redoes the operation.
            self.guard(status)?;
            let value = load_word(&mut self.fb, self.scratch, Ty::Float, Compiled::TEMP);
            return Ok(Some(StackValue::Value(Ty::Float, value)));
        }
        let value = match op {
            Binary::Add => self.fb.ins().fadd(lhs, rhs),
            Binary::Sub => self.fb.ins().fsub(lhs, rhs),
            Binary::Mul => self.fb.ins().fmul(lhs, rhs),
            _ => {
                let zero = self.fb.ins().f64const(0.0);
                let by_zero = self.fb.ins().fcmp(FloatCC::Equal, rhs, zero);
                self.guard(by_zero)?;
                self.fb.ins().fdiv(lhs, rhs)
            }
        };
        Ok(Some(StackValue::Value(Ty::Float, value)))
    }

    fn compare(&mut self, op: Compare) -> Result<(), Reject> {
        if matches!(
            op,
            Compare::Eq | Compare::Ne | Compare::Lt | Compare::Le | Compare::Gt | Compare::Ge
        ) {
            self.coerce_pair()?;
        }
        let stack = self.live()?;
        // A value of several possible types against `None`: compare its type tag.
        if let [.., StackValue::Dynamic { tag, .. }, StackValue::Value(Ty::None, _)]
        | [.., StackValue::Value(Ty::None, _), StackValue::Dynamic { tag, .. }] = stack[..]
            && let Some(cc) = match op {
                Compare::Eq | Compare::Is => Some(IntCC::Equal),
                Compare::Ne | Compare::IsNot => Some(IntCC::NotEqual),
                _ => None,
            }
        {
            let result = self.fb.ins().icmp_imm_s(cc, tag, type_tag(Ty::None));
            self.pop()?;
            self.pop()?;
            self.push(StackValue::Value(Ty::Bool, result));
            return Ok(());
        }
        if !self.narrow(2)? {
            return Ok(());
        }
        // `key in dict` for an int key: the dict is the right operand.
        let str_key = match &self.live()?[..] {
            [.., key @ StackValue::Str { .. }, StackValue::Sequence(slot)] => Some((key.clone(), *slot)),
            _ => None,
        };
        if let Some((key, slot)) = str_key
            && matches!(op, Compare::In | Compare::NotIn)
            && self.unit.slots[slot].kind == SlotKind::Dict
        {
            let Some(tag) = self.dict_lookup(slot, &key) else {
                return self.leave();
            };
            let undecided = self.fb.ins().icmp_imm_s(IntCC::Equal, tag, -1);
            self.guard(undecided)?;
            let cc = if op == Compare::In {
                IntCC::NotEqual
            } else {
                IntCC::Equal
            };
            let result = self.fb.ins().icmp_imm_s(cc, tag, -2);
            self.pop()?;
            self.pop()?;
            self.push(StackValue::Value(Ty::Bool, result));
            return Ok(());
        }
        if let [.., StackValue::Value(Ty::Int, key), StackValue::Sequence(slot)] = self.live()?[..]
            && matches!(op, Compare::In | Compare::NotIn)
            && self.unit.slots[slot].kind == SlotKind::Dict
        {
            let dict = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::slot_word(slot));
            let address = dict_contains as extern "C" fn(*const Dict, i64) -> i64 as usize;
            let found = self.call_helper(address, &[dict, key]);
            let undecided = self.fb.ins().icmp_imm_s(IntCC::SignedLessThan, found, 0);
            self.guard(undecided)?;
            let cc = if op == Compare::In {
                IntCC::NotEqual
            } else {
                IntCC::Equal
            };
            let result = self.fb.ins().icmp_imm_s(cc, found, 0);
            self.pop()?;
            self.pop()?;
            self.push(StackValue::Value(Ty::Bool, result));
            return Ok(());
        }
        let stack = self.live()?;
        let string_result = match stack[..] {
            [
                ..,
                StackValue::Str { ptr: lhs, len: lhs_len },
                StackValue::Str { ptr: rhs, len: rhs_len },
            ] => {
                let args = [lhs, lhs_len, rhs, rhs_len];
                // A comparison reads at most the left string; a search reads the right one.
                self.charge(if matches!(op, Compare::In | Compare::NotIn) {
                    rhs_len
                } else {
                    lhs_len
                });
                Some(match op {
                    Compare::Is | Compare::IsNot => return self.leave(),
                    // `needle in haystack`: the haystack is the right operand.
                    Compare::In | Compare::NotIn => {
                        let address = str_contains as extern "C" fn(*const u8, i64, *const u8, i64) -> i64 as usize;
                        let found = self.call_helper(address, &args);
                        let cc = if op == Compare::In {
                            IntCC::NotEqual
                        } else {
                            IntCC::Equal
                        };
                        self.fb.ins().icmp_imm_s(cc, found, 0)
                    }
                    _ => {
                        let address = str_cmp as extern "C" fn(*const u8, i64, *const u8, i64) -> i64 as usize;
                        let order = self.call_helper(address, &args);
                        self.fb.ins().icmp_imm_s(op.int_cc(), order, 0)
                    }
                })
            }
            // A string is never `None`.
            [.., StackValue::Str { .. }, StackValue::Value(Ty::None, _)]
            | [.., StackValue::Value(Ty::None, _), StackValue::Str { .. }] => match op {
                Compare::Eq | Compare::Is => Some(self.fb.ins().iconst(I8, 0)),
                Compare::Ne | Compare::IsNot => Some(self.fb.ins().iconst(I8, 1)),
                _ => return self.leave(),
            },
            _ => None,
        };
        if let Some(result) = string_result {
            self.pop()?;
            self.pop()?;
            self.push(StackValue::Value(Ty::Bool, result));
            return Ok(());
        }
        if matches!(op, Compare::In | Compare::NotIn) {
            return self.leave();
        }
        let stack = self.live()?;
        let [.., StackValue::Value(lhs_ty, lhs), StackValue::Value(rhs_ty, rhs)] = stack[..] else {
            return self.leave();
        };
        let identity = matches!(op, Compare::Is | Compare::IsNot);
        let equality = identity || matches!(op, Compare::Eq | Compare::Ne);
        let result = match (lhs_ty, rhs_ty) {
            // `None` equals and is only itself among the types native code holds.
            (Ty::None, _) | (_, Ty::None) if equality => {
                let same = (lhs_ty == rhs_ty) == matches!(op, Compare::Eq | Compare::Is);
                self.fb.ins().iconst(I8, i64::from(same))
            }
            // Identity of ints and floats is the interpreter's business.
            _ if identity && lhs_ty != Ty::Bool => return self.leave(),
            (Ty::Int, Ty::Int) => self.fb.ins().icmp(op.int_cc(), lhs, rhs),
            (Ty::Bool, Ty::Bool) if equality => self.fb.ins().icmp(op.int_cc(), lhs, rhs),
            (Ty::Float, Ty::Float) => self.fb.ins().fcmp(op.float_cc(), lhs, rhs),
            // Python compares an int with a float exactly, which converting the int only
            // does while it is small enough to convert without rounding.
            (Ty::Int, Ty::Float) => {
                let lhs = self.exact_float(lhs)?;
                self.fb.ins().fcmp(op.float_cc(), lhs, rhs)
            }
            (Ty::Float, Ty::Int) => {
                let rhs = self.exact_float(rhs)?;
                self.fb.ins().fcmp(op.float_cc(), lhs, rhs)
            }
            _ => return self.leave(),
        };
        self.pop()?;
        self.pop()?;
        self.push(StackValue::Value(Ty::Bool, result));
        Ok(())
    }

    fn jump(&mut self, ip: usize, target: usize) -> Result<(), Reject> {
        if target > ip {
            let block = self.edge(target)?;
            self.fb.ins().jump(block, &[]);
        } else if !self.translated.contains(&target) {
            // A jump to code before the header that nothing has reached yet: the back-edge of
            // an enclosing loop. The interpreter takes it, which counts towards that loop's region.
            let stack = self.live()?.clone();
            self.exit(ip, &stack)?;
        } else if matches!(self.mode, Mode::Region { .. }) {
            // A back-edge: spend fuel, and return to the interpreter when it runs out so the
            // loop cannot outrun the resource checks.
            self.back_edges += usize::from(target == self.cfg.header);
            let fuel = self.fb.use_var(self.fuel);
            let fuel = self.fb.ins().iadd_imm_s(fuel, -1);
            self.fb.def_var(self.fuel, fuel);
            let block = self.edge(target)?;
            let out_of_fuel = self.fb.create_block();
            self.fb.set_cold_block(out_of_fuel);
            // String work is charged to the fuel too, so it can pass zero.
            let more = self.fb.ins().icmp_imm_s(IntCC::SignedGreaterThan, fuel, 0);
            self.fb.ins().brif(more, block, &[], out_of_fuel, &[]);
            self.fb.switch_to_block(out_of_fuel);
            let stack = self.live()?.clone();
            self.exit(target, &stack)?;
        } else {
            self.back_edges += 1;
            self.poll();
            let block = self.edge(target)?;
            self.fb.ins().jump(block, &[]);
        }
        self.stack = None;
        Ok(())
    }

    fn jump_if(&mut self, ip: usize, when: bool, keep: bool, target: usize, next: usize) -> Result<(), Reject> {
        if target <= ip {
            return Err("conditional back-edge");
        }
        let top = self.top()?;
        if top.is_boxed() && matches!(self.mode, Mode::Region { .. }) {
            // The VM computes the truth; a value on its stack is dropped where the jump pops it.
            let on_stack = matches!(top, StackValue::Obj);
            let truth = self.boxed_truth(keep && on_stack)?;
            let taken = if keep {
                self.edge(target)?
            } else {
                self.pop()?;
                self.edge(target)?
            };
            let dropped = keep && on_stack;
            let fallthrough = if dropped {
                self.fb.create_block()
            } else {
                if keep {
                    self.pop()?;
                }
                self.edge(next)?
            };
            if when {
                self.fb.ins().brif(truth, taken, &[], fallthrough, &[]);
            } else {
                self.fb.ins().brif(truth, fallthrough, &[], taken, &[]);
            }
            if dropped {
                // The value the jump would have kept is still on the interpreter's stack.
                self.fb.switch_to_block(fallthrough);
                let stack = self.live()?.clone();
                let (operand, below) = stack.split_last().ok_or("stack underflow")?;
                self.emit_site(Action::Drop, slice::from_ref(operand), below, Vec::new(), &stack, None)?;
                self.pop()?;
                let block = self.edge(next)?;
                self.fb.ins().jump(block, &[]);
            }
            self.stack = None;
            return Ok(());
        }
        let Some(truth) = self.top_truth()? else {
            return self.exit_here();
        };
        // The jumping edge sees the tested value only for the `...OrPop` forms.
        let taken = if keep {
            self.edge(target)?
        } else {
            self.pop()?;
            self.edge(target)?
        };
        if keep {
            self.pop()?;
        }
        let fallthrough = self.edge(next)?;
        if when {
            self.fb.ins().brif(truth, taken, &[], fallthrough, &[]);
        } else {
            self.fb.ins().brif(truth, fallthrough, &[], taken, &[]);
        }
        self.stack = None;
        Ok(())
    }

    fn for_iter(&mut self, target: usize) -> Result<(), Reject> {
        match self.top()? {
            // The region's own iterator: leave at this `ForIter` once it is exhausted, so the
            // interpreter pops it and takes the loop's exit.
            StackValue::Iter => {
                if let Mode::Region {
                    iterator: Iterating::Other,
                    ..
                } = self.mode
                {
                    // The VM advances the iterator; once exhausted it pops it and says where
                    // the interpreter resumes.
                    let len = self.live()?.len();
                    self.settle(len)?;
                    let stack = self.live()?.clone();
                    let results = self.result_hints(self.ins_ip + 3, 1);
                    self.emit_site(Action::ForIter, &[], &stack, results.clone(), &stack, None)?;
                    self.push_results(&results);
                    return Ok(());
                }
                if let Mode::Region {
                    iterator: Iterating::Str,
                    ..
                } = self.mode
                {
                    // `iter_next` is the byte index, `iter_remaining` the length, `iter_step` the bytes.
                    let index = self.fb.use_var(self.iter_next);
                    let len = self.fb.use_var(self.iter_remaining);
                    let bytes = self.fb.use_var(self.iter_step);
                    let exhausted = self.fb.ins().icmp(IntCC::SignedGreaterThanOrEqual, index, len);
                    self.guard(exhausted)?;
                    let ptr = self.fb.ins().iadd(bytes, index);
                    let one = self.fb.ins().iconst(I64, 1);
                    let next = self.fb.ins().iadd_imm_s(index, 1);
                    self.fb.def_var(self.iter_next, next);
                    self.push(StackValue::Str { ptr, len: one });
                    return Ok(());
                }
                if let Mode::Region {
                    iterator: iterator @ (Iterating::Lazy(..) | Iterating::Counted(_)),
                    ..
                } = self.mode
                {
                    // A source spent, or an item of another type: the interpreter takes this
                    // step, with nothing advanced since the indexes are stored last.
                    let pair = match iterator {
                        Iterating::Lazy(first, second) => {
                            let (first, first_next) = self.lazy_item(0, first)?;
                            let (second, second_next) = self.lazy_item(1, second)?;
                            store_word(&mut self.fb, self.scratch, Ty::Int, first_next, Compiled::LAZY + 2);
                            store_word(&mut self.fb, self.scratch, Ty::Int, second_next, Compiled::LAZY + 5);
                            [first, second]
                        }
                        Iterating::Counted(item) => {
                            let count = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::LAZY + 5);
                            // The count after `i64::MAX` is a long int.
                            let last = self.fb.ins().icmp_imm_s(IntCC::Equal, count, i64::MAX);
                            self.guard(last)?;
                            let (item, next) = self.lazy_item(0, item)?;
                            store_word(&mut self.fb, self.scratch, Ty::Int, next, Compiled::LAZY + 2);
                            let counted = self.fb.ins().iadd_imm_s(count, 1);
                            store_word(&mut self.fb, self.scratch, Ty::Int, counted, Compiled::LAZY + 5);
                            [StackValue::Value(Ty::Int, count), item]
                        }
                        _ => return Err("not a lazy iterator"),
                    };
                    // `native_iterator` checked that the next instruction unpacks it.
                    self.push(StackValue::Tuple(Rc::new(pair)));
                    return Ok(());
                }
                if let Mode::Region {
                    iterator: Iterating::Pairs(first, second),
                    ..
                } = self.mode
                {
                    let index = self.fb.use_var(self.iter_next);
                    let len = self.fb.use_var(self.iter_remaining);
                    let items = self.fb.use_var(self.iter_step);
                    let exhausted = self.fb.ins().icmp(IntCC::SignedGreaterThanOrEqual, index, len);
                    self.guard(exhausted)?;
                    let address = self.unit.request.helpers.pair_item as usize;
                    let tags = self.call_helper(address, &[self.scratch, items, len, index]);
                    // Not a pair of these types: the interpreter takes this item.
                    let expected = 16 * type_tag(first) + type_tag(second);
                    let unexpected = self.fb.ins().icmp_imm_s(IntCC::NotEqual, tags, expected);
                    self.guard(unexpected)?;
                    let pair = [
                        StackValue::Value(first, load_word(&mut self.fb, self.scratch, first, Compiled::TEMP)),
                        StackValue::Value(
                            second,
                            load_word(&mut self.fb, self.scratch, second, Compiled::TEMP_LEN),
                        ),
                    ];
                    let next = self.fb.ins().iadd_imm_s(index, 1);
                    self.fb.def_var(self.iter_next, next);
                    // `native_iterator` checked that the next instruction unpacks it.
                    self.push(StackValue::Tuple(Rc::new(pair)));
                    return Ok(());
                }
                if let Mode::Region {
                    iterator: Iterating::Sequence(Some(ty)),
                    ..
                } = self.mode
                {
                    // `iter_next` is the index, `iter_remaining` the count, `iter_step` the items.
                    let index = self.fb.use_var(self.iter_next);
                    let len = self.fb.use_var(self.iter_remaining);
                    let items = self.fb.use_var(self.iter_step);
                    let exhausted = self.fb.ins().icmp(IntCC::SignedGreaterThanOrEqual, index, len);
                    self.guard(exhausted)?;
                    let item = self.seq_item(items, len, index, ty)?;
                    let next = self.fb.ins().iadd_imm_s(index, 1);
                    self.fb.def_var(self.iter_next, next);
                    self.push(item);
                    return Ok(());
                }
                let remaining = self.fb.use_var(self.iter_remaining);
                let exhausted = self.fb.ins().icmp_imm_s(IntCC::Equal, remaining, 0);
                self.guard(exhausted)?;
                let item = self.fb.use_var(self.iter_next);
                let step = self.fb.use_var(self.iter_step);
                let (next, remaining) = self.advance(item, step, remaining);
                self.fb.def_var(self.iter_remaining, remaining);
                self.fb.def_var(self.iter_next, next);
                self.push(StackValue::Value(Ty::Int, item));
                Ok(())
            }
            StackValue::RangeIter { next, step, remaining } => {
                self.pop()?;
                let done = self.edge(target)?;
                let more = self.fb.create_block();
                self.fb.ins().brif(remaining, more, &[], done, &[]);
                self.fb.switch_to_block(more);
                let item = next;
                let (next, remaining) = self.advance(item, step, remaining);
                self.push(StackValue::RangeIter { next, step, remaining });
                self.push(StackValue::Value(Ty::Int, item));
                Ok(())
            }
            StackValue::StrsIter { next, remaining } => {
                self.pop()?;
                let done = self.edge(target)?;
                let more = self.fb.create_block();
                self.fb.ins().brif(remaining, more, &[], done, &[]);
                self.fb.switch_to_block(more);
                let ptr = self.fb.ins().load(I64, MemFlagsData::trusted(), next, 0);
                let len = self.fb.ins().load(I64, MemFlagsData::trusted(), next, 8);
                let next = self.fb.ins().iadd_imm_s(next, 16);
                let remaining = self.fb.ins().iadd_imm_s(remaining, -1);
                self.push(StackValue::StrsIter { next, remaining });
                self.push(StackValue::Str { ptr, len });
                Ok(())
            }
            StackValue::Obj if matches!(self.mode, Mode::Region { .. }) => {
                let len = self.live()?.len();
                self.settle(len)?;
                let stack = self.live()?.clone();
                let mut done = stack.clone();
                done.pop();
                let results = self.result_hints(self.ins_ip + 3, 1);
                self.emit_site(
                    Action::ForIter,
                    &[],
                    &stack,
                    results.clone(),
                    &stack,
                    Some((target, done)),
                )?;
                self.push_results(&results);
                Ok(())
            }
            _ => self.exit_here(),
        }
    }

    /// Steps a range iterator as `RangeIterator` does: it never steps past the last value,
    /// where the add could overflow.
    fn advance(&mut self, item: Ssa, step: Ssa, remaining: Ssa) -> (Ssa, Ssa) {
        let remaining = self.fb.ins().iadd_imm_s(remaining, -1);
        let stepped = self.fb.ins().iadd(item, step);
        let next = self.fb.ins().select(remaining, stepped, item);
        (next, remaining)
    }

    /// Converts a value to its Python truth as an `i8` 0 or 1.
    fn truth(&mut self, ty: Ty, value: Ssa) -> Ssa {
        match ty {
            Ty::Bool => value,
            Ty::None => self.fb.ins().iconst(I8, 0),
            Ty::Int | Ty::Str | Ty::Strs => self.fb.ins().icmp_imm_s(IntCC::NotEqual, value, 0),
            // NaN is truthy, and compares unequal to zero.
            Ty::Float => {
                let zero = self.fb.ins().f64const(0.0);
                self.fb.ins().fcmp(FloatCC::NotEqual, value, zero)
            }
        }
    }

    /// Converts an arithmetic operand to `f64`, rounding a large int as `float(int)` does.
    fn as_float(&mut self, ty: Ty, value: Ssa) -> Ssa {
        if ty == Ty::Float {
            value
        } else {
            self.fb.ins().fcvt_from_sint(F64, value)
        }
    }

    /// Converts an int to `f64`, leaving for the interpreter when the conversion would round.
    fn exact_float(&mut self, value: Ssa) -> Result<Ssa, Reject> {
        let shifted = self.fb.ins().iadd_imm_s(value, EXACT_FLOAT_INT);
        let inexact = self
            .fb
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThan, shifted, 2 * EXACT_FLOAT_INT);
        self.guard(inexact)?;
        Ok(self.fb.ins().fcvt_from_sint(F64, value))
    }

    /// Counts one call or back-edge of a direct function, asking the VM whether the time limit
    /// has passed every [`POLL_INTERVAL`] of them and bailing if it has.
    fn poll(&mut self) {
        let fuel = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::POLL_FUEL);
        let fuel = self.fb.ins().iadd_imm_s(fuel, -1);
        store_word(&mut self.fb, self.scratch, Ty::Int, fuel, Compiled::POLL_FUEL);
        let ask = self.fb.create_block();
        let carry_on = self.fb.create_block();
        self.fb.set_cold_block(ask);
        let more = self.fb.ins().icmp_imm_s(IntCC::SignedGreaterThan, fuel, 0);
        self.fb.ins().brif(more, carry_on, &[], ask, &[]);

        self.fb.switch_to_block(ask);
        let refill = self.fb.ins().iconst(I64, POLL_INTERVAL);
        store_word(&mut self.fb, self.scratch, Ty::Int, refill, Compiled::POLL_FUEL);
        let tracker = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::TRACKER);
        let mut signature = Signature::new(self.unit.module.isa().default_call_conv());
        signature.params.push(AbiParam::new(I64));
        signature.returns.push(AbiParam::new(I64));
        let signature = self.fb.import_signature(signature);
        let address = poll as extern "C" fn(*const ResourceTracker) -> i64 as usize;
        let address = self.fb.ins().iconst(I64, i64::try_from(address).unwrap_or_default());
        let call = self.fb.ins().call_indirect(signature, address, &[tracker]);
        let stop = self.fb.inst_results(call)[0];
        self.fb.ins().brif(stop, self.leave_block, &[], carry_on, &[]);
        self.fb.switch_to_block(carry_on);
    }

    /// Charges work on `len` bytes of a string to the fuel that returns control to the VM's
    /// resource checks: one unit, the cost of a back-edge, per 256 bytes.
    fn charge(&mut self, len: Ssa) {
        let cost = self.fb.ins().ushr_imm_u(len, 8);
        match self.mode {
            Mode::Region { .. } => {
                let fuel = self.fb.use_var(self.fuel);
                let fuel = self.fb.ins().isub(fuel, cost);
                self.fb.def_var(self.fuel, fuel);
            }
            Mode::Direct { .. } => {
                let fuel = load_word(&mut self.fb, self.scratch, Ty::Int, Compiled::POLL_FUEL);
                let fuel = self.fb.ins().isub(fuel, cost);
                store_word(&mut self.fb, self.scratch, Ty::Int, fuel, Compiled::POLL_FUEL);
            }
        }
    }

    /// Leaves for the interpreter when `fail` is non-zero, resuming at the start of the
    /// instruction being translated.
    fn guard(&mut self, fail: Ssa) -> Result<(), Reject> {
        match self.mode {
            Mode::Direct { .. } => self.branch_to_leave(fail),
            Mode::Region { .. } => {
                let leave = self.fb.create_block();
                let stay = self.fb.create_block();
                self.fb.set_cold_block(leave);
                self.fb.ins().brif(fail, leave, &[], stay, &[]);
                self.fb.switch_to_block(leave);
                let stack = self.ins_stack.clone();
                self.exit(self.ins_ip, &stack)?;
                self.fb.switch_to_block(stay);
            }
        }
        Ok(())
    }

    /// Branches to the leave block when `fail` is non-zero, without recording an exit.
    fn branch_to_leave(&mut self, fail: Ssa) {
        let stay = self.fb.create_block();
        self.fb.ins().brif(fail, self.leave_block, &[], stay, &[]);
        self.fb.switch_to_block(stay);
    }

    /// Has the VM run the instruction being translated: through a site, after which native
    /// code carries on, or else by leaving for the interpreter.
    fn leave(&mut self) -> Result<(), Reject> {
        let nested = self
            .ins_stack
            .iter()
            .any(|value| matches!(value, StackValue::Item { .. }));
        match (self.step_effect.take(), &self.mode) {
            (Some(effect), Mode::Region { .. }) if self.in_loop() && !nested => {
                self.stack = Some(self.ins_stack.clone());
                self.step(effect)
            }
            _ => self.exit_here(),
        }
    }

    /// Hands the instruction being translated to the interpreter; the rest of the block is dead.
    fn exit_here(&mut self) -> Result<(), Reject> {
        self.step_effect = None;
        match self.mode {
            Mode::Direct { .. } => {
                self.fb.ins().jump(self.leave_block, &[]);
            }
            Mode::Region { .. } => {
                let stack = self.ins_stack.clone();
                self.exit(self.ins_ip, &stack)?;
            }
        }
        self.stack = None;
        Ok(())
    }

    /// Ends the current block of a region by leaving at `resume` with `stack` for the VM to push.
    fn exit(&mut self, resume: usize, stack: &[StackValue]) -> Result<(), Reject> {
        if matches!(self.mode, Mode::Direct { .. }) {
            return Err("exit from a direct function");
        }
        // A nested item not yet read: resume at the subscript that produced it, which the
        // interpreter redoes along with the loads that followed.
        let rewritten = stack.iter().position(|value| matches!(value, StackValue::Item { .. }));
        if let Some(at) = rewritten
            && let StackValue::Item {
                slot, index, resume, ..
            } = stack[at]
        {
            let mut before = stack[..at].to_vec();
            before.extend([StackValue::Sequence(slot), StackValue::Value(Ty::Int, index)]);
            return self.exit(resume, &before);
        }
        let mut word = Compiled::EXIT_STACK;
        let mut shapes = Vec::with_capacity(stack.len());
        for value in stack {
            // The region's iterator is already on the interpreter's stack.
            if !matches!(value, StackValue::Iter) {
                shapes.push(self.materialize(value, &mut word)?);
            }
        }
        let index = self.unit.exits.len();
        self.unit.exits.push(Exit { resume, stack: shapes });
        let index = self.fb.ins().iconst(I64, i64::try_from(index).unwrap_or_default());
        self.fb.def_var(self.exit_index, index);
        self.fb.ins().jump(self.leave_block, &[]);
        Ok(())
    }

    /// Stores one operand-stack value's words from `*word` on and describes it for the VM.
    fn materialize(&mut self, value: &StackValue, word: &mut usize) -> Result<Materialize, Reject> {
        let mut put = |this: &mut Self, ty: Ty, value: Ssa| {
            if this.dry {
                Ok(())
            } else if *word >= Compiled::EXIT_STACK + Compiled::EXIT_WORDS {
                Err("operand stack too deep to leave with")
            } else {
                store_word(&mut this.fb, this.scratch, ty, value, *word);
                *word += 1;
                Ok(())
            }
        };
        Ok(match value {
            StackValue::Iter => return Err("the region's iterator cannot be rebuilt"),
            StackValue::Obj => Materialize::OnStack,
            StackValue::Var(index) => Materialize::Slot(self.unit.slots[*index].slot),
            StackValue::Const(index) => Materialize::Slot(SlotRef::Const(None, *index)),
            StackValue::Item { .. } => return Err("a nested item cannot be rebuilt"),
            StackValue::Value(Ty::None, _) => Materialize::Value(Ty::None),
            StackValue::Value(ty, value) => {
                put(self, *ty, *value)?;
                Materialize::Value(*ty)
            }
            StackValue::RangeIter { next, step, remaining } => {
                for value in [next, step, remaining] {
                    put(self, Ty::Int, *value)?;
                }
                Materialize::RangeIter
            }
            StackValue::Range { start, stop, step } => {
                for value in [start, stop, step] {
                    put(self, Ty::Int, *value)?;
                }
                Materialize::Range
            }
            StackValue::Sequence(index) => Materialize::Slot(self.unit.slots[*index].slot),
            StackValue::Dynamic { tag, bits, .. } => {
                put(self, Ty::Int, *tag)?;
                put(self, Ty::Int, *bits)?;
                Materialize::Dynamic
            }
            StackValue::Str {
                ptr: first,
                len: second,
            }
            | StackValue::Strs {
                ptr: first,
                count: second,
            }
            | StackValue::StrsIter {
                next: first,
                remaining: second,
            } => {
                put(self, Ty::Int, *first)?;
                put(self, Ty::Int, *second)?;
                match value {
                    StackValue::Str { .. } => Materialize::Str,
                    StackValue::Strs { .. } => Materialize::Strs,
                    _ => Materialize::StrsIter,
                }
            }
            StackValue::Callable(Callee::Function(_), slot) => Materialize::Global(*slot),
            StackValue::Callable(Callee::Range, _) => Materialize::BuiltinRange,
            StackValue::Callable(Callee::Len, _) => Materialize::BuiltinLen,
            StackValue::Callable(Callee::Ord, _) => Materialize::BuiltinOrd,
            StackValue::Callable(Callee::Builtin(builtin), _) => Materialize::Builtin(*builtin),
            StackValue::Method(_, name) => Materialize::Method(*name),
            StackValue::Tuple(items) => {
                let mut shapes = Vec::with_capacity(items.len());
                for item in items.iter() {
                    shapes.push(self.materialize(item, word)?);
                }
                Materialize::Tuple(shapes)
            }
        })
    }

    /// Records the current stack as an incoming edge of the leader at `target`, storing it in
    /// the variables that block reads it from, and returns the leader's block.
    fn edge(&mut self, target: usize) -> Result<Block, Reject> {
        let stack = self.live()?.clone();
        let mut shape = Vec::with_capacity(stack.len());
        for (depth, value) in stack.iter().enumerate() {
            let value = &self.widen(target, depth, value)?;
            shape.push(match value {
                StackValue::Iter => StackTy::Iter,
                StackValue::Sequence(index) => StackTy::Sequence(*index),
                StackValue::Str {
                    ptr: first,
                    len: second,
                }
                | StackValue::Strs {
                    ptr: first,
                    count: second,
                }
                | StackValue::StrsIter {
                    next: first,
                    remaining: second,
                } => {
                    for (role, value) in [(1, first), (2, second)] {
                        let var = self.stack_var(depth, role, I64);
                        self.fb.def_var(var, *value);
                    }
                    match value {
                        StackValue::Str { .. } => StackTy::Str,
                        StackValue::Strs { .. } => StackTy::Strs,
                        _ => StackTy::StrsIter,
                    }
                }
                StackValue::Dynamic { types, tag, bits } => {
                    for (role, value) in [(1, tag), (2, bits)] {
                        let var = self.stack_var(depth, role, I64);
                        self.fb.def_var(var, *value);
                    }
                    StackTy::Dynamic(*types)
                }
                StackValue::Callable(callee, slot) => StackTy::Callable(*callee, *slot),
                StackValue::Method(method, name) => StackTy::Method(*method, *name),
                StackValue::Obj => StackTy::Obj,
                StackValue::Var(index) => StackTy::Var(*index),
                StackValue::Const(index) => StackTy::Const(*index),
                StackValue::Item { .. } => return Err("a nested item at a jump"),
                StackValue::Value(ty, value) => {
                    let var = self.stack_var(depth, 0, cranelift_type(*ty));
                    self.fb.def_var(var, *value);
                    StackTy::Value(*ty)
                }
                StackValue::RangeIter { next, step, remaining } => {
                    for (role, value) in [(1, next), (2, step), (3, remaining)] {
                        let var = self.stack_var(depth, role, I64);
                        self.fb.def_var(var, *value);
                    }
                    StackTy::RangeIter
                }
                StackValue::Range { .. } | StackValue::Tuple(_) => {
                    return Err("range or tuple live across a branch");
                }
            });
        }
        match self.edges.get(&target) {
            Some(known) if *known != shape => {
                // Where paths bring different types to one stack entry, the next attempt
                // carries it as a tagged value.
                let types = |ty: &StackTy| match ty {
                    StackTy::Value(ty) => Some(type_bit(*ty)),
                    StackTy::Dynamic(types) => Some(*types),
                    _ => None,
                };
                let mut widened = known.len() == shape.len();
                for (depth, (old, new)) in known.iter().zip(&shape).enumerate() {
                    match (types(old), types(new)) {
                        _ if old == new => {}
                        (Some(old), Some(new)) => {
                            let key = (self.ctx.clone(), target, depth);
                            *self.unit.hints.widen.entry(key).or_default() |= old | new;
                        }
                        _ => widened = false,
                    }
                }
                if widened {
                    Err(RETRY)
                } else {
                    Err("predecessors disagree on a block's operand stack")
                }
            }
            Some(_) => Ok(self.block(target)),
            None => {
                self.edges.insert(target, shape);
                Ok(self.block(target))
            }
        }
    }

    /// Turns a stack entry into a tagged value if an earlier attempt found that the paths into
    /// the block at `target` bring different types to it.
    fn widen(&mut self, target: usize, depth: usize, value: &StackValue) -> Result<StackValue, Reject> {
        let key = (self.ctx.clone(), target, depth);
        let Some(wide) = self.unit.hints.widen.get(&key).copied() else {
            return Ok(value.clone());
        };
        let (types, tag, bits) = match value {
            StackValue::Value(ty, value) => {
                let tag = self.fb.ins().iconst(I64, type_tag(*ty));
                (type_bit(*ty), tag, self.pack(*ty, *value))
            }
            StackValue::Dynamic { types, tag, bits } => (*types, *tag, *bits),
            other => return Ok(other.clone()),
        };
        if types & !wide == 0 {
            Ok(StackValue::Dynamic { types: wide, tag, bits })
        } else {
            self.unit.hints.widen.insert(key, wide | types);
            Err(RETRY)
        }
    }

    fn block(&mut self, ip: usize) -> Block {
        if let Some(block) = self.blocks.get(&ip) {
            *block
        } else {
            let block = self.fb.create_block();
            self.blocks.insert(ip, block);
            block
        }
    }

    /// The variable carrying part `role` of the stack entry at `depth` between blocks.
    fn stack_var(&mut self, depth: usize, role: u8, ty: Type) -> Variable {
        // A depth holds different types on different paths, so the type is part of the key.
        let role = role * 4
            + match ty {
                I64 => 0,
                F64 => 1,
                _ => 2,
            };
        if let Some(var) = self.stack_vars.get(&(depth, role)) {
            *var
        } else {
            let var = self.fb.declare_var(ty);
            self.stack_vars.insert((depth, role), var);
            var
        }
    }

    /// Whether the instruction being translated is in the loop body. Code after the loop gets
    /// no sites: one would move the region's globals out of registers for the whole loop.
    fn in_loop(&self) -> bool {
        self.ins_ip <= self.cfg.loop_end
    }

    /// The index of a variable among the region's slots.
    fn region_slot(&self, slot: SlotRef) -> Option<usize> {
        self.unit.slots[..self.unit.region_slots]
            .iter()
            .position(|info| info.slot == slot)
    }

    /// Whether a region keeps this variable in `scratch` rather than in a register.
    fn homed(&self, slot: SlotRef) -> bool {
        self.unit.hints.home_globals && matches!(self.mode, Mode::Region { .. }) && matches!(slot, SlotRef::Global(_))
    }

    /// Reads part of a variable: 0 its value, 1 its "was assigned" flag, 2 a string's length.
    fn var_part(&mut self, var: SlotVar, part: usize) -> Ssa {
        let ty = match part {
            0 => var.ty,
            1 => Ty::Bool,
            _ => Ty::Int,
        };
        match (var.home, part) {
            (Some(index), _) => load_word(&mut self.fb, self.scratch, ty, Compiled::slot_word(index) + part),
            (None, 0) => self.fb.use_var(var.value),
            (None, 1) => self.fb.use_var(var.flag.expect("variable has a flag")),
            (None, _) => self.fb.use_var(var.extra.expect("variable has a length")),
        }
    }

    /// Writes part of a variable, see [`Self::var_part`].
    fn set_var_part(&mut self, var: SlotVar, part: usize, value: Ssa) {
        let ty = match part {
            0 => var.ty,
            1 => Ty::Bool,
            _ => Ty::Int,
        };
        match (var.home, part) {
            (Some(index), _) => store_word(&mut self.fb, self.scratch, ty, value, Compiled::slot_word(index) + part),
            (None, 0) => self.fb.def_var(var.value, value),
            (None, 1) => self.fb.def_var(var.flag.expect("variable has a flag"), value),
            (None, _) => self.fb.def_var(var.extra.expect("variable has a length"), value),
        }
    }

    /// Emits a call of the VM's site helper for `action` on `operands`, with `below` under
    /// them, and continues only where it reports [`SITE_DONE`].
    ///
    /// `refused` is the stack to leave with at this instruction when nothing was done.
    /// `exhausted` is where a `ForIter` goes, and with what stack, when its iterator ends.
    fn emit_site(
        &mut self,
        action: Action,
        operands: &[StackValue],
        below: &[StackValue],
        results: Vec<Option<Ty>>,
        refused: &[StackValue],
        exhausted: Option<(usize, Vec<StackValue>)>,
    ) -> Result<(), Reject> {
        if !matches!(self.mode, Mode::Region { .. }) {
            return Err("site in a direct function");
        }
        // The VM reads and replaces typed globals in `scratch` if the site runs Python code.
        if !self.unit.hints.home_globals && self.cfg.slots.iter().any(|slot| matches!(slot, SlotRef::Global(_))) {
            self.unit.hints.home_globals = true;
            return Err(RETRY);
        }
        let mut word = Compiled::EXIT_STACK;
        let mut shapes = Vec::with_capacity(operands.len());
        for value in operands {
            shapes.push(self.materialize(value, &mut word)?);
        }
        self.dry = true;
        let mut below_shapes = Vec::with_capacity(below.len());
        for value in below.iter().filter(|value| !matches!(value, StackValue::Iter)) {
            let shape = self.materialize(value, &mut word);
            below_shapes.push(shape);
        }
        self.dry = false;
        let below_shapes = below_shapes.into_iter().collect::<Result<Vec<_>, _>>()?;
        let index = self.unit.sites.len();
        self.unit.sites.push(Site {
            ip: self.ins_ip,
            action,
            operands: shapes,
            below: below_shapes,
            results,
        });
        let index = self.fb.ins().iconst(I64, i64::try_from(index).unwrap_or_default());
        let address = self.unit.request.helpers.site as usize;
        let status = self.call_helper(address, &[self.scratch, index]);
        self.reload_iterator();
        let done = self.fb.ins().icmp_imm_s(IntCC::Equal, status, SITE_DONE);
        let [carry_on, other, refuse, rest] = [(); 4].map(|()| self.fb.create_block());
        for block in [other, refuse, rest] {
            self.fb.set_cold_block(block);
        }
        self.fb.ins().brif(done, carry_on, &[], other, &[]);
        self.fb.switch_to_block(other);
        let refusing = self.fb.ins().icmp_imm_s(IntCC::Equal, status, SITE_REFUSED);
        self.fb.ins().brif(refusing, refuse, &[], rest, &[]);
        self.fb.switch_to_block(refuse);
        self.exit(self.ins_ip, refused)?;
        self.fb.switch_to_block(rest);
        if let Some((target, stack)) = exhausted {
            let [ended, left] = [(); 2].map(|()| self.fb.create_block());
            self.fb.set_cold_block(left);
            let ending = self.fb.ins().icmp_imm_s(IntCC::Equal, status, SITE_EXHAUSTED);
            self.fb.ins().brif(ending, ended, &[], left, &[]);
            self.fb.switch_to_block(ended);
            let saved = self.stack.replace(stack);
            let block = self.edge(target)?;
            self.fb.ins().jump(block, &[]);
            self.stack = saved;
            self.fb.switch_to_block(left);
        }
        // The VM recorded what happens next; it needs the stack below the operands.
        self.exit(self.ins_ip, below)?;
        self.fb.switch_to_block(carry_on);
        Ok(())
    }

    /// Reads typed result `index` of the site just called.
    fn site_result(&mut self, index: usize, ty: Ty) -> StackValue {
        let word = Compiled::EXIT_STACK + 2 * index;
        let value = load_word(&mut self.fb, self.scratch, ty, word);
        match ty {
            Ty::Str => {
                let len = load_word(&mut self.fb, self.scratch, Ty::Int, word + 1);
                StackValue::Str { ptr: value, len }
            }
            _ => StackValue::Value(ty, value),
        }
    }

    /// Has the VM run the instruction being translated on the operands it takes.
    fn step(&mut self, effect: Effect) -> Result<(), Reject> {
        let len = self.live()?.len();
        let start = len.checked_sub(effect.pops).ok_or("stack underflow")?;
        if self.live()?[start..]
            .iter()
            .any(|value| matches!(value, StackValue::Iter))
        {
            return self.exit_here();
        }
        if effect.exact {
            // The instruction finds its target by depth, so everything below must be there.
            for index in 0..start {
                if self.live()?[index].is_boxed() || matches!(self.live()?[index], StackValue::Sequence(_)) {
                    self.pin(index)?;
                }
            }
        }
        self.settle(start)?;
        let stack = self.live()?.clone();
        let (below, operands) = stack.split_at(start);
        let results = if effect.truth {
            vec![Some(Ty::Bool)]
        } else {
            self.result_hints(self.ins_ip + effect.len, effect.pushes)
        };
        let action = Action::Step {
            layout: effect.layout,
            mutates: effect.mutates,
        };
        self.emit_site(action, operands, below, results.clone(), &stack, None)?;
        self.live()?.truncate(start);
        self.push_results(&results);
        Ok(())
    }

    /// Pushes what the site just called left: its typed results from the scratch words, the
    /// others as values on the interpreter's stack.
    fn push_results(&mut self, results: &[Option<Ty>]) {
        for (index, result) in results.iter().enumerate() {
            let value = match result {
                Some(ty) => self.site_result(index, *ty),
                None => StackValue::Obj,
            };
            self.push(value);
        }
    }

    /// The types to ask of the `count` values a site pushes, bottom first: that of the
    /// variable each is stored to straight away, where native code expects one.
    fn result_hints(&self, mut ip: usize, count: usize) -> Vec<Option<Ty>> {
        let mut hints = vec![None; count];
        // Two scratch words per result.
        if 2 * count > Compiled::EXIT_WORDS {
            return hints;
        }
        // The top value is stored first.
        for hint in hints.iter_mut().rev() {
            match self.cfg.instructions.get(&ip) {
                Some((Ins::Store(slot), next)) if !self.cfg.leaders.contains(&ip) => {
                    *hint = self.store_hint(*slot);
                    ip = *next;
                }
                _ => break,
            }
        }
        hints
    }

    /// The type native code holds a region variable as, if a store of an object should be
    /// unboxed to it: the type it has, or had when last seen if it is not yet stored.
    fn store_hint(&self, slot: SlotRef) -> Option<Ty> {
        let Mode::Region { live_in, .. } = &self.mode else {
            return None;
        };
        let index = self.region_slot(slot)?;
        let info = &self.unit.slots[index];
        let ty = match info.kind {
            SlotKind::Typed(ty) => ty,
            SlotKind::Pending if live_in & (1 << index) == 0 && !self.slot_vars.contains_key(&slot) => {
                match self.unit.observed[index] {
                    Observed::Typed(ty) => ty,
                    _ => return None,
                }
            }
            _ => return None,
        };
        (!info.pinned && matches!(ty, Ty::Int | Ty::Float | Ty::Bool | Ty::Str)).then_some(ty)
    }

    /// Puts each of the first `count` stack entries that reads a global when used on the
    /// interpreter's stack: code the next site runs may rebind the global.
    fn settle(&mut self, count: usize) -> Result<(), Reject> {
        for index in 0..count {
            let (StackValue::Var(slot) | StackValue::Sequence(slot)) = self.live()?[index] else {
                continue;
            };
            if matches!(self.unit.slots[slot].slot, SlotRef::Global(_)) {
                self.pin(index)?;
            }
        }
        Ok(())
    }

    /// Puts the object stack entry `index` refers to on the interpreter's stack, so that it
    /// no longer depends on the variable it was read from.
    fn pin(&mut self, index: usize) -> Result<(), Reject> {
        let stack = self.live()?.clone();
        if matches!(stack[index], StackValue::Obj) {
            return Ok(());
        }
        let above = stack[index + 1..]
            .iter()
            .filter(|value| matches!(value, StackValue::Obj))
            .count();
        self.emit_site(
            Action::Pin(above),
            slice::from_ref(&stack[index]),
            &stack[..index],
            Vec::new(),
            &stack,
            None,
        )?;
        self.live()?[index] = StackValue::Obj;
        // The interpreter's stack changed, so this is where a later guard resumes from.
        let stack = self.live()?.clone();
        self.ins_stack = stack;
        Ok(())
    }

    /// Unboxes the object `depth` entries from the top as a `ty`, leaving for the interpreter
    /// when it is anything else. `false` when the entry is not an object native code can take.
    fn coerce(&mut self, depth: usize, ty: Ty) -> Result<bool, Reject> {
        let stack = self.live()?.clone();
        let Some(index) = stack.len().checked_sub(depth + 1) else {
            return Err("stack underflow");
        };
        let entry = &stack[index];
        let buried = stack[index + 1..].iter().any(|value| matches!(value, StackValue::Obj));
        if !entry.is_boxed()
            || (matches!(entry, StackValue::Obj) && buried)
            || !matches!(self.mode, Mode::Region { .. })
            || !matches!(ty, Ty::Int | Ty::Float | Ty::Bool | Ty::Str)
        {
            return Ok(false);
        }
        self.emit_site(
            Action::Unbox,
            slice::from_ref(entry),
            &stack[..index],
            vec![Some(ty)],
            &stack,
            None,
        )?;
        let value = self.site_result(0, ty);
        self.live()?[index] = value;
        let stack = self.live()?.clone();
        self.ins_stack = stack;
        Ok(true)
    }

    /// Where one of the top two entries is an object and the other a number or string,
    /// unboxes the object as the same type.
    fn coerce_pair(&mut self) -> Result<(), Reject> {
        if let [.., lhs, rhs] = &self.live()?[..] {
            match (lhs.is_boxed(), rhs.is_boxed(), lhs.natural_ty(), rhs.natural_ty()) {
                (true, false, _, Some(ty)) => {
                    self.coerce(1, ty)?;
                }
                (false, true, Some(ty), _) => {
                    self.coerce(0, ty)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The truth of the object on top of the stack, which the VM computes. With `keep` the
    /// object stays on the interpreter's stack.
    fn boxed_truth(&mut self, keep: bool) -> Result<Ssa, Reject> {
        let len = self.live()?.len();
        self.settle(len - 1)?;
        let stack = self.live()?.clone();
        let (operand, below) = stack.split_last().ok_or("stack underflow")?;
        self.emit_site(
            Action::Truth { keep },
            slice::from_ref(operand),
            below,
            vec![Some(Ty::Bool)],
            &stack,
            None,
        )?;
        Ok(load_word(&mut self.fb, self.scratch, Ty::Bool, Compiled::EXIT_STACK))
    }

    /// Stores the top of the stack in a variable that stays in the frame.
    fn store_obj(&mut self, index: usize) -> Result<(), Reject> {
        // An entry that reads this variable when used must take its value first.
        let len = self.live()?.len();
        for entry in 0..len.saturating_sub(1) {
            if matches!(self.live()?[entry], StackValue::Var(var) if var == index) {
                self.pin(entry)?;
            }
        }
        let stack = self.live()?.clone();
        let (operand, below) = stack.split_last().ok_or("stack underflow")?;
        if matches!(operand, StackValue::Iter) {
            return self.exit_here();
        }
        self.emit_site(
            Action::Store(index),
            slice::from_ref(operand),
            below,
            Vec::new(),
            &stack,
            None,
        )?;
        self.pop()?;
        Ok(())
    }

    fn live(&mut self) -> Result<&mut Vec<StackValue>, Reject> {
        self.stack.as_mut().ok_or("instruction in dead code")
    }

    fn top(&mut self) -> Result<StackValue, Reject> {
        self.live()?.last().cloned().ok_or("stack underflow")
    }

    fn pop(&mut self) -> Result<StackValue, Reject> {
        self.live()?.pop().ok_or("stack underflow")
    }

    fn push(&mut self, value: StackValue) {
        if let Some(stack) = &mut self.stack {
            stack.push(value);
        }
    }
}

/// Loads scratch word `index` as a value of type `ty`.
fn load_word(fb: &mut FunctionBuilder<'_>, scratch: Ssa, ty: Ty, index: usize) -> Ssa {
    let offset = scratch_offset(index);
    match ty {
        Ty::Int | Ty::Str | Ty::Strs => fb.ins().load(I64, MemFlagsData::trusted(), scratch, offset),
        Ty::Float => fb.ins().load(F64, MemFlagsData::trusted(), scratch, offset),
        Ty::Bool => {
            let word = fb.ins().load(I64, MemFlagsData::trusted(), scratch, offset);
            fb.ins().ireduce(I8, word)
        }
        Ty::None => zero(fb, Ty::None),
    }
}

/// Stores a value of type `ty` as scratch word `index`.
fn store_word(fb: &mut FunctionBuilder<'_>, scratch: Ssa, ty: Ty, value: Ssa, index: usize) {
    let word = match ty {
        Ty::Int | Ty::Float | Ty::Str | Ty::Strs => value,
        Ty::Bool | Ty::None => fb.ins().uextend(I64, value),
    };
    fb.ins()
        .store(MemFlagsData::trusted(), word, scratch, scratch_offset(index));
}

/// A zero of the Cranelift type that holds `ty`, which is also the only value of `None`.
fn zero(fb: &mut FunctionBuilder<'_>, ty: Ty) -> Ssa {
    match ty {
        Ty::Int | Ty::Str | Ty::Strs => fb.ins().iconst(I64, 0),
        Ty::Float => fb.ins().f64const(0.0),
        Ty::Bool | Ty::None => fb.ins().iconst(I8, 0),
    }
}

/// Byte offset of scratch word `index`.
fn scratch_offset(index: usize) -> i32 {
    i32::try_from(index * 8).expect("scratch index fits i32")
}

fn cranelift_type(ty: Ty) -> Type {
    match ty {
        Ty::Int | Ty::Str | Ty::Strs => I64,
        Ty::Float => F64,
        Ty::Bool | Ty::None => I8,
    }
}
