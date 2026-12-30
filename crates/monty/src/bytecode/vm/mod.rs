//! Bytecode virtual machine for executing compiled Python code.
//!
//! The VM uses a stack-based execution model with an operand stack for computation
//! and a call stack for function frames. Each frame owns its instruction pointer (IP).

mod async_exec;
mod attr;
mod binary;
mod call;
mod collections;
mod compare;
mod context_manager;
mod exceptions;
mod execution_state;
mod format;
mod generator;
pub(super) use generator::GeneratorRole;
pub(crate) use generator::{Generator, PyGeneratorImpl};
mod import_star;
mod iteration;
pub(crate) use iteration::compile_iteration_catcher;
mod lazy_import;
use lazy_import::LazyBinding;
pub(crate) use lazy_import::LazyImports;
mod module_cache;
mod module_finder;
mod namespace;
mod pattern;
mod recursion;
mod runtime;
mod scheduler;
mod snapshot_dump;

use std::{
    hint::cold_path,
    mem,
    ops::{Deref, DerefMut},
    sync::Arc,
};

pub(crate) use attr::PendingLookupEffect;
pub(crate) use call::CallResult;
pub(crate) use collections::unpack_exact;
use exceptions::CaughtException;
pub(crate) use execution_state::ExecutionState;
pub(crate) use module_cache::ModuleCache;
pub(crate) use module_finder::PendingImport;
use monty_types::{InvalidInputError, MontyObject, MontyUuid, OsFunctionCall, PrintWriter, ResourceError, SourceRange};
pub(crate) use namespace::{FrameGlobals, FrameNamespace, MissingNames, function_namespace};
pub(crate) use recursion::{ContainsVM, RecursionToken, RunReentryGuard};
use recursion::{frame_recursion_depth, frozen_frame_depth};
use scheduler::Scheduler;
pub(crate) use snapshot_dump::{SnapshotDumpRef, SuspendedExecution};

use crate::{
    args::ArgValues,
    asyncio::{CallId, TaskId},
    builtins::{Builtins, type_},
    bytecode::{
        code::{Code, LocationEntry},
        op::{ASSERT_CHECKED, IMPORT_STAR_BIND, MATCH_KEYS_REST, Opcode, YIELD_FROM, decode_assert_flags},
    },
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    heap::{ContainsHeap, DropWithContext, Heap, HeapData, HeapId, HeapReadOutput, HeapReader, TrackedHeap},
    heap_data::{CellValue, Closure, FunctionDefaults},
    intern::{FunctionId, Interns, StaticStrings, StringId},
    modules::{
        StandardLib,
        json::{JsonStringCache, apply_json_load},
        random::apply_seed_random,
        re::RePatternCache,
        time::apply_clock_reading,
    },
    name_map::NameMap,
    object_bridge::MontyObjectExt,
    os_dispatch::{
        PendingEffect, PostConversionEffect, PreConversionEffect, Reshaped, SleepDestination, check_raw_call_paths,
        release_pending_effect, resolve_call_paths, urandom_reply_error,
    },
    parse::CodeRange,
    py_value::PyValue,
    run::{Program, SessionTables, VmEnv},
    types::{
        Dict, PyTrait, SessionRandom,
        file::{
            apply_buffer_load, apply_buffer_store, apply_file_next, apply_file_seek_end, apply_open_name,
            apply_write_position,
        },
        random::SEED_BYTES,
    },
    value::Value,
};

/// Result of executing Await opcode.
///
/// Indicates what the VM should do after awaiting a value:
/// - `ValueReady`: the awaited value resolved immediately, push it
/// - `FramePushed`: a new frame was pushed for coroutine execution
/// - `Yield`: all tasks blocked, yield to caller with pending futures
enum AwaitResult {
    /// The awaited value resolved immediately (e.g., resolved ExternalFuture).
    ValueReady(Value),
    /// A new frame was pushed to execute a coroutine.
    FramePushed,
    /// All tasks are blocked - yield to caller with pending futures.
    Yield(Vec<CallId>),
}

/// Yields when an unhandled task exception leaves `cleanup_current_task`'s
/// parked frame with no successor. Dispatch must not execute that frame.
/// [`VM::pending_futures_exit`] returns surviving tasks' pending calls.
macro_rules! yield_if_parked {
    ($self:expr) => {
        if $self.cursor.frame.is_parked {
            return $self.pending_futures_exit();
        }
    };
}

/// Tries an operation and routes a Python exception through the active frames.
macro_rules! try_catch {
    ($self:expr, $expr:expr) => {
        if let Err(e) = $expr {
            if let Some(result) = $self.handle_exception(e) {
                return Err(result);
            }
            yield_if_parked!($self);
        }
    };
}

/// Routes a Python exception through the active frames.
///
/// Wrapped in a block to allow use in match arm expressions.
macro_rules! catch {
    ($self:expr, $err:expr) => {{
        if let Some(result) = $self.handle_exception($err) {
            return Err(result);
        }
        yield_if_parked!($self);
    }};
}

/// Applies a relative jump offset to the current frame IP.
///
/// Uses checked arithmetic to safely compute the new IP, panicking if the
/// jump would result in a negative or overflowing instruction pointer.
macro_rules! jump_relative {
    ($ip:expr, $offset:expr) => {{
        $ip = $ip
            .checked_add_signed($offset.into())
            .expect("jump resulted in negative or overflowing IP");
    }};
}

/// Handles the result of a load operation that may yield a `FrameExit::NameLookup`.
///
/// `load_local` and `load_global` return `Result<Option<FrameExit>, RunError>`:
/// - `Ok(None)`: load succeeded, value is on the stack
/// - `Ok(Some(FrameExit::NameLookup { .. }))`: unresolved name, yield to host
/// - `Err(e)`: exception (e.g., UnboundLocalError)
macro_rules! handle_load_result {
    ($self:expr, $result:expr) => {
        match $result {
            Ok(None) => {}
            Ok(Some(frame_exit)) => return Ok(frame_exit),
            Err(e) => catch!($self, e),
        }
    };
}

/// Handles the result of a call operation that returns `CallResult`.
///
/// Used by opcodes that may transfer control to Python or the host. Immediate
/// values and frame switches are handled inline; every suspending or
/// awaiting variant goes through the outlined [`VM::suspend_call_result`], so
/// each expansion adds little to the dispatch loop's stack frame — native
/// recursion (`__repr__` calling `repr`) re-enters that loop once per level.
macro_rules! handle_call_result {
    ($self:expr, $result:expr) => {
        match $result {
            Ok(result) => match result {
                CallResult::Value(value) => $self.push(value),
                CallResult::FramePushed | CallResult::CallerRestored => {}
                other => match $self.suspend_call_result(other) {
                    Ok(None) => {}
                    Ok(Some(exit)) => return Ok(exit),
                    Err(err) => catch!($self, err),
                },
            // drop-lint: ignore drop bytecode::vm::call::CallResult -- Value moves to the stack, both frame markers are empty, and suspend_call_result consumes every other variant.
            },
            Err(err) => catch!($self, err),
        }
    };
}

/// Result of VM execution.
pub enum FrameExit {
    /// Execution completed successfully with a return value.
    Return(Value),

    /// Execution paused for an external function call.
    ///
    /// The caller should execute the external function and call `resume()`
    /// with the result. The `call_id` allows the host to use async resolution
    /// by calling `run_pending()` instead of `run(result)`.
    ExternalCall {
        /// Name of the external function to call, ready to cross to the host.
        function_name: String,
        /// Arguments for the external function (includes both positional and keyword args).
        args: ArgValues,
        /// Unique ID for this call, used for async correlation.
        call_id: CallId,
        /// Optional bytecode IP of the load instruction that produced this `ExtFunction`.
        ///
        /// When a `LoadGlobalCallable` opcode auto-injects an `ExtFunction`
        /// for an undefined name, the load instruction's IP is saved here. In standard execution
        /// (without external function support), this IP is used to restore the frame pointer
        /// before raising `NameError`, so the traceback points to the name rather than the call.
        name_load_ip: Option<usize>,
        /// The callee is an async host function (see [`CallResult::External`]).
        is_async: bool,
    },

    /// Execution paused for an os function call.
    ///
    /// The caller should execute a function corresponding to the variant
    /// carried in `function_call` and call `resume()` with the result. The
    /// `call_id` allows the host to use async resolution by calling
    /// `run_pending()` instead of `run(result)`. `function_call` carries the
    /// typed args directly — no separate `args: ArgValues` field is needed.
    OsCall {
        /// Typed dispatch value carrying the OS function variant and its args.
        function_call: OsFunctionCall,
        /// Unique ID for this call, used for async correlation.
        call_id: CallId,
        /// Post-processing for this call's result, armed on
        /// [`VM::pending_effect`] only once the call reaches the host
        /// (`convert_frame_exit`); dropping the exit releases it instead.
        effect: Option<PendingEffect>,
    },

    /// Execution paused for a host-routed call: a method call on a host
    /// class instance, or on a host class type (a classmethod, or
    /// construction — spelled `__call__`).
    ///
    /// The caller should invoke the method on the original host object
    /// (routed by the `object_id` uuid) and call `resume()` with the
    /// result. The receiver is NOT included in `args`.
    MethodCall {
        /// Method name (e.g. "distance", or "__call__" for construction).
        method_name: String,
        /// Arguments for the call (the receiver is not among them).
        args: ArgValues,
        /// Unique ID for this call, used for async correlation.
        call_id: CallId,
        /// Uuid of the routed receiver (instance or class type).
        object_id: MontyUuid,
    },

    /// Execution paused for a lazy attribute lookup on a host-backed object
    /// (a class instance, or a class type when `type_object` is true).
    ///
    /// Produced by `obj.attr` / `Type.attr` (and `getattr()` / `hasattr()`)
    /// when `attr` is public and missing from the eager attrs. Resumed by
    /// value like `NameLookup` (no call_id); an "undefined" answer raises
    /// `AttributeError` naming `class_name` unless `effect` says otherwise.
    AttrLookup {
        /// The attribute name being looked up.
        name: String,
        /// Class name for the AttributeError message.
        class_name: String,
        /// Uuid of the object whose attribute is read.
        object_id: MontyUuid,
        /// True for a lookup on a class type object — selects CPython's
        /// `type object '...' has no attribute ...` message on failure.
        type_object: bool,
        /// How `getattr()` / `hasattr()` consume the answer; `None` for
        /// `obj.attr`. The only heap reference this exit can carry.
        effect: Option<PendingLookupEffect>,
    },

    /// All tasks are blocked waiting for external futures to resolve.
    ///
    /// The caller must resolve the pending CallIds before calling `resume()`.
    /// This happens when await is called on an ExternalFuture that hasn't
    /// been resolved yet, and there are no other ready tasks to switch to.
    ResolveFutures(Vec<CallId>),

    /// Execution paused for an unresolved name lookup.
    ///
    /// When the VM encounters an `Undefined` value in a global slot, it yields
    /// to the host to resolve the name.
    /// The host can return a value to cache in the slot, or indicate the name is
    /// truly undefined (which will raise `NameError`).
    ///
    /// This enables auto-detection of external functions without requiring upfront
    /// declaration: unresolved names are lazily resolved by the host at runtime.
    NameLookup {
        /// The interned name being looked up.
        name_id: StringId,
        /// The namespace slot where the resolved value should be cached.
        namespace_slot: u16,
        /// Whether this is a global slot (true) or a local/function slot (false).
        is_global: bool,
    },
}

impl<C: ContainsHeap> DropWithContext<C> for FrameExit {
    fn drop_with(self, heap: &mut C) {
        match self {
            Self::Return(value) => value.drop_with(heap),
            Self::ExternalCall { args, .. } | Self::MethodCall { args, .. } => {
                args.drop_with(heap);
            }
            Self::OsCall { effect, .. } => {
                // Never reached the host, so no `resume` will consume it.
                release_pending_effect(effect, heap);
            }
            Self::AttrLookup { effect, .. } => effect.drop_with(heap),
            Self::ResolveFutures(_) | Self::NameLookup { .. } => {}
        }
    }
}

/// How a VM continuation returns its result to its caller.
#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) enum FrameResult {
    #[default]
    /// Push one ordinary result; also the default for frames from older dumps.
    Value,
    /// A statement assignment ignores its setter's result.
    Discard,
    /// Unpack the frozen pattern helper's (value, matched) pair for the pattern opcode.
    MatchAttr,
    /// Replace the unresolved binding, then push its result.
    LazyImport(LazyBinding),
    /// Check for pending descendants before publishing a lazily loaded submodule.
    LazySubmodule,
}

/// A single function activation record.
///
/// Each frame represents one level in the call stack and owns its own
/// instruction pointer. This design avoids sync bugs on call/return.
#[derive(Debug)]
pub struct CallFrame<'code> {
    /// Compiled body, stable even when runtime compilation publishes more functions.
    code: &'code Code,

    /// Hoisted instruction slice, avoiding a `Code` dereference on every fetch.
    bytecode: &'code [u8],

    /// Instruction pointer within this frame's bytecode.
    ip: usize,

    /// Base index into the VM stack for this frame's locals region.
    ///
    /// The frame's locals occupy `stack[stack_base..stack_base + locals_count]`,
    /// and operands are pushed above that. `u32` keeps the frame small; the
    /// stack can never hold that many values.
    stack_base: u32,

    /// Number of local variable slots in this frame.
    ///
    /// Zero for module-level frames (globals are stored separately).
    /// For function frames, this equals `func.namespace_size`.
    locals_count: u16,

    /// Base of this frame's entries in the VM-wide `exception_stack`.
    /// Recorded region depths are relative to this index, keeping caller
    /// exceptions intact when abandoned handlers are unwound.
    exception_stack_base: u32,

    /// Function ID (for tracebacks). None for module-level code.
    function_id: Option<FunctionId>,

    /// Caller's bytecode offset at the call site (for tracebacks). Stored raw
    /// and resolved to a `CodeRange` lazily on unwind (see `resolve_offset`) to
    /// skip the location-table scan unless the call raises. `None` at the root.
    call_offset: Option<u32>,

    /// When this frame returns (or exits with an exception) the VM should exit the run loop
    /// and return to the caller. Supports `evaluate_function`.
    should_return: bool,

    /// Whether this is a non-executing frame parked between active tasks.
    is_parked: bool,

    /// Where names that are not stack slots resolve; `None` for every
    /// ordinary frame. Owns its dict references: released by
    /// `cleanup_frame_state`, or taken by `serialize` for a snapshot.
    namespace: Option<Box<FrameNamespace>>,

    /// Whether this frame is a class `__init__` running for `Foo(...)`, or the
    /// body of a module imported from a file.
    ///
    /// When `true`, the `ReturnValue` handler discards the frame's return value
    /// (`None`) and leaves the instance or module — pushed onto the caller's
    /// operand stack before this frame was created — as the result of the
    /// construction or import. Threaded through serialization (`SerializedFrame`)
    /// so a suspended initializer resumes correctly.
    is_initializer: bool,
    /// Post-process a continuation's return value.
    result: FrameResult,

    /// Module name for `LoadAttrImport` errors, set by `LoadModule`/`LoadSubmodule`.
    /// Keeping it on the frame avoids another opcode operand; the compiler emits
    /// no intervening instructions that change it.
    import_from_module: Option<StringId>,

    /// Whether this frame runs a generator or advances a `yield from` delegate;
    /// owns the running generator's reference until the frame yields or returns.
    generator: GeneratorRole,
}

/// Narrows a VM stack index to the frame's `u32` field.
/// Panics instead of truncating an index beyond the frame representation.
#[inline]
pub(super) fn stack_index(index: usize) -> u32 {
    u32::try_from(index).expect("VM stack index exceeds u32")
}

/// The code a saved frame runs: its function's, or `module_code` for the
/// module-level frame, which has no function ID.
pub(super) fn frame_code<'code>(
    interns: &'code Interns,
    module_code: &'code Code,
    function_id: Option<FunctionId>,
) -> &'code Code {
    function_id.map_or(module_code, |id| &interns.get_function(id).code)
}

impl<'code> CallFrame<'code> {
    /// Creates a new call frame for module-level code.
    ///
    /// Module frames have `locals_count = 0` because module-level variables
    /// are stored in the VM's `globals` vec, not in the stack.
    pub fn new_module(code: &'code Code, exception_stack_base: usize) -> Self {
        Self {
            code,
            bytecode: code.bytecode(),
            ip: 0,
            stack_base: 0,
            locals_count: 0,
            exception_stack_base: stack_index(exception_stack_base),
            function_id: None,
            call_offset: None,
            should_return: false,
            is_parked: false,
            namespace: None,
            is_initializer: false,
            result: FrameResult::Value,
            import_from_module: None,
            generator: GeneratorRole::default(),
        }
    }

    /// Creates a non-executing frame for a VM with no active Python task.
    fn new_parked(code: &'code Code) -> Self {
        let mut frame = Self::new_module(code, 0);
        frame.is_parked = true;
        frame
    }

    /// Parks this finished frame between tasks; its namespace must already be released.
    fn park(&mut self, module_code: &'code Code) {
        self.code = module_code;
        self.bytecode = module_code.bytecode();
        self.ip = 0;
        self.stack_base = 0;
        self.locals_count = 0;
        self.exception_stack_base = 0;
        self.function_id = None;
        self.call_offset = None;
        self.should_return = false;
        self.is_parked = true;
        self.is_initializer = false;
        self.result = FrameResult::Value;
        debug_assert!(self.namespace.is_none(), "parked frame still owns a namespace");
        debug_assert!(self.generator.is_plain(), "parked frame still runs a generator");
    }

    /// Creates a new call frame for a function call.
    ///
    /// The frame's layout on the VM stack is
    /// `[locals (locals_count) | operand stack ...]`. `stack_base` points at
    /// the start of the locals region; comprehension variables are pushed
    /// onto the operand stack at each comprehension's entry and popped at
    /// its exit, so they share the same address space as ordinary operand
    /// values (no separate per-frame region).
    pub fn new_function(
        code: &'code Code,
        stack_base: usize,
        locals_count: u16,
        exception_stack_base: usize,
        function_id: FunctionId,
        call_offset: Option<u32>,
        namespace: Option<Box<FrameNamespace>>,
    ) -> Self {
        Self {
            code,
            bytecode: code.bytecode(),
            ip: 0,
            stack_base: stack_index(stack_base),
            locals_count,
            exception_stack_base: stack_index(exception_stack_base),
            function_id: Some(function_id),
            call_offset,
            should_return: false,
            is_parked: false,
            namespace,
            is_initializer: false,
            result: FrameResult::Value,
            import_from_module: None,
            generator: GeneratorRole::default(),
        }
    }
}

impl CallFrame<'_> {
    /// Fetches `N` operand bytes with a single bounds check and advances the frame IP.
    #[inline]
    fn fetch_array<const N: usize>(&mut self) -> [u8; N] {
        let Some(bytes) = self.bytecode.get(self.ip..).and_then(<[u8]>::first_chunk::<N>) else {
            unreachable!("instruction IP is out of bounds of the bytecode")
        };
        self.ip += N;
        *bytes
    }

    /// Fetches a `u8` operand at the current IP.
    #[inline]
    fn fetch_u8(&mut self) -> u8 {
        self.fetch_array::<1>()[0]
    }

    /// Fetches an `i8` operand at the current IP.
    #[inline]
    fn fetch_i8(&mut self) -> i8 {
        self.fetch_u8().cast_signed()
    }

    /// Fetches a little-endian `u16` operand at the current IP.
    #[inline]
    fn fetch_u16(&mut self) -> u16 {
        u16::from_le_bytes(self.fetch_array())
    }

    /// Fetches a little-endian `i16` operand at the current IP.
    #[inline]
    fn fetch_i16(&mut self) -> i16 {
        self.fetch_u16().cast_signed()
    }

    /// Fetches two consecutive `u8` operands in a single bounds check.
    ///
    /// Mirrors `CodeBuilder::emit_u8_u8` on the encode side.
    #[inline]
    fn fetch_u8_u8(&mut self) -> (u8, u8) {
        let [a, b] = self.fetch_array();
        (a, b)
    }

    /// Fetches a little-endian `u16` followed by a `u8`, in a single bounds check.
    ///
    /// Mirrors `CodeBuilder::emit_u16_u8` on the encode side.
    #[inline]
    fn fetch_u16_u8(&mut self) -> (u16, u8) {
        let [a, b, c] = self.fetch_array();
        (u16::from_le_bytes([a, b]), c)
    }

    /// Fetches two consecutive little-endian `u16`s, in a single bounds check.
    ///
    /// Mirrors the `Operand::U16U16` encoding (e.g. `LoadGlobalCallable`).
    #[inline]
    fn fetch_u16_u16(&mut self) -> (u16, u16) {
        let [a, b, c, d] = self.fetch_array();
        (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]))
    }

    /// Fetches a little-endian `u16` followed by two `u8`s, in a single bounds check.
    ///
    /// Mirrors `CodeBuilder::emit_u16_u8_u8` on the encode side.
    #[inline]
    fn fetch_u16_u8_u8(&mut self) -> (u16, u8, u8) {
        let [a, b, c, d] = self.fetch_array();
        (u16::from_le_bytes([a, b]), c, d)
    }

    /// Fetches two little-endian `u16`s followed by a `u8`, in a single bounds check.
    ///
    /// Mirrors `CodeBuilder::emit_name_op` on the encode side.
    #[inline]
    fn fetch_u16_u16_u8(&mut self) -> (u16, u16, u8) {
        let [slot_lo, slot_hi, name_lo, name_hi, flags] = self.fetch_array();
        (
            u16::from_le_bytes([slot_lo, slot_hi]),
            u16::from_le_bytes([name_lo, name_hi]),
            flags,
        )
    }

    /// Start of this frame's locals region on the VM stack.
    #[inline]
    pub(super) fn stack_base(&self) -> usize {
        self.stack_base as usize
    }

    /// Start of this frame's entries in the VM-wide `exception_stack`.
    #[inline]
    pub(super) fn exception_stack_base(&self) -> usize {
        self.exception_stack_base as usize
    }
}

/// Serializable representation of a call frame.
///
/// Cannot store `&Code` (a reference) — instead stores `FunctionId` to look up
/// the pre-compiled Code object on resume. Module-level code uses `None`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct SerializedFrame {
    /// Which function's code this frame executes (None = module-level).
    #[serde(rename = "F")]
    function_id: Option<FunctionId>,

    /// Instruction pointer within this frame's bytecode.
    #[serde(rename = "P")]
    ip: usize,

    /// Base index into the VM stack for this frame's locals region.
    #[serde(rename = "S")]
    stack_base: usize,

    /// Number of local variable slots (0 for module-level frames).
    #[serde(rename = "L")]
    locals_count: u16,

    /// Base index into the VM-wide `exception_stack` for this frame.
    /// See `CallFrame.exception_stack_base`.
    #[serde(rename = "E")]
    exception_stack_base: usize,

    /// Caller's bytecode offset at the call site (for tracebacks). See
    /// `CallFrame.call_offset`.
    #[serde(rename = "C")]
    call_offset: Option<u32>,

    /// Whether this frame is a class `__init__` or an imported module body (see `CallFrame.is_initializer`).
    ///
    /// Unlike `should_return`, an initializer frame can legitimately be live
    /// across a suspend (an `__init__` that calls an external/OS function), so it
    /// must round-trip — otherwise the resumed frame would push `__init__`'s
    /// `None` instead of leaving the instance on the stack.
    #[serde(rename = "I")]
    is_initializer: bool,
    #[serde(default, rename = "R")]
    result: FrameResult,

    /// Frame namespace, with ownership of its dict references (see
    /// `CallFrame.namespace`).
    #[serde(rename = "N")]
    namespace: Option<Box<FrameNamespace>>,

    /// The `from ... import` in progress, if the frame suspended inside one.
    #[serde(default, rename = "M")]
    import_from_module: Option<StringId>,

    /// The frame's generator role, owning a running generator's reference (see
    /// `CallFrame.generator`).
    #[serde(default, rename = "G", skip_serializing_if = "GeneratorRole::is_plain")]
    generator: GeneratorRole,
}

impl CallFrame<'_> {
    /// Converts this frame to a serializable representation, moving the
    /// namespace's owned references across so the live frame releases nothing.
    fn serialize(&mut self) -> SerializedFrame {
        assert!(!self.is_parked, "cannot serialize a parked frame");
        assert!(
            !self.should_return,
            "cannot serialize frame marked for return - not yet supported"
        );
        SerializedFrame {
            function_id: self.function_id,
            ip: self.ip,
            stack_base: self.stack_base(),
            locals_count: self.locals_count,
            exception_stack_base: self.exception_stack_base(),
            call_offset: self.call_offset,
            is_initializer: self.is_initializer,
            result: self.result,
            namespace: mem::take(&mut self.namespace),
            import_from_module: self.import_from_module,
            generator: mem::take(&mut self.generator),
        }
    }
}

/// In-flight state of a suspended turn, including its owned heap references.
/// Restore it with the same heap and execution state, or abandon it to release
/// the turn's references while keeping its completed changes.
#[derive(Debug)]
pub struct VMSnapshot {
    /// Operand stack — locals and operands interleaved per frame.
    ///
    /// Each function frame's locals occupy `stack[frame.stack_base..frame.stack_base + frame.locals_count]`,
    /// with operands pushed above.
    pub(crate) stack: Vec<Value>,

    /// Call frames (serializable form — stores FunctionId, not &Code).
    frames: Vec<SerializedFrame>,

    /// Stack of exceptions being handled for nested except blocks.
    ///
    /// When entering an except handler, the exception is pushed onto this stack.
    /// When exiting via `ClearException`, the top is popped. This allows nested
    /// except handlers to restore the outer exception context.
    exception_stack: Vec<CaughtException>,

    /// IP of the instruction that caused the pause (for exception handling).
    instruction_ip: usize,

    /// Scheduler state (always present).
    ///
    /// Contains call ID counter, task state, pending calls, and resolved futures.
    scheduler: Scheduler,

    /// In-flight resume effect for the paused OS call, if any. See
    /// [`VM::pending_effect`].
    pending_effect: Option<PendingEffect>,
    /// In-flight resume effect for the paused lazy attribute lookup, if any.
    /// See [`VM::pending_lookup_effect`].
    pending_lookup_effect: Option<PendingLookupEffect>,
}

impl VMSnapshot {
    /// Discards the in-flight execution state of a snapshot that will never be
    /// restored, releasing every heap reference it holds (operand and exception
    /// stacks, scheduler tasks, pending resume effects). Only unfinished
    /// imports are removed from the session's state.
    pub(crate) fn abandon(self, state: &mut ExecutionState, heap: &mut TrackedHeap) {
        let Self {
            stack,
            frames,
            exception_stack,
            mut scheduler,
            pending_effect,
            pending_lookup_effect,
            ..
        } = self;
        // drop-lint: ignore transfer std::option::Option<bytecode::vm::attr::PendingLookupEffect> — TODO: triage refcount finding.
        // drop-lint: ignore transfer std::option::Option<os_dispatch::PendingEffect> — TODO: triage refcount finding.
        // drop-lint: ignore transfer std::vec::Vec<bytecode::vm::SerializedFrame> — TODO: triage refcount finding.
        // drop-lint: ignore transfer std::vec::Vec<bytecode::vm::exceptions::CaughtException> — TODO: triage refcount finding.
        // drop-lint: ignore transfer std::vec::Vec<value::Value> — TODO: triage refcount finding.
        heap.with(&mut (), |heap, ()| {
            release_pending_effect(pending_effect, heap);
            pending_lookup_effect.drop_with(heap);
            exception_stack.drop_with(heap);
            stack.drop_with(heap);
            for frame in frames {
                frame.namespace.drop_with(heap);
                frame.generator.drop_with(heap);
            }
            scheduler.cleanup(heap);
            state.modules.remove_unfinished(heap);
        });
    }

    /// Number of tasks the scheduler held when this snapshot was taken.
    ///
    /// Test-only bridge for [`crate::ResolveFutures::__live_task_count_for_tests`];
    /// `scheduler` is private to this module.
    #[cfg(feature = "test-hooks")]
    pub(crate) fn live_task_count(&self) -> usize {
        self.scheduler.task_count()
    }
}

// ============================================================================
// Virtual Machine
// ============================================================================

/// Execution context shared by dispatch and any Python calls it makes.
pub struct VM<'h> {
    cursor: Cursor<'h>,
    pub(crate) runtime: Runtime<'h>,
}

/// The active frame owns the resume offset. The site identifies the opcode that may fail or suspend.
struct Cursor<'h> {
    frame: CallFrame<'h>,
    instruction_ip: usize,
    /// Shared across nested runs. A restored VM starts a fresh interval.
    dispatch_countdown: u8,
}

/// Exclusive access to the active position during a run of simple instructions.
/// The full VM cannot be borrowed until this guard restores the position.
/// The site and next offset differ when an operand has already been consumed.
struct Dispatch<'a, 'h> {
    saved: &'a mut Cursor<'h>,
    bytes: &'h [u8],
    base: usize,
    ip: usize,
    site: usize,
    countdown: u8,
}

impl Drop for Dispatch<'_, '_> {
    #[inline]
    fn drop(&mut self) {
        self.saved.frame.ip = self.ip;
        self.saved.instruction_ip = self.site;
        self.saved.dispatch_countdown = self.countdown;
    }
}

impl<'a, 'h> Dispatch<'a, 'h> {
    #[inline]
    fn new(saved: &'a mut Cursor<'h>) -> Self {
        Self {
            bytes: saved.frame.bytecode,
            base: saved.frame.stack_base(),
            ip: saved.frame.ip,
            site: saved.instruction_ip,
            countdown: saved.dispatch_countdown,
            saved,
        }
    }

    #[inline]
    fn byte(&mut self) -> u8 {
        let value = self.bytes[self.ip];
        self.ip += 1;
        value
    }

    #[inline]
    fn word(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }

    /// Applies a relative jump from the end of its operand.
    #[inline]
    fn jump(&mut self) {
        let offset = self.word().cast_signed();
        self.ip = self
            .ip
            .checked_add_signed(isize::from(offset))
            .expect("jump outside bytecode");
    }

    /// Handles a boolean condition. Other operands require the full truth protocol.
    #[inline]
    fn branch(&mut self, stack: &mut Vec<Value>, op: Opcode) -> bool {
        let n = stack.len();
        let Value::Bool(truth) = stack[n - 1] else {
            return false;
        };
        let taken = truth == matches!(op, Opcode::JumpIfTrue | Opcode::JumpIfTrueOrPop);
        if !taken || matches!(op, Opcode::JumpIfTrue | Opcode::JumpIfFalse) {
            // drop-lint: allow Vec::truncate value::Value -- The branch consumed a boolean.
            stack.truncate(n - 1);
        }
        if taken {
            self.jump();
        } else {
            self.ip += 2;
        }
        true
    }
}

/// Data accessible to handlers that cannot change the active instruction or re-enter dispatch.
pub struct Runtime<'h> {
    /// Operand stack — locals and operands interleaved per frame.
    ///
    /// Each function frame's locals occupy `stack[frame.stack_base..frame.stack_base + frame.locals_count]`,
    /// with operands pushed above. Module-level frames have `locals_count = 0`
    /// because globals are stored separately.
    pub(crate) stack: Vec<Value>,

    /// Module-level (global) variable storage.
    ///
    /// Indexed by slot number from `LoadGlobal`/`StoreGlobal` opcodes.
    /// Separated from the stack because globals persist across function calls
    /// and are accessed via dedicated opcodes.
    pub(crate) globals: &'h mut Vec<Value>,

    /// Caller frames suspended below `current_frame`.
    suspended_frames: Vec<CallFrame<'h>>,

    /// Heap for reference-counted objects.
    pub(crate) heap: &'h mut HeapReader<'h>,

    /// Stable committed entries, which remain borrowable across runtime compilation.
    pub(crate) interns: &'h Interns,

    /// Module-level global names, slot by slot; extended alongside
    /// [`globals`](Self::globals) when runtime-compiled code binds a new name.
    pub(crate) global_names: &'h mut NameMap,

    /// Print output writer, borrowed so callers retain access to collected output.
    pub(crate) print_writer: PrintWriter<'h>,

    /// Stack of exceptions being handled for nested except blocks.
    ///
    /// Used by bare `raise` to re-raise the current exception.
    /// When entering an except handler, the exception is pushed onto this stack.
    /// When exiting via `ClearException`, the top is popped. This allows nested
    /// except handlers to restore the outer exception context.
    exception_stack: Vec<CaughtException>,

    /// Scheduler for task management and call ID allocation.
    ///
    /// Always present — owns `next_call_id` (used by both sync and async paths)
    /// plus async task state. Internal collections don't allocate until first use,
    /// so sync-only code pays only for the main task entry.
    scheduler: Scheduler,

    /// Module-level code (for restoring main task frames).
    ///
    /// Stored here because the main task's frames have `function_id: None` and
    /// need a reference to the module code when being restored after task switching.
    module_code: &'h Code,

    /// Bytecode IP of the most recent `LoadGlobalCallable` that
    /// pushed an `ExtFunction` for an undefined name.
    ///
    /// Used to restore the frame IP when standard execution converts an `ExternalCall`
    /// back to a `NameError`, so the traceback points to the name reference rather than
    /// the call expression.
    ext_function_load_ip: Option<usize>,

    /// Per-run string cache for `json.loads()`.
    ///
    /// Deduplicates heap allocations for repeated strings (especially dict keys)
    /// across multiple `json.loads()` calls within a single execution. Lazily
    /// initialized on first use, cleaned up when the VM is dropped.
    pub(crate) json_string_cache: JsonStringCache,

    /// File state update to apply when the next OS-call result resumes.
    ///
    /// `Some(effect)` between the yield to the host and the matching
    /// `resume()`; `None` otherwise. Cleared on resume after applying the
    /// file state effect, or on exception cleanup before the host-raised
    /// error is rethrown into Monty code.
    ///
    /// At most one OS call can be in flight at a time for a given task — the
    /// VM is single-threaded and OS calls are strictly request/response — so a
    /// single `Option` is sufficient even with async tasks (which interleave
    /// between OS calls, not within one).
    pub(crate) pending_effect: Option<PendingEffect>,

    /// How the paused lazy attribute lookup's answer is consumed on `resume`
    /// (`hasattr()` / `getattr()` default), armed like
    /// [`pending_effect`](Self::pending_effect) once the lookup reaches
    /// the host; `None` for `obj.attr` and when nothing is in flight.
    pub(crate) pending_lookup_effect: Option<PendingLookupEffect>,

    /// Current recursion depth — charged by non-frozen call frames and by nested
    /// data-structure traversals (`repr`/`eq`/`cmp`/`hash`, json, ...).
    ///
    /// See [`recursion`](self::recursion) for the guard/token primitives that
    /// maintain it. Not serialized: it is reconstructed from the active frame
    /// count, excluding root and frozen frames, on `restore` and async switches.
    recursion_depth: usize,
    /// Active native walk levels charged by `recursion_guard_capped`; cannot suspend.
    capped_recursion_depth: usize,
    /// Steps taken by native list walks, shared across recursive comparisons.
    list_iteration_steps: usize,
    /// Active implementation frames, independently bounded and reconstructed on restore/task switches.
    frozen_frame_depth: usize,

    /// Reusable scratch buffer for building a sync call's locals, avoiding a
    /// `malloc`/`free` per call. Only held transiently within
    /// `call_sync_function`, so one shared buffer is safe under recursion.
    namespace_scratch: Vec<Value>,
    /// Remaining native stack budget for `evaluate_function`, partials and callable-instance dispatch.
    /// Not serialized: nested runs cannot suspend, and callable wrappers release their
    /// charge before returning a suspending `CallResult`. Checked by [`VM::snapshot`].
    run_reentry_depth: u8,

    /// Per-run cache of compiled patterns for module-level `re.*` calls. Not
    /// snapshotted (a pure performance cache), so default-initialized on restore.
    pub(crate) re_pattern_cache: RePatternCache,

    /// Module generator and state for initializing unseeded generators.
    /// Preserved across snapshots and REPL feeds, including `random.seed()` changes.
    pub(crate) random: &'h mut SessionRandom,

    /// Modules imported from files, preserved across snapshots and REPL feeds.
    pub(crate) modules: &'h mut ModuleCache,
    lazy_imports: &'h mut LazyImports,

    /// Current sandbox working directory, shared across turns.
    pub(crate) cwd: &'h mut Arc<str>,

    /// Per-snippet environment, rebuilt from the program on restore.
    pub(crate) env: VmEnv<'h>,

    /// Whether this turn might leave an unfinished import behind when dropped.
    may_have_unfinished_imports: bool,
}

// Keep runtime fields directly available to existing protocol implementations.
impl<'h> Deref for VM<'h> {
    type Target = Runtime<'h>;
    fn deref(&self) -> &Self::Target {
        &self.runtime
    }
}

impl DerefMut for VM<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.runtime
    }
}

impl<'h> VM<'h> {
    /// Creates a new VM ready to run `program`'s module code.
    ///
    /// The global-name map is borrowed mutably; committed intern entries and
    /// `program` remain shared while runtime compilation appends new entries.
    pub fn new(
        state: &'h mut ExecutionState,
        tables: &'h mut SessionTables,
        program: &'h Program,
        heap: &'h mut HeapReader<'h>,
        print_writer: PrintWriter<'h>,
    ) -> Self {
        let SessionTables { global_names, interns } = tables;
        Self {
            cursor: Cursor {
                frame: CallFrame::new_module(&program.module_code, 0),
                instruction_ip: 0,
                dispatch_countdown: 0,
            },
            runtime: Runtime {
                stack: Vec::with_capacity(64),
                globals: &mut state.globals,
                suspended_frames: Vec::with_capacity(16),
                heap,
                interns,
                global_names,
                print_writer,
                exception_stack: Vec::new(),
                scheduler: Scheduler::new(),
                ext_function_load_ip: None, // Set by LoadGlobalCallable
                module_code: &program.module_code,
                json_string_cache: JsonStringCache::default(),
                pending_effect: None,
                pending_lookup_effect: None,
                recursion_depth: 0,
                capped_recursion_depth: 0,
                list_iteration_steps: 0,
                frozen_frame_depth: 0,
                namespace_scratch: Vec::new(),
                run_reentry_depth: recursion::MAX_RUN_REENTRY_DEPTH,
                re_pattern_cache: RePatternCache::default(),
                random: &mut state.random,
                modules: &mut state.modules,
                lazy_imports: &mut state.lazy_imports,
                cwd: &mut state.cwd,
                env: program.vm_env(),
                may_have_unfinished_imports: false,
            },
        }
    }

    /// Reconstructs a VM from a snapshot.
    ///
    /// The heap must already be deserialized. `FunctionId` values in frames
    /// are used to look up pre-compiled `Code` objects from the intern table;
    /// `program.module_code` serves frames with `function_id = None`.
    pub fn restore(
        snapshot: VMSnapshot,
        state: &'h mut ExecutionState,
        tables: &'h mut SessionTables,
        program: &'h Program,
        heap: &'h mut HeapReader<'h>,
        print_writer: PrintWriter<'h>,
    ) -> Self {
        let SessionTables { global_names, interns } = tables;
        // Reconstruct call frames from serialized form
        let frames: Vec<CallFrame<'_>> = snapshot
            .frames
            .into_iter()
            .map(|sf| {
                let code = frame_code(interns, &program.module_code, sf.function_id);
                CallFrame {
                    code,
                    bytecode: code.bytecode(),
                    ip: sf.ip,
                    stack_base: stack_index(sf.stack_base),
                    locals_count: sf.locals_count,
                    exception_stack_base: stack_index(sf.exception_stack_base),
                    function_id: sf.function_id,
                    call_offset: sf.call_offset,
                    should_return: false,
                    is_parked: false,
                    namespace: sf.namespace,
                    is_initializer: sf.is_initializer,
                    result: sf.result,
                    import_from_module: sf.import_from_module,
                    generator: sf.generator,
                }
            })
            .collect();

        let current_frame_depth = frame_recursion_depth(frames.iter().map(|f| f.function_id), interns);
        let current_frozen_depth = frozen_frame_depth(frames.iter().map(|f| f.function_id), interns);
        let mut frames = frames;
        let current_frame = frames
            .pop()
            .unwrap_or_else(|| CallFrame::new_parked(&program.module_code));

        Self {
            cursor: Cursor {
                frame: current_frame,
                instruction_ip: snapshot.instruction_ip,
                dispatch_countdown: 0,
            },
            runtime: Runtime {
                stack: snapshot.stack,
                globals: &mut state.globals,
                suspended_frames: frames,
                heap,
                interns,
                global_names,
                print_writer,
                exception_stack: snapshot.exception_stack,
                scheduler: snapshot.scheduler,
                module_code: &program.module_code,
                ext_function_load_ip: None,
                json_string_cache: JsonStringCache::default(),
                pending_effect: snapshot.pending_effect,
                pending_lookup_effect: snapshot.pending_lookup_effect,
                recursion_depth: current_frame_depth,
                capped_recursion_depth: 0,
                list_iteration_steps: 0,
                frozen_frame_depth: current_frozen_depth,
                namespace_scratch: Vec::new(),
                // Always default value at a restore boundary — see the `run_reentry_depth` field doc.
                run_reentry_depth: recursion::MAX_RUN_REENTRY_DEPTH,
                re_pattern_cache: RePatternCache::default(),
                random: &mut state.random,
                modules: &mut state.modules,
                lazy_imports: &mut state.lazy_imports,
                cwd: &mut state.cwd,
                env: program.vm_env(),
                may_have_unfinished_imports: true,
            },
        }
    }

    /// Consumes the VM and creates a snapshot for pause/resume.
    ///
    /// Transfers in-flight references to the snapshot and releases the borrow
    /// of the execution state. Both are needed to resume the run.
    pub fn snapshot(mut self) -> VMSnapshot {
        // Always fully released (== MAX) here — see the field doc. Asserted to
        // catch a future `run()` call site that can suspend mid-re-entry.
        debug_assert_eq!(
            self.run_reentry_depth,
            recursion::MAX_RUN_REENTRY_DEPTH,
            "VM snapshotted while inside a nested native re-entry"
        );
        debug_assert!(
            !self.cursor.frame.is_parked || self.suspended_frames.is_empty(),
            "parked frame has suspended callers"
        );

        // Drop cached JSON strings before consuming the VM — they are not
        // included in the snapshot and their refcounts must be decremented.
        self.runtime.json_string_cache.drop_all(self.runtime.heap);

        // An unfinished import must keep its cache entry while its frame is suspended.
        self.may_have_unfinished_imports = false;
        VMSnapshot {
            // Move values directly — no clone, no refcount increment needed
            // (the VM owned them, now the snapshot owns them)
            stack: mem::take(&mut self.stack),
            frames: if self.cursor.frame.is_parked {
                Vec::new()
            } else {
                self.runtime
                    .suspended_frames
                    .iter_mut()
                    .chain([&mut self.cursor.frame])
                    .map(CallFrame::serialize)
                    .collect()
            },
            exception_stack: mem::take(&mut self.exception_stack),
            instruction_ip: self.cursor.instruction_ip,
            scheduler: mem::take(&mut self.scheduler),
            pending_effect: self.pending_effect.take(),
            pending_lookup_effect: self.pending_lookup_effect.take(),
        }
    }

    /// Returns the `stack_base` of the current (topmost) call frame.
    ///
    /// Used by `NameLookup` resolution to determine which stack region to cache
    /// resolved values into when the lookup originated from a function scope.
    pub fn current_stack_base(&self) -> usize {
        self.cursor.frame.stack_base()
    }

    /// Rejects NUL-byte and empty paths, then joins the rest to cwd before yielding an OS call.
    /// Rejected calls release their pending effect; existence predicates finish locally.
    fn prepare_os_call(
        &mut self,
        mut call: OsFunctionCall,
        effect: Option<PendingEffect>,
    ) -> RunResult<Option<FrameExit>> {
        if let Err(err) = check_raw_call_paths(&call) {
            release_pending_effect(effect, self.heap);
            if call.is_existence_check() {
                self.push(Value::Bool(false));
                Ok(None)
            } else {
                Err(err)
            }
            // drop-lint: ignore drop exception_private::RunError -- TODO: triage
        } else {
            resolve_call_paths(&mut call, self.cwd);
            // The effect is armed only after this exit is accepted for dispatch.
            Ok(Some(FrameExit::OsCall {
                function_call: call,
                call_id: self.allocate_call_id(),
                effect,
            }))
        }
    }

    /// Allocates a new `CallId` for an external function call.
    fn allocate_call_id(&mut self) -> CallId {
        self.scheduler.allocate_call_id()
    }

    /// Returns true if we're on the main task (or no async at all).
    ///
    /// This is used to determine whether a `ReturnValue` at the last frame means
    /// module-level completion (return to host) or spawned task completion
    /// (handle task completion and switch).
    fn is_main_task(&self) -> bool {
        self.scheduler.current_task_id().is_none_or(TaskId::is_main)
    }

    /// Runs the VM from a host boundary, bracketing the loop with the
    /// tracker's execution-clock hooks so the time limits measure
    /// *execution* time only — the clock stops whenever this returns
    /// (completion, error, or suspension at an external call).
    ///
    /// Every host turn must enter the loop through exactly one
    /// `run_external` call, and it must NEVER nest: VM-internal re-entry
    /// (task switches, `evaluate_function`) uses the raw private [`Self::run`]
    /// instead, whose time is already inside the enclosing window.
    pub(crate) fn run_external(&mut self) -> Result<FrameExit, RunError> {
        self.heap.tracker().on_execution_start();
        let result = self.run();
        self.heap.tracker().on_execution_stop();
        self.finish_host_turn(result)
    }

    /// Runs an export made after [`Self::run_external`] has returned, with the
    /// execution clock running, so a user `__repr__` it calls counts towards
    /// the time limits. Like `run_external` it must not nest: an export inside
    /// the loop (`os.getenv`'s default) is already on the clock and calls
    /// `export` directly.
    pub(crate) fn export_on_clock<T>(&mut self, export: impl FnOnce(&mut Self) -> RunResult<T>) -> RunResult<T> {
        self.heap.tracker().on_execution_start();
        let result = export(self);
        self.heap.tracker().on_execution_stop();
        // A container repr truncates on timeout (`...[timeout]`) rather than failing.
        // drop-lint: ignore call std::result::Result<T, exception_private::RunError> -- TODO: triage
        result.and_then(|value| match self.heap.tracker().check_time() {
            Ok(()) => Ok(value),
            Err(err) => Err(err.into()),
        })
    }

    /// Epilogue for every host-boundary execution window (here, and the
    /// uncaught branch of `resume_with_exception`, which ends a turn without
    /// entering the loop): re-checks both resource limits so an
    /// overshoot that arose after the run loop's last amortized check — or
    /// was swallowed by a truncating caller (repr's `...[timeout]`) — cannot
    /// escape as a successful result. Consumes a discarded success so its
    /// heap refcounts are released rather than leaked.
    pub(crate) fn finish_host_turn<T: DropWithContext<Self>>(
        &mut self,
        result: Result<T, RunError>,
    ) -> Result<T, RunError> {
        // A turn shorter than the dispatch-checkpoint interval never probes
        // GC inside the run loop, so a stream of tiny feeds could otherwise
        // accumulate eligible cyclic garbage indefinitely — and the memory
        // check below could trip on memory a collection would reclaim. The
        // collection is charged to the execution clock like dispatch-loop GC,
        // so the limit check sees post-GC elapsed time as well as memory.
        // Skipped after a resource error, where refcounts are unreliable and
        // trial deletion could free live entries; ordinary Python exceptions
        // unwind through the drop machinery, so they still collect.
        if !matches!(result, Err(RunError::UncatchableExc(_))) && self.heap.should_gc() {
            self.heap.tracker().on_execution_start();
            self.run_gc();
            self.heap.tracker().on_execution_stop();
        }
        // Checked for erroring turns too: session state survives Python
        // exceptions, so allocate-then-raise feeds must not evade the limits.
        // The uncatchable resource error out-ranks the turn's own error.
        match self.heap.tracker().check_memory_time() {
            Ok(()) => result,
            Err(e) => {
                if let Ok(value) = result {
                    value.drop_with(self);
                }
                Err(e.into())
            }
        }
        // drop-lint: ignore drop Result<T, RunError> -- TODO: triage RunError discard
    }

    /// The rarely taken arms of [`handle_call_result!`]: turns a suspending
    /// `CallResult` into the `FrameExit` that yields to the host, or awaits an
    /// `AwaitValue`. `Ok(None)` means execution continues in the current frame.
    #[inline(never)]
    fn suspend_call_result(&mut self, result: CallResult) -> Result<Option<FrameExit>, RunError> {
        let exit = match result {
            CallResult::Value(value) => {
                self.push(value);
                return Ok(None);
            }
            CallResult::FramePushed | CallResult::CallerRestored => return Ok(None),
            CallResult::External { name, args, is_async } => FrameExit::ExternalCall {
                function_name: name,
                args,
                call_id: self.allocate_call_id(),
                name_load_ip: self.ext_function_load_ip.take(),
                is_async,
            },
            CallResult::OsCall(call) => return self.prepare_os_call(call, None),
            CallResult::OsCallWithEffect { call, effect } => return self.prepare_os_call(call, Some(effect)),
            CallResult::MethodCall { name, args, object_id } => FrameExit::MethodCall {
                method_name: name,
                args,
                call_id: self.allocate_call_id(),
                object_id,
            },
            CallResult::AttrLookup {
                name,
                class_name,
                object_id,
                type_object,
                effect,
            } => FrameExit::AttrLookup {
                name,
                class_name,
                object_id,
                type_object,
                effect,
            },
            CallResult::AwaitValue(value) => {
                // Push the value and implicitly await it (used by asyncio.run())
                self.push(value);
                return match self.exec_get_awaitable(false)? {
                    AwaitResult::ValueReady(value) => {
                        self.push(value);
                        Ok(None)
                    }
                    AwaitResult::FramePushed => Ok(None),
                    AwaitResult::Yield(pending_calls) => Ok(Some(FrameExit::ResolveFutures(pending_calls))),
                };
            }
        };
        Ok(Some(exit))
    }

    #[inline]
    pub(crate) fn check_list_iteration_time(&mut self) -> Result<(), ResourceError> {
        let step = self.list_iteration_steps;
        self.list_iteration_steps = step.wrapping_add(1);
        self.heap.tracker().check_time_every(step)
    }

    /// Periodic dispatch-loop work, outlined (`#[inline(never)]`) so the hot
    /// loop stays small: the amortized memory + time check — where a timeout
    /// swallowed by a truncating caller re-detects (elapsed time is
    /// monotonic), backstopped by the `run_external` exit check — the
    /// GC-scheduling probe, and the print writer's flush poll.
    #[inline(never)]
    fn dispatch_checkpoint(&mut self, check_limits: bool, poll_print: bool) -> Result<(), RunError> {
        if check_limits {
            self.heap.tracker().check_memory_time()?;
        }
        if self.heap.should_gc() {
            self.run_gc();
        }
        // A buffering writer only flushes when written to, so code that prints
        // and then computes in silence would hold that output until its next
        // print. This is what bounds that wait.
        if poll_print {
            self.print_writer.poll_flush()?;
        }
        Ok(())
    }

    /// Main execution loop.
    ///
    /// Fetches opcodes from the current frame's bytecode and executes them.
    /// Returns when execution completes, an error occurs, or an external
    /// call is needed.
    ///
    /// Private: host boundaries go through [`Self::run_external`] (directly
    /// or via `run_external`/`resume`/`resume_with_exception`/
    /// `resume_with_resolved_futures`) so the execution clock is accounted;
    /// only VM-internal re-entry calls this raw loop.
    ///
    /// Simple instructions borrow the active position and use only the runtime.
    fn run(&mut self) -> Result<FrameExit, RunError> {
        // Limits cannot change mid-run (`set_max_feed_duration` needs `&mut` at the host boundary).
        let check_limits = self.heap.tracker().has_memory_time_limit();
        // Likewise hoisted: only a `Callback` writer can buffer, so every other
        // variant skips the poll — and the clock read behind it — entirely.
        let poll_print = self.print_writer.wants_poll();

        // Fast paths keep the borrow across dispatches. A general handler releases
        // it, then we start again from the frame selected by that handler.
        let mut cursor = Dispatch::new(&mut self.cursor);
        loop {
            cursor.countdown = cursor.countdown.wrapping_sub(1);
            if cursor.countdown == 0 {
                cursor.site = cursor.ip;
                drop(cursor);
                try_catch!(self, self.dispatch_checkpoint(check_limits, poll_print));
                cursor = Dispatch::new(&mut self.cursor);
            }

            cursor.site = cursor.ip;
            let opcode = Opcode::from_repr(cursor.byte()).expect("invalid opcode in bytecode");
            match opcode {
                // ============================================================
                // Stack Operations
                // ============================================================
                Opcode::Pop => {
                    if self.runtime.pop_immediate() {
                        continue;
                    }
                    drop(cursor);
                    let value = self.pop();
                    value.drop_with(self);
                }
                Opcode::Dup => {
                    if self.runtime.dup_immediate(1) {
                        continue;
                    }
                    drop(cursor);
                    let value = self.peek().clone_with_heap(self);
                    self.push(value);
                }
                Opcode::Dup2 => {
                    if self.runtime.dup_immediate(2) {
                        continue;
                    }
                    drop(cursor);
                    let len = self.runtime.stack.len();
                    let first = self.runtime.stack[len - 2].clone_with_heap(self);
                    let second = self.runtime.stack[len - 1].clone_with_heap(self);
                    self.push(first);
                    self.push(second);
                }
                Opcode::Rot2 => {
                    // Swap top two: [a, b] → [b, a]
                    let len = self.runtime.stack.len();
                    self.runtime.stack.swap(len - 1, len - 2);
                    continue;
                }
                Opcode::Rot3 => {
                    // Rotate top three: [a, b, c] → [c, a, b]
                    // Uses in-place rotation without cloning
                    let len = self.runtime.stack.len();
                    // Move c out, then shift a→b→c, then put c at a's position
                    // Equivalent to: [..rest, a, b, c] → [..rest, c, a, b]
                    self.runtime.stack[len - 3..].rotate_right(1);
                    continue;
                }
                // Constants & Literals
                Opcode::LoadConst => {
                    if self.runtime.stack.len() < self.runtime.stack.capacity() {
                        let idx = cursor.word();
                        self.runtime
                            .stack
                            .push(cursor.saved.frame.code.constant(idx).copy_immediate());
                        continue;
                    }
                    drop(cursor);
                    let idx = self.cursor.frame.fetch_u16();
                    let value = self.cursor.frame.code.constant(idx);
                    self.push(value.clone_with_heap(self));
                }
                Opcode::LoadNone => {
                    if self.runtime.stack.len() < self.runtime.stack.capacity() {
                        self.runtime.stack.push(Value::None);
                        continue;
                    }
                    drop(cursor);
                    self.push(Value::None);
                }
                Opcode::LoadTrue => {
                    if self.runtime.stack.len() < self.runtime.stack.capacity() {
                        self.runtime.stack.push(Value::Bool(true));
                        continue;
                    }
                    drop(cursor);
                    self.push(Value::Bool(true));
                }
                Opcode::LoadFalse => {
                    if self.runtime.stack.len() < self.runtime.stack.capacity() {
                        self.runtime.stack.push(Value::Bool(false));
                        continue;
                    }
                    drop(cursor);
                    self.push(Value::Bool(false));
                }
                Opcode::BuildCell => {
                    drop(cursor);
                    self.push(Value::allocate(CellValue(Value::Undefined), self.heap));
                }
                Opcode::LoadSmallInt => {
                    if self.runtime.stack.len() < self.runtime.stack.capacity() {
                        self.runtime
                            .stack
                            .push(Value::Int(i64::from(cursor.byte().cast_signed())));
                        continue;
                    }
                    drop(cursor);
                    let n = self.cursor.frame.fetch_i8();
                    self.push(Value::Int(i64::from(n)));
                }
                // Variables - Specialized Local Loads (no operand)
                Opcode::LoadLocal0 => {
                    let slot = 0;
                    if self.runtime.try_load_local(cursor.base, slot) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.load_local(slot));
                }
                Opcode::LoadLocal1 => {
                    let slot = 1;
                    if self.runtime.try_load_local(cursor.base, slot) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.load_local(slot));
                }
                Opcode::LoadLocal2 => {
                    let slot = 2;
                    if self.runtime.try_load_local(cursor.base, slot) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.load_local(slot));
                }
                Opcode::LoadLocal3 => {
                    let slot = 3;
                    if self.runtime.try_load_local(cursor.base, slot) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.load_local(slot));
                }
                // Variables - General Local Operations
                Opcode::LoadLocal => {
                    let slot = u16::from(cursor.byte());
                    if self.runtime.try_load_local(cursor.base, slot) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.load_local(slot));
                }
                Opcode::LoadLocalW => {
                    let slot = cursor.word();
                    if self.runtime.try_load_local(cursor.base, slot) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.load_local(slot));
                }
                Opcode::StoreLocal => {
                    let slot = u16::from(cursor.byte());
                    if self.runtime.try_store_local(cursor.base, slot) {
                        continue;
                    }
                    drop(cursor);
                    self.store_local(slot);
                }
                Opcode::StoreLocalW => {
                    let slot = cursor.word();
                    if self.runtime.try_store_local(cursor.base, slot) {
                        continue;
                    }
                    drop(cursor);
                    self.store_local(slot);
                }
                Opcode::LiftToTop => {
                    drop(cursor);
                    let n = self.cursor.frame.fetch_u8();
                    // Move the item at TOS - n to TOS, shifting items in
                    // between down by one. Single `rotate_left(1)` on the
                    // affected slice does exactly that.
                    let len = self.stack.len();
                    let src_idx = len - 1 - n as usize;
                    self.stack[src_idx..].rotate_left(1);
                }
                Opcode::SelectMetaclass => {
                    drop(cursor);
                    let keywords = usize::from(self.cursor.frame.fetch_u8());
                    let bases = self.stack.len() - keywords - 2;
                    match type_::prepare_metaclass(self.peek(), &self.stack[bases], self) {
                        Ok(winner) => {
                            let candidate = self.pop();
                            candidate.drop_with(self);
                            self.push(winner);
                            // Put the callable below its arguments for the call after the class body.
                            self.stack[bases - 1..].rotate_right(1);
                        }
                        Err(error) => catch!(self, error),
                    }
                }
                Opcode::SinkTop => {
                    drop(cursor);
                    let n = usize::from(self.cursor.frame.fetch_u8());
                    // Move TOS beneath the n items below it: one rotation of the
                    // affected slice, the mirror image of `LiftToTop`.
                    let len = self.stack.len();
                    self.stack[len - 1 - n..].rotate_right(1);
                }
                Opcode::RaiseUnboundLocal => {
                    drop(cursor);
                    let name_idx = self.cursor.frame.fetch_u16();
                    let name_id = StringId::from_index(name_idx);
                    catch!(self, self.unbound_local_error(0, Some(name_id)));
                }
                Opcode::DeleteLocal => {
                    drop(cursor);
                    let slot = u16::from(self.cursor.frame.fetch_u8());
                    try_catch!(self, self.delete_local(slot, false));
                }
                Opcode::DeleteLocalW => {
                    drop(cursor);
                    let (slot, class_scope) = self.cursor.frame.fetch_u16_u8();
                    try_catch!(self, self.delete_local(slot, class_scope != 0));
                }
                Opcode::DeleteGlobal => {
                    drop(cursor);
                    let slot = self.cursor.frame.fetch_u16();
                    try_catch!(self, self.delete_global(slot));
                }
                // Variables - runtime name resolution (eval/exec snippets)
                Opcode::LoadName => {
                    drop(cursor);
                    let (slot, name_idx, flags) = self.cursor.frame.fetch_u16_u16_u8();
                    handle_load_result!(self, self.load_name(slot, StringId::from_index(name_idx), flags));
                }
                Opcode::StoreName => {
                    drop(cursor);
                    let (slot, name_idx, flags) = self.cursor.frame.fetch_u16_u16_u8();
                    try_catch!(self, self.store_name(slot, StringId::from_index(name_idx), flags));
                }
                Opcode::DeleteName => {
                    drop(cursor);
                    let (slot, name_idx, flags) = self.cursor.frame.fetch_u16_u16_u8();
                    try_catch!(self, self.delete_name(slot, StringId::from_index(name_idx), flags));
                }
                // Variables - Global Operations
                Opcode::LoadGlobal => {
                    drop(cursor);
                    let slot = self.cursor.frame.fetch_u16();
                    handle_load_result!(self, self.load_global(slot));
                }
                Opcode::LoadGlobalCallable => {
                    drop(cursor);
                    let (slot, name_idx) = self.cursor.frame.fetch_u16_u16();
                    let name_id = StringId::from_index(name_idx);
                    try_catch!(self, self.load_global_callable(slot, name_id));
                }
                Opcode::StoreGlobal => {
                    drop(cursor);
                    let slot = self.cursor.frame.fetch_u16();
                    self.store_global(slot);
                }
                // Variables - Cell Operations (closures)
                Opcode::LoadCell => {
                    drop(cursor);
                    let slot = self.cursor.frame.fetch_u16();
                    try_catch!(self, self.load_cell(slot));
                }
                Opcode::StoreCell => {
                    drop(cursor);
                    let slot = self.cursor.frame.fetch_u16();
                    self.store_cell(slot);
                }
                Opcode::DeleteCell => {
                    drop(cursor);
                    let slot = self.cursor.frame.fetch_u16();
                    try_catch!(self, self.delete_cell(slot));
                }
                // Binary Operations - route through exception handling for tracebacks
                Opcode::BinaryAdd => {
                    if self.runtime.arithmetic(i64::checked_add, |a, b| a + b) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.binary_add());
                }
                Opcode::BinarySub => {
                    if self.runtime.arithmetic(i64::checked_sub, |a, b| a - b) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.binary_sub());
                }
                Opcode::BinaryMul => {
                    if self.runtime.arithmetic(i64::checked_mul, |a, b| a * b) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.binary_mult());
                }
                Opcode::BinaryDiv => {
                    drop(cursor);
                    try_catch!(self, self.binary_div());
                }
                Opcode::BinaryFloorDiv => {
                    drop(cursor);
                    try_catch!(self, self.binary_floordiv());
                }
                Opcode::BinaryMod => {
                    drop(cursor);
                    try_catch!(self, self.binary_mod());
                }
                Opcode::BinaryPow => {
                    drop(cursor);
                    try_catch!(self, self.binary_pow());
                }
                // Bitwise operations - only work on integers
                Opcode::BinaryAnd => {
                    drop(cursor);
                    try_catch!(self, self.binary_and());
                }
                Opcode::BinaryOr => {
                    drop(cursor);
                    try_catch!(self, self.binary_or());
                }
                Opcode::BinaryXor => {
                    drop(cursor);
                    try_catch!(self, self.binary_xor());
                }
                Opcode::BinaryLShift => {
                    drop(cursor);
                    try_catch!(self, self.binary_lshift());
                }
                Opcode::BinaryRShift => {
                    drop(cursor);
                    try_catch!(self, self.binary_rshift());
                }
                Opcode::BinaryMatMul => {
                    drop(cursor);
                    try_catch!(self, self.binary_matmul());
                }
                // Comparison Operations
                Opcode::CompareEq => {
                    if self.runtime.compare(opcode) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.compare_eq());
                }
                Opcode::CompareNe => {
                    if self.runtime.compare(opcode) {
                        continue;
                    }
                    drop(cursor);
                    handle_call_result!(self, self.compare_ne());
                }
                Opcode::CompareLt => {
                    if self.runtime.compare(opcode) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.compare_lt());
                }
                Opcode::CompareLe => {
                    if self.runtime.compare(opcode) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.compare_le());
                }
                Opcode::CompareGt => {
                    if self.runtime.compare(opcode) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.compare_gt());
                }
                Opcode::CompareGe => {
                    if self.runtime.compare(opcode) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.compare_ge());
                }
                Opcode::CompareIs => {
                    drop(cursor);
                    try_catch!(self, self.compare_is());
                }
                Opcode::CompareIsNot => {
                    drop(cursor);
                    try_catch!(self, self.compare_is_not());
                }
                Opcode::CompareIn => {
                    drop(cursor);
                    handle_call_result!(self, self.compare_membership(false));
                }
                Opcode::CompareNotIn => {
                    drop(cursor);
                    handle_call_result!(self, self.compare_membership(true));
                }
                // Unary Operations
                Opcode::ToBool => {
                    if matches!(self.runtime.stack.last(), Some(Value::Bool(_))) {
                        continue;
                    }
                    drop(cursor);
                    let value = self.pop();
                    let result = value.py_bool(self);
                    value.drop_with(self);
                    handle_call_result!(self, result);
                }
                Opcode::UnaryNot => {
                    if let Some(Value::Bool(truth)) = self.runtime.stack.last_mut() {
                        *truth = !*truth;
                        continue;
                    }
                    drop(cursor);
                    match self.peek_truth_sync() {
                        Ok(value) => {
                            self.pop().drop_with(self);
                            self.push(Value::Bool(!value));
                        }
                        Err(error) => catch!(self, error),
                    }
                }
                Opcode::UnaryNeg => {
                    drop(cursor);
                    try_catch!(self, self.unary_neg());
                }
                Opcode::UnaryPos => {
                    drop(cursor);
                    try_catch!(self, self.unary_pos());
                }
                Opcode::UnaryInvert => {
                    drop(cursor);
                    try_catch!(self, self.unary_invert());
                }
                // `+=`, `-=`, `*=`, `&=`, `|=`, and `^=` try mutation before binary fallback.
                Opcode::InplaceAdd => {
                    if self.runtime.arithmetic(i64::checked_add, |a, b| a + b) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.inplace_add());
                }
                Opcode::InplaceSub => {
                    if self.runtime.arithmetic(i64::checked_sub, |a, b| a - b) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.inplace_sub());
                }
                Opcode::InplaceMul => {
                    if self.runtime.arithmetic(i64::checked_mul, |a, b| a * b) {
                        continue;
                    }
                    drop(cursor);
                    try_catch!(self, self.inplace_mult());
                }
                Opcode::InplaceDiv => {
                    drop(cursor);
                    try_catch!(self, self.binary_div());
                }
                Opcode::InplaceFloorDiv => {
                    drop(cursor);
                    try_catch!(self, self.binary_floordiv());
                }
                Opcode::InplaceMod => {
                    drop(cursor);
                    try_catch!(self, self.binary_mod());
                }
                Opcode::InplacePow => {
                    drop(cursor);
                    try_catch!(self, self.binary_pow());
                }
                Opcode::InplaceAnd => {
                    drop(cursor);
                    try_catch!(self, self.inplace_and());
                }
                Opcode::InplaceOr => {
                    drop(cursor);
                    try_catch!(self, self.inplace_or());
                }
                Opcode::InplaceXor => {
                    drop(cursor);
                    try_catch!(self, self.inplace_xor());
                }
                Opcode::InplaceLShift => {
                    drop(cursor);
                    try_catch!(self, self.binary_lshift());
                }
                Opcode::InplaceRShift => {
                    drop(cursor);
                    try_catch!(self, self.binary_rshift());
                }
                // Collection Building - route through exception handling
                Opcode::BuildList => {
                    drop(cursor);
                    let count = self.cursor.frame.fetch_u16() as usize;
                    self.build_list(count);
                }
                Opcode::BuildTuple => {
                    drop(cursor);
                    let count = self.cursor.frame.fetch_u16() as usize;
                    self.build_tuple(count);
                }
                Opcode::BuildDict => {
                    drop(cursor);
                    let count = self.cursor.frame.fetch_u16() as usize;
                    try_catch!(self, self.build_dict(count));
                }
                Opcode::BuildSet => {
                    drop(cursor);
                    let count = self.cursor.frame.fetch_u16() as usize;
                    try_catch!(self, self.build_set(count));
                }
                Opcode::FormatValue => {
                    drop(cursor);
                    let flags = self.cursor.frame.fetch_u8();
                    try_catch!(self, self.format_value(flags));
                }
                Opcode::BuildFString => {
                    drop(cursor);
                    let count = self.cursor.frame.fetch_u16() as usize;
                    try_catch!(self, self.build_fstring(count));
                }
                Opcode::BuildSlice => {
                    drop(cursor);
                    try_catch!(self, self.build_slice());
                }
                Opcode::ListExtend => {
                    drop(cursor);
                    try_catch!(self, self.list_extend());
                }
                Opcode::ListToTuple => {
                    drop(cursor);
                    try_catch!(self, self.list_to_tuple());
                }
                Opcode::DictMerge => {
                    drop(cursor);
                    let func_name_id = self.cursor.frame.fetch_u16();
                    try_catch!(self, self.dict_merge(func_name_id));
                }
                Opcode::MethodDictMerge => {
                    drop(cursor);
                    let func_name_id = self.cursor.frame.fetch_u16();
                    try_catch!(self, self.method_dict_merge(func_name_id));
                }
                // PEP 448 literal building
                Opcode::DictUpdate => {
                    drop(cursor);
                    let depth = self.cursor.frame.fetch_u8() as usize;
                    try_catch!(self, self.dict_update(depth));
                }
                Opcode::SetExtend => {
                    drop(cursor);
                    let depth = self.cursor.frame.fetch_u8() as usize;
                    try_catch!(self, self.set_extend(depth));
                }
                // Comprehension Building - append/add/set items during iteration
                Opcode::ListAppend => {
                    drop(cursor);
                    let depth = self.cursor.frame.fetch_u8() as usize;
                    try_catch!(self, self.list_append(depth));
                }
                Opcode::SetAdd => {
                    drop(cursor);
                    let depth = self.cursor.frame.fetch_u8() as usize;
                    try_catch!(self, self.set_add(depth));
                }
                Opcode::DictSetItem => {
                    drop(cursor);
                    let depth = self.cursor.frame.fetch_u8() as usize;
                    try_catch!(self, self.dict_set_item(depth));
                }
                // Subscript & Attribute - route through exception handling
                Opcode::BinarySubscr => {
                    drop(cursor);
                    let index = self.pop();
                    let obj = self.pop();
                    let result = obj.py_getitem(&index, self);
                    obj.drop_with(self);
                    index.drop_with(self);
                    match result {
                        Ok(v) => self.push(v),
                        Err(e) => catch!(self, e),
                    }
                }
                Opcode::StoreSubscr => {
                    drop(cursor);
                    // Stack order: value, obj, index (TOS)
                    let index = self.pop();
                    let mut obj = self.pop();
                    let value = self.pop();
                    let result = obj.py_setitem(index, value, self);
                    obj.drop_with(self);
                    if let Err(e) = result {
                        catch!(self, e);
                    }
                }
                Opcode::DeleteSubscr => {
                    drop(cursor);
                    let index = self.pop();
                    let obj = self.pop();
                    let result = obj.py_delitem(index, self);
                    obj.drop_with(self);
                    try_catch!(self, result);
                }
                Opcode::PrepareCallAttr => {
                    drop(cursor);
                    let name = StringId::from_index(self.cursor.frame.fetch_u16());
                    // The fast path saves the target directly. Dynamic lookup can start a getter
                    // frame or suspend for the host, so finish lookup before running argument code.
                    if !self.try_prepare_call_attr(name) {
                        handle_call_result!(self, self.prepare_dynamic_call_attr(name));
                    }
                }
                Opcode::LoadAttr => {
                    drop(cursor);
                    let name_idx = self.cursor.frame.fetch_u16();
                    let name_id = StringId::from_index(name_idx);
                    handle_call_result!(self, self.load_attr(name_id));
                }
                Opcode::LoadSubmodule => {
                    drop(cursor);
                    let (name_idx, path_idx) = self.cursor.frame.fetch_u16_u16();
                    let path_id = StringId::from_index(path_idx);
                    // the module a following `LoadAttrImport` names in its `ImportError`
                    self.cursor.frame.import_from_module = Some(path_id);
                    handle_call_result!(self, self.load_submodule(StringId::from_index(name_idx), path_id));
                }
                Opcode::LoadAttrImport => {
                    drop(cursor);
                    let name_idx = self.cursor.frame.fetch_u16();
                    let name_id = StringId::from_index(name_idx);
                    // the compiler emits this only after the statement's `LoadModule`
                    let module_id = self
                        .cursor
                        .frame
                        .import_from_module
                        .expect("LoadAttrImport runs after its LoadModule set the frame's module");
                    handle_call_result!(self, self.load_attr_import(name_id, module_id));
                }
                Opcode::StoreAttr => {
                    drop(cursor);
                    let name_idx = self.cursor.frame.fetch_u16();
                    let name_id = StringId::from_index(name_idx);
                    match self.store_attr(name_id) {
                        Ok(CallResult::Value(value)) => value.drop_with(self),
                        Ok(CallResult::FramePushed) => self.current_frame_mut().result = FrameResult::Discard,
                        Ok(other) => {
                            let error = self.unsupported_call_result(other);
                            catch!(self, error);
                        }
                        Err(error) => catch!(self, error),
                    }
                }
                // Control Flow
                Opcode::Jump => {
                    cursor.jump();
                    continue;
                }
                Opcode::JumpIfTrue | Opcode::JumpIfFalse | Opcode::JumpIfTrueOrPop | Opcode::JumpIfFalseOrPop => {
                    if cursor.branch(&mut self.runtime.stack, opcode) {
                        continue;
                    }
                    drop(cursor);
                    let offset = self.cursor.frame.fetch_i16();
                    match self.peek_truth_sync() {
                        Ok(truth) => {
                            let jump = truth == matches!(opcode, Opcode::JumpIfTrue | Opcode::JumpIfTrueOrPop);
                            if !jump || matches!(opcode, Opcode::JumpIfTrue | Opcode::JumpIfFalse) {
                                self.pop().drop_with(self);
                            }
                            if jump {
                                jump_relative!(self.cursor.frame.ip, offset);
                            }
                        }
                        Err(error) => catch!(self, error),
                    }
                }
                // Iteration - route through exception handling
                Opcode::GetIter => {
                    drop(cursor);
                    let value = self.pop();
                    handle_call_result!(self, value.into_py_iter(self));
                }
                Opcode::ForIter => {
                    drop(cursor);
                    let offset = self.cursor.frame.fetch_i16();
                    let Value::Ref(heap_id) = *self.peek() else {
                        return Err(RunError::internal("ForIter: expected iterator ref on stack"));
                    };
                    let stack_base = self.stack.len();
                    let result = PyValue::from_heap(heap_id, self.heap).py_next(self);
                    match result {
                        Ok(Some(CallResult::Value(item))) => self.push(item),
                        Ok(Some(call)) => {
                            handle_call_result!(self, self.catch_deferred_iteration(call, stack_base));
                        }
                        Err(error) if !error.is_stop_iteration() => catch!(self, error),
                        Ok(None) => {
                            self.pop().drop_with(self);
                            jump_relative!(self.cursor.frame.ip, offset);
                        }
                        Err(error) => {
                            error.drop_with(self);
                            self.pop().drop_with(self);
                            jump_relative!(self.cursor.frame.ip, offset);
                        }
                    }
                    // drop-lint: ignore drop bytecode::vm::call::CallResult -- Value's item is pushed; every other call moves into catch_deferred_iteration.
                }
                // Function Calls
                Opcode::CallFunction => {
                    drop(cursor);
                    let arg_count = self.cursor.frame.fetch_u8() as usize;
                    handle_call_result!(self, self.exec_call_function(arg_count));
                }
                Opcode::CallBuiltinFunction => {
                    drop(cursor);
                    let (builtin_id, arg_count) = self.cursor.frame.fetch_u8_u8();
                    let result = self.exec_call_builtin_function(builtin_id, arg_count as usize);
                    handle_call_result!(self, result);
                }
                Opcode::CallBuiltinType => {
                    drop(cursor);
                    let (type_id, arg_count) = self.cursor.frame.fetch_u8_u8();
                    let arg_count = arg_count as usize;

                    handle_call_result!(self, self.exec_call_builtin_type(type_id, arg_count));
                }
                Opcode::CallFunctionKw => {
                    drop(cursor);
                    // Fetch operands: pos_count, kw_count, then kw_count name indices
                    let (pos_count, kw_count) = self.cursor.frame.fetch_u8_u8();
                    let (pos_count, kw_count) = (pos_count as usize, kw_count as usize);

                    handle_call_result!(self, self.exec_call_function_kw(pos_count, kw_count));
                }
                Opcode::CallAttr => {
                    drop(cursor);
                    // CallAttr: u16 name_id, u8 arg_count
                    // Stack: [obj, arg1, arg2, ..., argN] -> [result]
                    let (name_idx, arg_count) = self.cursor.frame.fetch_u16_u8();
                    let name_id = StringId::from_index(name_idx);
                    let arg_count = arg_count as usize;

                    handle_call_result!(self, self.exec_call_attr(name_id, arg_count));
                }
                Opcode::CallAttrKw | Opcode::CallPreparedAttr => {
                    drop(cursor);
                    // CallAttrKw: u16 name_id, u8 pos_count, u8 kw_count, then kw_count u16 name indices
                    // Stack: [obj, pos_args..., kw_values...] -> [result]
                    let (name_idx, pos_count, kw_count) = self.cursor.frame.fetch_u16_u8_u8();
                    let name_id = StringId::from_index(name_idx);
                    let (pos_count, kw_count) = (pos_count as usize, kw_count as usize);

                    handle_call_result!(
                        self,
                        self.exec_call_attr_kw(name_id, pos_count, kw_count, opcode == Opcode::CallPreparedAttr)
                    );
                }
                Opcode::CallFunctionExtended => {
                    drop(cursor);
                    let flags = self.cursor.frame.fetch_u8();
                    let has_kwargs = (flags & 0x01) != 0;

                    handle_call_result!(self, self.exec_call_function_extended(has_kwargs));
                }
                Opcode::CallAttrExtended | Opcode::CallPreparedAttrExtended => {
                    drop(cursor);
                    let (name_idx, flags) = self.cursor.frame.fetch_u16_u8();
                    let name_id = StringId::from_index(name_idx);
                    let has_kwargs = (flags & 0x01) != 0;

                    handle_call_result!(
                        self,
                        self.exec_call_attr_extended(name_id, has_kwargs, opcode == Opcode::CallPreparedAttrExtended)
                    );
                }
                // Function Definition
                Opcode::MakeFunction => {
                    drop(cursor);
                    let (func_idx, defaults_count) = self.cursor.frame.fetch_u16_u8();
                    let func_id = FunctionId::from_index(func_idx);
                    let defaults_count = defaults_count as usize;

                    // A function defined under an explicit globals dict carries it.
                    let globals = self
                        .cursor
                        .frame
                        .namespace
                        .as_deref()
                        .and_then(FrameNamespace::dict_globals);
                    if defaults_count == 0 && globals.is_none() {
                        // No defaults - use inline Value::Function (no heap allocation)
                        self.push(Value::DefFunction(func_id));
                    } else {
                        // Pop default values from stack (drain maintains order: first pushed = first in vec)
                        let defaults = self.pop_n(defaults_count);
                        if let Some(globals) = globals {
                            self.heap.inc_ref(globals);
                        }

                        // Create FunctionDefaults on heap and push reference
                        self.push(Value::allocate(
                            FunctionDefaults {
                                func_id,
                                defaults,
                                globals,
                            },
                            self.heap,
                        ));
                    }
                }
                Opcode::MakeClosure => {
                    drop(cursor);
                    let (func_idx, defaults_count, cell_count) = self.cursor.frame.fetch_u16_u8_u8();
                    let func_id = FunctionId::from_index(func_idx);
                    let (defaults_count, cell_count) = (defaults_count as usize, cell_count as usize);

                    // Pop cells from stack (pushed after defaults, so on top)
                    // Cells are Value::Ref pointing to HeapData::Cell
                    // We use individual pops which reverses order, so we need to reverse back
                    let mut cells = Vec::with_capacity(cell_count);
                    for _ in 0..cell_count {
                        // mut needed for dec_ref_forget when memory-model-checks feature is enabled
                        #[cfg_attr(not(feature = "memory-model-checks"), expect(unused_mut))]
                        let mut cell_val = self.pop();
                        match &cell_val {
                            Value::Ref(heap_id) => {
                                // Keep the reference - the Closure will own the HeapId
                                cells.push(*heap_id);
                                // Mark the Value as dereferenced since Closure takes ownership
                                // of the reference count (we don't call drop_with because
                                // we're not decrementing the refcount, just transferring it)
                                #[cfg(feature = "memory-model-checks")]
                                cell_val.dec_ref_forget();
                            }
                            _ => {
                                return Err(RunError::internal("MakeClosure: expected cell reference on stack"));
                            }
                        }
                    }
                    // Reverse to get original order (individual pops reverse the order)
                    cells.reverse();

                    // Pop default values from stack (drain maintains order: first pushed = first in vec)
                    let defaults = self.pop_n(defaults_count);
                    let globals = self
                        .cursor
                        .frame
                        .namespace
                        .as_deref()
                        .and_then(FrameNamespace::dict_globals);
                    if let Some(globals) = globals {
                        self.heap.inc_ref(globals);
                    }

                    // Create Closure on heap and push reference
                    self.push(Value::allocate(
                        Closure {
                            func_id,
                            cells: cells.into_boxed_slice(),
                            defaults: defaults.into_boxed_slice(),
                            globals,
                        },
                        self.heap,
                    ));
                }
                // Exception Handling
                Opcode::Raise => {
                    drop(cursor);
                    let exc = self.pop();
                    let error = self.make_exception(&exc, true); // is_raise=true, hide caret
                    // Re-raise an instance as-is so `raise e` preserves `e`'s
                    // identity, like CPython. A bare type or non-exception has
                    // nothing to reuse and rebuilds from the error.
                    let raised = match &exc {
                        Value::Ref(id) if matches!(self.heap.get(*id), HeapData::Exception(_)) => Some(exc),
                        _ => {
                            exc.drop_with(self);
                            None
                        }
                    };
                    if let Some(result) = self.handle_exception_with_value(error, raised) {
                        return Err(result);
                    }
                    yield_if_parked!(self);
                }
                Opcode::Assert => {
                    drop(cursor);
                    let flags = self.cursor.frame.fetch_u8();
                    let cmp_op =
                        decode_assert_flags(flags & !ASSERT_CHECKED).expect("invalid assert flags in bytecode");
                    if flags & ASSERT_CHECKED == 0 {
                        try_catch!(self, self.assert_legacy(cmp_op));
                    } else {
                        try_catch!(self, self.assert_test(cmp_op));
                    }
                }
                Opcode::AssertFailed => {
                    drop(cursor);
                    let cmp_op =
                        decode_assert_flags(self.cursor.frame.fetch_u8()).expect("invalid assert flags in bytecode");
                    let error = self.assert_failed_msg(cmp_op);
                    catch!(self, error);
                }
                Opcode::RaiseFrom => {
                    drop(cursor);
                    let cause = self.pop();
                    let exc = self.pop();
                    if let Some(result) = self.raise_with_cause(exc, cause) {
                        return Err(result);
                    }
                    yield_if_parked!(self);
                }
                Opcode::Reraise => {
                    drop(cursor);
                    // Clone rather than pop: a locally caught bare raise must
                    // preserve its enclosing handler's active exception.
                    let (error, raised) = self.reraise_exception();
                    if let Some(result) = self.handle_exception_with_value(error, raised) {
                        return Err(result);
                    }
                    yield_if_parked!(self);
                }
                Opcode::ClearException => {
                    drop(cursor);
                    // Pop the current exception from the stack
                    // This restores the previous exception context (if any)
                    if let Some(exc) = self.exception_stack.pop() {
                        exc.drop_with(self);
                    }
                }
                Opcode::CheckExcMatch => {
                    drop(cursor);
                    // Stack: [exception, exc_type] -> [exception, bool]
                    let exc_type = self.pop();
                    let exception = self.peek();
                    let result = self.check_exc_match(exception, &exc_type);
                    exc_type.drop_with(self);
                    match result {
                        Ok(matched) => self.push(Value::Bool(matched)),
                        // An invalid `except` type (e.g. `except 123:` or a
                        // nested tuple) raises a `TypeError`. As in CPython this
                        // is an ordinary exception raised while evaluating the
                        // clause: it propagates out of the whole `try` and may be
                        // caught by an enclosing handler, so route it through the
                        // exception machinery rather than aborting the run.
                        Err(err) => catch!(self, err),
                    }
                }
                Opcode::Yield => {
                    drop(cursor);
                    let mode = self.cursor.frame.fetch_u8();
                    let exit = if mode == YIELD_FROM {
                        match self.yield_from() {
                            Ok(exit) => exit,
                            Err(error) => {
                                catch!(self, error);
                                None
                            }
                        }
                    } else {
                        self.yield_value()
                    };
                    if let Some(exit) = exit {
                        return Ok(exit);
                    }
                }
                // Return
                Opcode::ReturnValue => 'handled: {
                    drop(cursor);
                    let value = self.pop();
                    if !self.cursor.frame.generator.is_plain() {
                        if self.cursor.frame.generator.is_generator() {
                            if let Some(error) = self.return_from_generator(value) {
                                return Err(error);
                            }
                            yield_if_parked!(self);
                        } else {
                            match self.return_to_delegating_generator(value) {
                                Ok(Some(exit)) => return Ok(exit),
                                Ok(None) => {}
                                Err(error) => catch!(self, error),
                            }
                        }
                        break 'handled;
                    }
                    if self.suspended_frames.is_empty() {
                        // Last frame - check if this is main task or spawned task
                        let is_main_task = self.is_main_task();

                        if is_main_task {
                            // Module-level return - we're done
                            return Ok(FrameExit::Return(value));
                        }

                        // Spawned task completed - handle task completion
                        let result = self.handle_task_completion(value);
                        match result {
                            Ok(AwaitResult::ValueReady(v)) => {
                                self.push(v);
                            }
                            Ok(AwaitResult::FramePushed) => {}
                            Ok(AwaitResult::Yield(pending)) => {
                                // All tasks blocked - return to host
                                return Ok(FrameExit::ResolveFutures(pending));
                            }
                            Err(e) => catch!(self, e),
                        }
                        break 'handled;
                    }
                    // Read the initializer flag before popping the frame.
                    let result = self.current_frame().result;
                    let is_init = self.current_frame().is_initializer;
                    if let FrameResult::LazyImport(binding) = result
                        && let Err(err) = self.finish_lazy_import(binding, &value)
                    {
                        value.drop_with(self);
                        catch!(self, err);
                        break 'handled;
                    }
                    // Pop current frame; `stop` requests returning to the host
                    // (e.g. `evaluate_function`).
                    let stop = self.pop_frame();
                    if is_init {
                        if !matches!(value, Value::None) {
                            // CPython raises at the `Foo(...)` call site: the
                            // initializer frame is already popped, so the traceback
                            // matches (no `__init__` frame).
                            let type_name = value.py_type_name(self);
                            value.drop_with(self);
                            let err = ExcType::type_error_init_return(type_name);
                            if stop {
                                // The initializer was driven by `evaluate_function`
                                // and its frame boundary is already popped —
                                // propagate directly rather than unwinding into
                                // frames that must not observe this error. The
                                // pending instance left on the operand stack is
                                // reclaimed by the eventual `handle_exception`
                                // stack drain (or final teardown).
                                return Err(err);
                            }
                            catch!(self, err);
                            break 'handled;
                        }
                        // `__init__` returned None — discard it. The instance was
                        // pushed onto the caller's stack before this frame ran and
                        // is the real result of `Foo(...)`.
                        value.drop_with(self);
                        if stop {
                            let instance = self.pop();
                            return Ok(FrameExit::Return(instance));
                        }
                        // Instance (or imported module) already on the caller's
                        // stack — push nothing.
                        try_catch!(
                            self,
                            self.finish_module_init(matches!(result, FrameResult::LazySubmodule))
                        );
                    } else if matches!(result, FrameResult::MatchAttr) && !stop {
                        let Value::Ref(id) = &value else {
                            unreachable!("match continuation returns a tuple")
                        };
                        let HeapData::Tuple(pair) = self.heap.get(*id) else {
                            unreachable!("match continuation returns a tuple")
                        };
                        let [attr, found] = pair.as_slice() else {
                            unreachable!("match continuation returns a pair")
                        };
                        let attr = attr.clone_with_heap(self.heap);
                        let found = found.clone_with_heap(self.heap);
                        value.drop_with(self);
                        self.push(attr);
                        self.push(found);
                    } else if matches!(result, FrameResult::Discard) && !stop {
                        value.drop_with(self);
                    } else if stop {
                        // This frame indicated evaluation should stop - return to host with value
                        // e.g. `evaluate_function`
                        return Ok(FrameExit::Return(value));
                    } else {
                        self.push(value);
                    }
                }
                // Async/Await
                Opcode::Await => {
                    drop(cursor);
                    let result = self.exec_get_awaitable(true);
                    match result {
                        Ok(AwaitResult::ValueReady(value)) => {
                            self.push(value);
                        }
                        Ok(AwaitResult::FramePushed) => {}
                        Ok(AwaitResult::Yield(pending_calls)) => {
                            // All tasks are blocked - return control to host
                            return Ok(FrameExit::ResolveFutures(pending_calls));
                        }
                        Err(e) => {
                            catch!(self, e);
                        }
                    }
                }
                // Unpacking - route through exception handling
                Opcode::UnpackSequence => {
                    drop(cursor);
                    let count = self.cursor.frame.fetch_u8() as usize;
                    try_catch!(self, self.unpack_sequence(count));
                }
                Opcode::UnpackEx => {
                    drop(cursor);
                    let (before, after) = self.cursor.frame.fetch_u8_u8();
                    try_catch!(self, self.unpack_ex(before as usize, after as usize));
                }
                // Pattern matching
                Opcode::MatchShape => {
                    drop(cursor);
                    let (length, flags) = self.cursor.frame.fetch_u16_u8();
                    try_catch!(self, self.match_shape(length, flags));
                }
                Opcode::MatchKeys => {
                    drop(cursor);
                    let mode = self.cursor.frame.fetch_u8();
                    if mode == MATCH_KEYS_REST {
                        try_catch!(self, self.match_keys_rest());
                    } else {
                        try_catch!(self, self.match_keys());
                    }
                }
                Opcode::MatchClass => {
                    drop(cursor);
                    let nargs = usize::from(self.cursor.frame.fetch_u8());
                    try_catch!(self, self.match_class(nargs));
                }
                Opcode::MatchAttr => {
                    drop(cursor);
                    let index = usize::from(self.cursor.frame.fetch_u8());
                    handle_call_result!(self, self.match_attr(index));
                }
                Opcode::ImportStar => {
                    drop(cursor);
                    let mode = self.cursor.frame.fetch_u8();
                    if mode == IMPORT_STAR_BIND {
                        try_catch!(self, self.import_star_bind());
                    } else {
                        handle_call_result!(self, self.import_star_value(mode));
                    }
                }
                // Special
                Opcode::Nop => {
                    drop(cursor);
                    // No operation
                }
                // Module Operations
                Opcode::LoadLazyImport => {
                    drop(cursor);
                    let id = self.cursor.frame.fetch_u16();
                    try_catch!(self, self.load_lazy_import(FunctionId::from_index(id)));
                }
                Opcode::LoadModule => {
                    drop(cursor);
                    let module_id = self.cursor.frame.fetch_u16();
                    // for the `LoadAttrImport`s of a `from ... import`; harmless for a bare `import`
                    self.cursor.frame.import_from_module = Some(StringId::from_index(module_id));
                    handle_call_result!(self, self.load_module(module_id));
                }
                // Context Managers
                Opcode::BeforeWith => {
                    drop(cursor);
                    handle_call_result!(self, self.exec_before_with());
                }
                Opcode::WithExit => {
                    drop(cursor);
                    handle_call_result!(self, self.exec_with_exit());
                }
                Opcode::WithExceptStart => {
                    drop(cursor);
                    handle_call_result!(self, self.exec_with_except_start());
                }
            }
            cursor = Dispatch::new(&mut self.cursor);
        }
    }

    /// Loads the first module in an import: a top-level name or the package named by leading dots.
    /// `LoadSubmodule` resolves the remaining dotted components.
    fn load_module(&mut self, module_id: u16) -> RunResult<CallResult> {
        let name_id = StringId::from_index(module_id);
        let name = self.interns.get_str(name_id);
        if name.starts_with('.') {
            // `from . import x`: the compiler names the package by its dots alone
            self.import_relative_package(name.len())
        } else {
            self.import_absolute(name, self.interns.static_string(name_id))
        }
    }

    /// Resolves native names before looking for vendored, file or host modules.
    pub(super) fn import_absolute(&mut self, name: &str, static_name: Option<StaticStrings>) -> RunResult<CallResult> {
        match static_name.and_then(|name| self.import_native(name)) {
            Some(id) => Ok(CallResult::Value(Value::Ref(id))),
            None => self.import_top_level(name),
        }
    }

    /// Returns an owned reference if `name` is native. `os.path` and `posixpath` share one entry.
    pub(crate) fn import_native(&mut self, name: StaticStrings) -> Option<HeapId> {
        let module = StandardLib::from_static(name)?;
        let key = if module == StandardLib::OsPath {
            StaticStrings::Posixpath
        } else {
            name
        }
        .into();
        if let Some(id) = self.modules.get_id(key) {
            self.heap.inc_ref(id);
            Some(id)
        } else {
            let id = module.create(self);
            self.runtime.modules.insert_native(key, id, self.runtime.heap);
            Some(id)
        }
    }

    /// Resumes execution after an external call completes.
    ///
    /// Pushes the return value onto the stack and continues execution.
    ///
    /// If the paused OS call has a pending effect, the result is routed
    /// through the corresponding helper (file-state update or `os.listdir`
    /// name reduction) before it is pushed back to Python.
    pub fn resume(&mut self, obj: MontyObject) -> Result<FrameExit, RunError> {
        // Pre-conversion effects reshape the raw host object; a post-conversion
        // effect waits in the slot until the value exists to apply it to.
        let obj = match self.pending_effect.take() {
            Some(PendingEffect::Pre(effect)) => match effect.reshape(obj, self) {
                Ok(Reshaped::Value(obj)) => obj,
                Ok(Reshaped::Call { call, effect }) => return self.suspend_again(call, effect),
                Err(err) => return self.resume_with_exception(err),
            },
            // Builds its result straight from the raw reply, never converting it.
            Some(PendingEffect::Scan(effect)) => {
                return match effect.apply(Ok(obj), self) {
                    Ok(value) => {
                        self.push(value);
                        self.run_external()
                    }
                    Err(err) => self.resume_with_exception(err),
                };
            }
            post => {
                // drop-lint: ignore drop std::option::Option<os_dispatch::PendingEffect> — TODO: triage refcount finding.
                self.pending_effect = post;
                obj
            }
        };
        // These effects do not import the reply: sleeps ignore it, and seek only reads the stat size.
        let obj = match self.pending_effect.take() {
            Some(PendingEffect::Post(PostConversionEffect::DiscardResult)) => {
                self.push(Value::None);
                return self.run_external();
            }
            Some(PendingEffect::Post(PostConversionEffect::SleepResult { result, destination })) => {
                match destination {
                    SleepDestination::Value => {
                        let settled = self.settled_sleep(result);
                        self.push(settled);
                    }
                    SleepDestination::Wait(wait) => {
                        // A timer answer is only a wake-up signal: its value is
                        // irrelevant, and an already-settled timer is what the
                        // wait reads at first await.
                        result.drop_with(self);

                        let timer = self.settled_awaitable(Value::None);
                        let wait = self.install_wait_timer(wait, timer);

                        self.push(wait);
                    }
                }
                return self.run_external();
            }
            Some(PendingEffect::Post(PostConversionEffect::FileSeekEnd { file_id, offset })) => {
                return match apply_file_seek_end(file_id, offset, &obj, self) {
                    Ok(value) => {
                        self.push(value);
                        self.run_external()
                    }
                    Err(err) => self.resume_with_exception(err),
                };
            }
            effect => {
                // drop-lint: ignore drop std::option::Option<os_dispatch::PendingEffect> — TODO: triage refcount finding.
                self.pending_effect = effect;
                obj
            } // MIR drops the reply effect at the end of the match.
              // drop-lint: ignore drop os_dispatch::PostConversionEffect — TODO: triage refcount finding.
        };
        // Output-only entropy replies must raise the os.urandom contract error at the draw.
        let seeding = matches!(
            self.pending_effect,
            Some(PendingEffect::Post(PostConversionEffect::SeedRandom { .. }))
        );
        let reply_type = seeding.then(|| obj.as_ref().type_name().to_owned());
        // Surface resource-exhaustion failures from `to_value` (e.g. a host
        // string whose `heap.allocate` trips `max_memory`) as the same
        // `RunError::Resource` that pure-Monty allocations produce, so the
        // user sees `MemoryError` instead of `RuntimeError: invalid return
        // type`. Other input errors stay as `RuntimeError`.
        let value = match obj.to_value(self) {
            Ok(value) => value,
            Err(InvalidInputError::Resource(err)) => return Err(RunError::from(err)),
            Err(InvalidInputError::InvalidType(_)) if let Some(type_name) = reply_type => {
                let effect = self.pending_effect.take();
                release_pending_effect(effect, self.heap);
                return self.resume_with_exception(urandom_reply_error(Err(&type_name), SEED_BYTES));
            }
            Err(other @ InvalidInputError::InvalidType(_)) => {
                return Err(
                    SimpleException::new(ExcType::RuntimeError, Some(format!("invalid return type: {other}"))).into(),
                );
            }
        };
        let result = match self.pending_effect.take() {
            Some(PendingEffect::Post(PostConversionEffect::BufferStore { file_id })) => {
                apply_buffer_store(file_id, value, self)
            }
            // Parsing runs outside `run_external`, so it needs its own execution-clock window.
            Some(PendingEffect::Post(PostConversionEffect::JsonLoad { file_id })) => {
                self.heap.tracker().on_execution_start();
                let parsed = apply_json_load(file_id, value, self);
                self.heap.tracker().on_execution_stop();
                parsed
            }
            Some(PendingEffect::Post(PostConversionEffect::BufferLoad { file_id })) => {
                return match apply_buffer_load(file_id, value, self) {
                    Ok(()) => self.run_external(),
                    Err(error) => self.resume_with_exception(error),
                };
            }
            Some(PendingEffect::Post(PostConversionEffect::FileNext { file_id, default })) => {
                apply_file_next(file_id, default, value, self)
            }
            Some(PendingEffect::Post(PostConversionEffect::WritePosition {
                file_id,
                payload_length,
                text_length,
                result_none,
                ..
            })) => apply_write_position(file_id, payload_length, text_length, result_none, value, self),
            Some(PendingEffect::Post(PostConversionEffect::FileSeekEnd { .. })) => {
                unreachable!("file seek stat replies are handled before conversion")
            }
            Some(PendingEffect::Post(PostConversionEffect::LoadThenCall {
                file_id,
                callable,
                args,
            })) => return self.resume_load_then_call(file_id, callable, args, value),
            Some(PendingEffect::Post(PostConversionEffect::OpenName { name, newline })) => {
                apply_open_name(name, newline, value, self)
            }
            Some(PendingEffect::Post(PostConversionEffect::SeedRandom { target, retry })) => {
                // The retried draw can call Python before `run_external`.
                self.heap.tracker().on_execution_start();
                let result = apply_seed_random(target, retry, value, self);
                self.heap.tracker().on_execution_stop();
                result
            }
            Some(PendingEffect::Post(PostConversionEffect::ClockReading { reading })) => {
                apply_clock_reading(reading, value, self)
            }
            Some(PendingEffect::Import(pending)) => {
                self.heap.tracker().on_execution_start();
                let result = self.finish_host_import(&pending, value);
                self.heap.tracker().on_execution_stop();
                result
            }
            // The sleeps were answered above; any pre-conversion effect was consumed.
            Some(
                PendingEffect::Post(PostConversionEffect::DiscardResult | PostConversionEffect::SleepResult { .. })
                | PendingEffect::Pre(_)
                | PendingEffect::Scan(_),
            )
            | None => Ok(value),
            // drop-lint: ignore drop os_dispatch::PendingEffect — TODO: triage refcount finding.
            // drop-lint: ignore 2 drop os_dispatch::PostConversionEffect — TODO: triage refcount finding.
        };
        match result {
            Ok(value) => {
                self.push(value);
                self.run_external()
            }
            Err(err) => self.resume_with_exception(err),
        }
    }

    /// `LoadThenCall` resume: installs the host content, then replays the call
    /// that found its file unread. The call's own outcome decides what happens
    /// next, since the replay may itself suspend (a second unread file).
    fn resume_load_then_call(
        &mut self,
        file_id: HeapId,
        callable: Value,
        args: ArgValues,
        value: Value,
    ) -> Result<FrameExit, RunError> {
        if let Err(err) = apply_buffer_load(file_id, value, self) {
            callable.drop_with(self);
            args.drop_with(self);
            return self.resume_with_exception(err);
        }
        // The replay runs Python (a `fieldnames` iterator, a dialect object's attributes)
        // outside `run_external`, so it needs its own execution-clock window.
        self.heap.tracker().on_execution_start();
        let result = self.call_function(&callable, args);
        self.heap.tracker().on_execution_stop();
        callable.drop_with(self);
        match result {
            Ok(CallResult::Value(value)) => {
                self.push(value);
                self.run_external()
            }
            Ok(CallResult::FramePushed | CallResult::CallerRestored) => self.run_external(),
            Ok(CallResult::OsCall(call)) => self.suspend_again(call, None),
            Ok(CallResult::OsCallWithEffect { call, effect }) => self.suspend_again(call, Some(effect)),
            Ok(other) => {
                other.drop_with(self);
                Err(RunError::internal(
                    "LoadThenCall: replayed call produced an unexpected result",
                ))
            }
            Err(err) => self.resume_with_exception(err),
        }
    }

    /// Yields the next call of a multi-step operation from `resume`: the VM is
    /// still suspended at the same instruction, so the host sees another
    /// `OsCall` and the eventual value is pushed where the first would have been.
    /// A call answered locally (a NUL byte in a predicate) resumes Python at once.
    fn suspend_again(&mut self, call: OsFunctionCall, effect: Option<PendingEffect>) -> Result<FrameExit, RunError> {
        match self.prepare_os_call(call, effect) {
            Ok(Some(exit)) => Ok(exit),
            Ok(None) => self.run_external(),
            Err(err) => self.resume_with_exception(err),
        }
    }

    /// Sets the instruction IP used for exception table lookup and traceback generation.
    ///
    /// Used by `run()` to restore the IP to the load instruction's position before
    /// raising `NameError` for auto-injected `ExtFunction` values, so the traceback
    /// points to the name reference rather than the call expression.
    pub fn set_instruction_ip(&mut self, ip: usize) {
        self.cursor.instruction_ip = ip;
    }

    /// Resumes execution after an external call raised an exception.
    ///
    /// Uses the exception handling mechanism to try to catch the exception.
    /// If caught, continues execution at the handler. If not, propagates the error.
    ///
    /// Also clears any pending file effect so user code that catches a
    /// host-side OS exception can retry without stale in-flight state.
    pub fn resume_with_exception(&mut self, error: RunError) -> Result<FrameExit, RunError> {
        if let Some(effect) = self.pending_effect.take() {
            match effect {
                // Resume on attempting to unlink missing file with unlink(missing_ok=True)
                PendingEffect::Pre(PreConversionEffect::Unlink { missing_ok: true }) if matches!(&error, RunError::Exc(raise) if raise.exc.exc_type() == ExcType::FileNotFoundError) =>
                {
                    error.drop_with(self);
                    self.push(Value::None);
                    return self.run_external();
                }
                PendingEffect::Post(
                    PostConversionEffect::BufferStore { file_id } | PostConversionEffect::JsonLoad { file_id },
                ) => {
                    if let HeapReadOutput::OpenFile(file) = self.heap.read(file_id) {
                        file.get_mut(self.heap).clear_pending_read();
                        drop(file);
                    }
                    self.heap.dec_ref(file_id);
                }
                PendingEffect::Post(PostConversionEffect::WritePosition {
                    file_id,
                    previous_position,
                    previous_length,
                    ..
                }) => {
                    if let HeapReadOutput::OpenFile(file) = self.heap.read(file_id) {
                        file.get_mut(self.heap)
                            .rollback_write_position(previous_position, previous_length);
                        drop(file);
                    }
                    self.heap.dec_ref(file_id);
                }
                // Nothing was installed or seeded, so there is nothing to roll
                // back: dropping the pin and any stashed value is the whole undo.
                PendingEffect::Post(
                    effect @ (PostConversionEffect::BufferLoad { .. }
                    | PostConversionEffect::FileNext { .. }
                    | PostConversionEffect::LoadThenCall { .. }
                    | PostConversionEffect::FileSeekEnd { .. }
                    | PostConversionEffect::SeedRandom { .. }
                    | PostConversionEffect::SleepResult { .. }),
                ) => effect.release(self.heap),
                // A walk or glob turns an `OSError` into its result, as CPython's
                // do for a failed `scandir`; anything else still raises.
                PendingEffect::Scan(effect) if effect.absorbs(&error) => {
                    return match effect.apply(Err(error), self) {
                        Ok(value) => {
                            self.push(value);
                            self.run_external()
                        }
                        Err(err) => self.resume_with_exception(err),
                    };
                }
                PendingEffect::Scan(effect) => effect.release(self.heap),
                PendingEffect::Import(_) => {}
                // Hold no state or heap references — nothing to roll back.
                PendingEffect::Pre(_)
                | PendingEffect::Post(
                    PostConversionEffect::OpenName { .. }
                    | PostConversionEffect::DiscardResult
                    | PostConversionEffect::ClockReading { .. },
                ) => {}
            }
            // drop-lint: ignore drop os_dispatch::PendingEffect — TODO: triage refcount finding.
            // drop-lint: ignore drop os_dispatch::PostConversionEffect — TODO: triage refcount finding.
        }
        // Use the normal exception handling mechanism
        // handle_exception returns None if caught, Some(error) if not caught
        if let Some(uncaught_error) = self.handle_exception(error) {
            // The turn ends here without entering the run loop, so this is its
            // only chance at the limit re-check every host turn ends with.
            return self.finish_host_turn(Err(uncaught_error));
        }
        yield_if_parked!(self);
        // Exception was caught, continue execution
        self.run_external()
    }

    // ========================================================================
    // Stack Operations
    // ========================================================================

    /// Pushes a value onto the operand stack.
    #[inline]
    pub(crate) fn push(&mut self, value: Value) {
        self.stack.push(value);
    }

    /// Pops a value from the operand stack.
    #[inline]
    pub(super) fn pop(&mut self) -> Value {
        self.stack.pop().expect("stack underflow")
    }

    /// Old bytecode may pass unconverted operands to a branch or unary negation.
    #[inline]
    fn peek_truth_sync(&mut self) -> RunResult<bool> {
        if let Value::Bool(value) = self.peek() {
            Ok(*value)
        } else {
            let this = self;
            let value = this.peek().clone_with_heap(this.heap);
            defer_drop!(value, this);
            value.py_bool_sync(this)
        }
    }

    /// Consumes a boolean already validated by conversion or a builtin predicate.
    #[inline]
    pub(super) fn pop_bool(&mut self) -> bool {
        match self.pop() {
            Value::Bool(value) => value,
            other => {
                other.drop_with(self);
                unreachable!("expected a validated boolean on the stack")
            }
        }
    }

    /// Peeks at the top of the operand stack without removing it.
    #[inline]
    pub(super) fn peek(&self) -> &Value {
        self.stack.last().expect("stack underflow")
    }

    /// Pops n values from the stack in reverse order (first popped is last in vec).
    pub(super) fn pop_n(&mut self, n: usize) -> Vec<Value> {
        let start = self.stack.len() - n;
        self.stack.drain(start..).collect()
    }

    // ========================================================================
    // Frame Operations
    // ========================================================================

    /// Returns the frame currently executing, or the parked placeholder.
    #[inline]
    pub(crate) fn current_frame(&self) -> &CallFrame<'h> {
        &self.cursor.frame
    }

    /// Returns mutable access to the current frame.
    #[inline]
    pub(super) fn current_frame_mut(&mut self) -> &mut CallFrame<'h> {
        &mut self.cursor.frame
    }

    /// Pushes a frame, releasing its state if the recursion limit rejects it.
    pub(super) fn push_frame(&mut self, frame: CallFrame<'h>) -> RunResult<()> {
        if !self.cursor.frame.is_parked
            && let Err(e) = self.incr_recursion()
        {
            self.cleanup_frame_state(frame);
            return Err(e.into());
        }
        self.push_admitted_frame(frame);
        Ok(())
    }

    /// Installs a frame after any required recursion reservation.
    fn push_admitted_frame(&mut self, frame: CallFrame<'h>) {
        let caller = mem::replace(&mut self.cursor.frame, frame);
        self.suspended_frames.push(caller);
    }

    /// Pops the current frame from the call stack.
    ///
    /// Cleans up the frame's stack region and namespace (except for global namespace).
    /// Syncs `instruction_ip` to the parent frame's IP so that exception handling
    /// looks up handlers in the correct frame's exception table.
    ///
    /// Returns `true` if this frame indicated evaluation should stop when popped.
    pub(super) fn pop_frame(&mut self) -> bool {
        let is_frozen = self.current_frame_is_frozen();
        let caller = self.suspended_frames.pop().expect("cannot pop the root frame");
        let frame = mem::replace(&mut self.cursor.frame, caller);
        let should_return = frame.should_return;
        self.cleanup_frame_state(frame);
        // Sync instruction_ip to the restored caller so exception table lookups
        // target the correct frame after returning from a nested run() call.
        self.cursor.instruction_ip = self.cursor.frame.ip;
        if is_frozen {
            debug_assert!(self.frozen_frame_depth > 0, "frozen frame must own a depth reservation");
            self.frozen_frame_depth -= 1;
        } else if !self.cursor.frame.is_parked {
            self.decr_recursion();
        }
        should_return
    }

    /// Releases what a finished frame owns: its stack region, open handlers and namespace.
    #[inline]
    fn cleanup_frame_state(&mut self, frame: CallFrame<'_>) {
        // Clean up frame's stack region (locals + operand stack, which now
        // includes any in-flight comprehension variables — the operand-stack
        // drain naturally covers them).
        self.runtime
            .stack
            .drain(frame.stack_base()..)
            .for_each(|value| value.drop_with(&mut *self.runtime.heap));
        // An exception unwinding out of a handler leaves that handler's entry
        // behind; a later raise in the caller must not see it as being handled.
        self.runtime
            .exception_stack
            .drain(frame.exception_stack_base()..)
            .drop_with(self.runtime.heap);
        // Almost every frame has no namespace; skip the release call for those.
        if let Some(namespace) = frame.namespace {
            namespace.drop_with(self.heap);
        }
        // A generator frame discarded without yielding or returning completes it.
        if !frame.generator.is_plain() {
            frame.generator.drop_with(self.heap);
        }
    }

    /// Drops the current task's operand and exception stacks and discards its frames.
    /// Leaves a parked frame until another task is activated, or the VM is dropped.
    pub(super) fn cleanup_current_task(&mut self) {
        self.runtime.stack.drain(..).drop_with(self.runtime.heap);
        self.runtime.exception_stack.drain(..).drop_with(self.runtime.heap);
        for frame in self.runtime.suspended_frames.drain(..) {
            frame.namespace.drop_with(self.runtime.heap);
            frame.generator.drop_with(self.runtime.heap);
        }
        self.cursor.frame.namespace.take().drop_with(self.heap);
        mem::take(&mut self.cursor.frame.generator).drop_with(self.heap);
        self.cursor.frame.park(self.module_code);
        self.frozen_frame_depth = 0;
    }

    /// Runs the trial-deletion cycle collector.
    ///
    /// Roots are not enumerated by the VM: every value held in the stack,
    /// globals, exception stack, scheduler tasks, JSON-string cache, etc.
    /// already keeps its referent alive via refcount, so the collector treats
    /// any non-zero refcount as proof of liveness. See
    /// [`HeapReader::collect_cycles`].
    ///
    /// Returns the number of unreachable heap entries freed during the sweep.
    fn run_gc(&mut self) -> usize {
        self.heap.collect_cycles()
    }

    /// Forces a GC cycle and returns the freed count.
    ///
    /// This is only compiled for tests so integration tests can reproduce GC
    /// bugs deterministically.
    #[cfg(feature = "test-hooks")]
    pub(crate) fn __force_gc_for_tests(&mut self) -> usize {
        self.run_gc()
    }

    /// Releases everything the scheduler still holds, as dropping the VM
    /// would.
    ///
    /// A run can end with tasks still live — a task detached from a failed
    /// gather outlives it, and the module can return before that task next
    /// gets a turn. Their references are real, so the leak check in
    /// `run_ref_counts_with_tracker` has to run *after* this rather than
    /// count them as unreachable.
    #[cfg(feature = "ref-count-return")]
    pub(crate) fn __finalize_tasks_for_tests(&mut self) {
        self.cleanup_current_task();
        self.runtime.scheduler.cleanup(self.runtime.heap);
    }

    /// Returns surviving tasks' pending calls when every task is blocked
    /// or [`yield_if_parked`] detects that dispatch has no runnable frame.
    /// With no pending calls, report the stall now: resuming cannot progress
    /// and would obscure the discarded task that caused it.
    pub(super) fn pending_futures_exit(&self) -> Result<FrameExit, RunError> {
        let pending_call_ids = self.scheduler.pending_call_ids();
        if pending_call_ids.is_empty() {
            Err(RunError::internal(
                "asyncio scheduler stalled: no task to run and no pending external calls",
            ))
        } else {
            Ok(FrameExit::ResolveFutures(pending_call_ids))
        }
    }

    /// Returns the source position for the instruction currently executing.
    pub(super) fn current_position(&self) -> CodeRange {
        self.cursor
            .frame
            .code
            .location_for_offset(self.cursor.instruction_ip)
            .map_or_default(LocationEntry::range)
    }

    /// Returns the position a suspension at the current instruction reports.
    ///
    /// `instruction_ip` still names the suspending opcode; its location entry
    /// gives the byte range, so this reads no source.
    pub(crate) fn suspension_position(&self) -> SourceRange {
        let frame = &self.cursor.frame;
        // A synthetic continuation has no source of its own: a direct host call belongs to its caller.
        self.code_position(frame.code, self.cursor.instruction_ip)
            .or_else(|| self.code_position(self.suspended_frames.last()?.code, frame.call_offset? as usize))
            .unwrap_or_else(SourceRange::unknown)
    }

    /// Returns the source position of the `await` the main task is blocked on.
    ///
    /// The position reported when every task is blocked on host futures: the
    /// blocked main task may be the loaded context, or parked in the scheduler
    /// with its frames saved while a spawned task ran last.
    pub(crate) fn main_task_position(&self) -> SourceRange {
        if self.is_main_task() && !self.cursor.frame.is_parked {
            self.suspension_position()
        } else {
            // `save_task_context` pushes the executing frame last.
            self.scheduler
                .main_task()
                .and_then(|task| {
                    let (frame, callers) = task.frames.split_last()?;
                    let code = |id| frame_code(self.interns, self.module_code, id);
                    self.code_position(code(frame.function_id), task.instruction_ip)
                        .or_else(|| self.code_position(code(callers.last()?.function_id), frame.call_offset? as usize))
                })
                .unwrap_or_else(SourceRange::unknown)
        }
    }

    /// The byte range of the instruction at `offset` in `code`, named by its source.
    fn code_position(&self, code: &Code, offset: usize) -> Option<SourceRange> {
        code.location_for_offset(offset).map(|entry| {
            let range = entry.range();
            SourceRange::new(
                self.interns.get_filename(range.filename),
                range.start_byte,
                range.end_byte,
            )
        })
    }

    /// Captures the caller's current bytecode offset for a call site, or `None`
    /// while the VM is parked with no active Python task.
    ///
    /// The cheap counterpart to [`current_position`](Self::current_position):
    /// no location-table scan, so it is affordable on every call. Out-of-range
    /// offsets (an invariant violation) degrade to `None` rather than panic.
    pub(super) fn current_offset(&self) -> Option<u32> {
        if self.cursor.frame.is_parked {
            None
        } else {
            u32::try_from(self.cursor.instruction_ip).ok()
        }
    }

    /// Resolves a raw caller offset (`CallFrame::call_offset`) to a source
    /// [`CodeRange`] against the current frame's code, during traceback unwind
    /// once the failing frame has been popped so the current frame is the caller.
    pub(super) fn resolve_offset(&self, offset: u32) -> CodeRange {
        self.cursor
            .frame
            .code
            .location_for_offset(offset as usize)
            .map_or_default(LocationEntry::range)
    }

    // ========================================================================
    // Variable Operations
    // ========================================================================

    /// Loads a local variable and pushes it onto the stack.
    ///
    /// Raises `UnboundLocalError` if the slot holds `Undefined` — every reachable
    /// `LoadLocal*` slot is registered as assigned by the compiler, so an undefined
    /// value can only mean access-before-assignment.
    fn load_local(&mut self, slot: u16) -> RunResult<()> {
        let index = self.cursor.frame.stack_base() + usize::from(slot);
        match self.stack[index] {
            Value::Ref(id) => {
                self.stack.reserve(1);
                self.heap.inc_ref(id);
                self.push(Value::Ref(id));
            }
            Value::Int(value) => self.push(Value::Int(value)),
            Value::Float(value) => self.push(Value::Float(value)),
            Value::Undefined => {
                cold_path();
                let name = self.cursor.frame.code.local_name(slot);
                return Err(self.unbound_local_error(slot, name));
            }
            ref value => self.push(value.copy_immediate()),
        }
        Ok(())
    }

    /// Loads a global variable in call context, pushing an external function for undefined names.
    ///
    /// Unlike `load_global`, this never yields `NameLookup`. When the variable is undefined,
    /// it allocates an external function so that the subsequent `CallFunction` opcode can
    /// yield `FunctionCall` instead. Before doing so it tries the builtin fallback
    /// (see [`builtin_for_name`]) so `f()` style calls into a builtin still work when
    /// the name happens to have a module slot allocated (e.g. because the module also
    /// `def`-binds the same name elsewhere) but that slot is currently `Undefined`.
    fn load_global_callable(&mut self, slot: u16, name_id: StringId) -> RunResult<()> {
        let value = self.globals[slot as usize].clone_with_heap(self);

        if matches!(value, Value::Undefined) {
            if let Some(builtin) = self.builtin_for_name(name_id) {
                self.push(builtin);
                return Ok(());
            }
            // A reserved module dunder (e.g. `__name__`) in call position resolves
            // to its fixed value; the subsequent call then fails with the usual
            // "object is not callable" error, matching CPython.
            if let Some(value) = self.module_dunder(name_id) {
                self.push(value);
                return Ok(());
            }
            // Save the load instruction's IP so NameError tracebacks point to the name
            self.ext_function_load_ip = Some(self.cursor.instruction_ip);
            let function = self
                .runtime
                .heap
                .get_ext_function(self.runtime.interns.get_str(name_id), false);
            self.push(function);
            Ok(())
        } else {
            self.push_import_binding(value, LazyBinding::Slot(slot), None)
        }
    }

    /// Creates an UnboundLocalError for a local variable accessed before assignment.
    fn unbound_local_error(&self, slot: u16, name: Option<StringId>) -> RunError {
        let name_str = match name {
            Some(id) => self.interns.get_str(id).to_string(),
            None => format!("<local {slot}>"),
        };
        ExcType::unbound_local_error(&name_str).into()
    }

    /// Returns the builtin value for a name, if the name happens to match a builtin.
    ///
    /// Function-level global reads fall back to builtins at runtime when the module
    /// slot is `Undefined`, mirroring CPython's `globals → builtins` lookup order.
    /// Function-scope name resolution never substitutes `Expr::Builtin` at parse time
    /// (see `prepare::resolve_name_or_builtin`), so this fallback is also what makes
    /// late-binding patterns work:
    ///
    /// ```python
    /// def f(): return sum(...)   # uses builtin sum
    /// f()
    /// def sum(*args): return 42  # later module-level shadow
    /// f()                        # picks up the user-defined sum
    /// ```
    ///
    /// The first call hits `globals[sum_slot] = Undefined` and falls back here to
    /// the builtin; once `def sum` runs, the slot holds the user function and the
    /// fallback isn't taken anymore.
    fn builtin_for_name(&self, name_id: StringId) -> Option<Value> {
        Builtins::value_from_name(self.interns.get_str(name_id))
    }

    /// Returns the fixed value for a module-level dunder, or `None` if `name_id`
    /// does not name one of [`RESERVED_MODULE_DUNDERS`](crate::bytecode::RESERVED_MODULE_DUNDERS).
    ///
    /// Backs the read side of those dunders: `__name__` is always `'__main__'`
    /// (Monty only ever runs a top-level module) and `__debug__` is `True`
    /// (asserts always run). `__doc__`/`__spec__`/`__package__` default to
    /// `None` and `__annotations__` to a fresh empty dict — module-level
    /// annotations are not stored (see `limitations/typing.md`), so it is
    /// always empty. `__file__` is the script name's final component under the
    /// working directory the run started in. `__loader__` is deliberately
    /// *not* exposed: CPython only ever puts a loader object there (never
    /// `None`), so rather than diverge on the type we let it raise `NameError`
    /// like other unexposed dunders (`__cached__`, …).
    fn module_dunder(&self, name_id: StringId) -> Option<Value> {
        let value = match self.interns.get_str(name_id) {
            "__name__" => Value::InternString(self.interns.intern_static(StaticStrings::DunderMain)),
            "__debug__" => Value::Bool(true),
            "__file__" => Value::from_str(self.env.file(), self.heap),
            "__annotations__" => Value::allocate(Dict::new(), self.heap),
            "__doc__" | "__spec__" | "__package__" => Value::None,
            _ => return None,
        };
        Some(value)
    }

    /// Creates a NameError for an undefined global variable.
    fn name_error(&self, slot: u16, name: Option<StringId>) -> RunError {
        let name_str = match name {
            Some(id) => self.interns.get_str(id).to_string(),
            None => format!("<global {slot}>"),
        };
        ExcType::name_error(&name_str).into()
    }

    /// Pops the top of stack and stores it in a local variable.
    fn store_local(&mut self, slot: u16) {
        let value = self.pop();
        let index = self.cursor.frame.stack_base() + slot as usize;
        let old_value = mem::replace(&mut self.stack[index], value);
        old_value.drop_with(self);
    }

    /// Unbinds a function local or a class namespace entry.
    fn delete_local(&mut self, slot: u16, class_scope: bool) -> RunResult<()> {
        let index = self.cursor.frame.stack_base() + usize::from(slot);
        let old_value = mem::replace(&mut self.stack[index], Value::Undefined);
        if matches!(old_value, Value::Undefined) {
            let name = self.cursor.frame.code.local_name(slot);
            Err(if class_scope {
                self.name_error(slot, name)
            } else {
                self.unbound_local_error(slot, name)
            })
        } else {
            old_value.drop_with(self);
            Ok(())
        }
    }

    /// Loads a global variable and pushes it onto the stack.
    ///
    /// When the variable is undefined, falls back to builtin resolution (see
    /// [`builtin_for_name`]) before yielding `NameLookup` so the host can supply
    /// an external binding.
    #[inline]
    fn load_global(&mut self, slot: u16) -> Result<Option<FrameExit>, RunError> {
        let value = self.globals[slot as usize].clone_with_heap(self);

        // Check for undefined value — raise appropriate error or yield to host
        if matches!(value, Value::Undefined) {
            let name = self.global_name(slot);

            let Some(name_id) = name else {
                // No name available — raise NameError directly
                return Err(self.name_error(slot, None));
            };
            if let Some(builtin) = self.builtin_for_name(name_id) {
                self.push(builtin);
                return Ok(None);
            }
            if let Some(value) = self.module_dunder(name_id) {
                self.push(value);
                return Ok(None);
            }
            Ok(Some(FrameExit::NameLookup {
                name_id,
                namespace_slot: slot,
                is_global: true,
            }))
        } else {
            self.push_import_binding(value, LazyBinding::Slot(slot), None)?;
            Ok(None)
        }
    }

    /// Returns the interned name of a module-level global at `slot`, if known.
    ///
    /// Read from the live name map rather than the module `Code`, so slots
    /// first allocated after the module was compiled are named too.
    fn global_name(&self, slot: u16) -> Option<StringId> {
        self.global_names.names().get(usize::from(slot)).copied()
    }

    /// Pops the top of stack and stores it in a global variable.
    ///
    /// Reassigning a reserved module dunder (see [`RESERVED_MODULE_DUNDERS`]) is
    /// rejected at compile time (see `Compiler::compile_store`), so no name
    /// check is needed here.
    #[inline]
    fn store_global(&mut self, slot: u16) {
        let value = self.pop();
        self.set_global_slot(slot, value);
    }

    /// Binds `value` at a global slot, releasing what the slot held.
    fn set_global_slot(&mut self, slot: u16, value: Value) {
        let old_value = mem::replace(&mut self.globals[slot as usize], value);
        old_value.drop_with(self);
    }

    /// Deletes a global variable (sets it to `Undefined`).
    ///
    /// Raises `NameError` if the slot is already `Undefined`.
    fn delete_global(&mut self, slot: u16) -> RunResult<()> {
        if matches!(self.globals[slot as usize], Value::Undefined) {
            let name = self.global_name(slot);
            return Err(self.name_error(slot, name));
        }
        let old_value = mem::replace(&mut self.globals[slot as usize], Value::Undefined);
        old_value.drop_with(self);
        Ok(())
    }

    /// Reads the current value of the first positional parameter, including `Undefined`.
    pub(crate) fn frame_first_positional(&self) -> Option<&Value> {
        let func = self.interns.get_function(self.cursor.frame.function_id?);
        func.signature.has_positional_param().then(|| {
            let cell_slot = func
                .cell_var_slots
                .iter()
                .zip(&func.cell_param_indices)
                .find_map(|(&slot, &index)| (index == Some(0)).then_some(slot));
            if let Some(slot) = cell_slot {
                self.local_cell_value(slot.as_u16())
            } else {
                &self.stack[self.cursor.frame.stack_base()]
            }
        })
    }

    /// Reads a captured free variable, not a local of the same name.
    pub(crate) fn frame_free_var(&self, name: &str) -> Option<&Value> {
        let func = self.interns.get_function(self.cursor.frame.function_id?);
        let slot = func.free_var_slots.iter().map(|slot| slot.as_u16()).find(|&slot| {
            func.code
                .local_name(slot)
                .is_some_and(|id| self.interns.get_str(id) == name)
        })?;
        Some(self.local_cell_value(slot))
    }

    /// Reads the payload of a closure cell held in a frame local.
    fn local_cell_value(&self, slot: u16) -> &Value {
        let HeapData::Cell(cell) = self.heap.get(self.cell_id_from_local(slot)) else {
            unreachable!("cell slots hold cells")
        };
        &cell.0
    }

    /// Loads from a closure cell and pushes onto the stack.
    ///
    /// The cell `HeapId` is read from the frame's local variable slot on the stack
    /// (cells are stored as `Value::Ref(cell_id)` at known positions in the locals region).
    /// Returns a `NameError` if the cell value is undefined (free variable not bound).
    fn load_cell(&mut self, slot: u16) -> RunResult<()> {
        let value = self.local_cell_value(slot).clone_with_heap(self);

        // An undefined value raises the error CPython picks by cell kind: the
        // free-variable NameError only for a cell *captured* from an enclosing
        // function; an unbound cell this frame owns (a local captured by
        // nested functions) is an ordinary UnboundLocalError, like any local.
        if matches!(value, Value::Undefined) {
            value.drop_with(self);
            Err(self.unbound_cell_error(slot))
        } else {
            self.push(value);
            Ok(())
        }
    }

    /// Extracts the cell `HeapId` from a local variable slot on the stack.
    ///
    /// Cell variables are stored as `Value::Ref(cell_id)` in the frame's locals region.
    fn cell_id_from_local(&self, slot: u16) -> HeapId {
        match &self.stack[self.cursor.frame.stack_base() + slot as usize] {
            Value::Ref(cell_id) => *cell_id,
            other => panic!("LoadCell/StoreCell: expected cell reference in local slot {slot}, found {other:?}"),
        }
    }

    /// Whether `slot` holds a cell captured from an enclosing function (a
    /// free variable), as opposed to a cell this frame owns. Module frames
    /// (`function_id: None`) own all their cells — the only module-level
    /// cells are inlined-comprehension captures.
    fn is_free_var_slot(&self, slot: u16) -> bool {
        self.current_frame().function_id.is_some_and(|id| {
            self.interns
                .get_function(id)
                .free_var_slots
                .iter()
                .any(|s| s.as_u16() == slot)
        })
    }

    /// Creates a NameError for an unbound free variable.
    fn free_var_error(&self, name: Option<StringId>) -> RunError {
        let name_str = match name {
            Some(id) => self.interns.get_str(id).to_string(),
            None => "<free var>".to_string(),
        };
        ExcType::name_error_free_variable(&name_str).into()
    }

    /// Pops the top of stack and stores it in a closure cell.
    ///
    /// The cell `HeapId` is read from the frame's local variable slot on the stack.
    fn store_cell(&mut self, slot: u16) {
        let value = self.pop();
        // The guard will clean up the new value if we panic, or the old value if we swap
        let this = self;
        defer_drop_mut!(value, this);

        let cell_id = this.cell_id_from_local(slot);
        let HeapReadOutput::Cell(cell) = this.heap.read(cell_id) else {
            panic!("StoreCell: entry is not a Cell")
        };
        mem::swap(&mut cell.get_mut(this.heap).0, value);
    }

    /// Unbinds a closure cell, distinguishing an unbound local from a free variable.
    fn delete_cell(&mut self, slot: u16) -> RunResult<()> {
        let value = Value::Undefined;
        let this = self;
        defer_drop_mut!(value, this);

        let cell_id = this.cell_id_from_local(slot);
        let HeapReadOutput::Cell(cell) = this.heap.read(cell_id) else {
            panic!("DeleteCell: entry is not a Cell")
        };
        mem::swap(&mut cell.get_mut(this.heap).0, value);
        if matches!(value, Value::Undefined) {
            Err(this.unbound_cell_error(slot))
        } else {
            Ok(())
        }
    }

    /// Builds the error for an unbound cell based on whether this frame owns it.
    fn unbound_cell_error(&self, slot: u16) -> RunError {
        let name = self.cursor.frame.code.local_name(slot);
        if self.is_free_var_slot(slot) {
            self.free_var_error(name)
        } else {
            self.unbound_local_error(slot, name)
        }
    }
}

// `heap` is not a public field on VM, so this implementation needs to go here rather than in `heap.rs`
impl ContainsHeap for VM<'_> {
    fn heap(&self) -> &Heap {
        self.heap
    }
    fn dec_ref(&mut self, id: HeapId) {
        self.heap.dec_ref(id);
    }

    fn with_reader<R>(&mut self, f: impl FnOnce(&mut HeapReader<'_>) -> R) -> R {
        f(self.heap)
    }
}

/// Ensures proper reference-counting cleanup when the VM goes out of scope.
///
/// Releases in-flight heap references. The execution state owner releases
/// globals and completed modules at the end of the run or session.
impl Drop for VM<'_> {
    fn drop(&mut self) {
        release_pending_effect(self.pending_effect.take(), self.heap);
        self.pending_lookup_effect.take().drop_with(self.heap);
        self.cleanup_current_task();
        self.runtime.scheduler.cleanup(self.runtime.heap);
        if self.may_have_unfinished_imports {
            self.runtime.modules.remove_unfinished(self.runtime.heap);
        }
        self.runtime.json_string_cache.drop_all(self.runtime.heap);
    }
}
