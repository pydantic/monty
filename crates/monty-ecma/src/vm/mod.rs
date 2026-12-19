//! The bytecode interpreter.
//!
//! A [`Vm`] owns a session's heap, interns, realm and script scope for the
//! duration of a feed, plus one interleaved value stack holding every frame's
//! locals and operands. [`Vm::run`] is the dispatch loop; the other files in
//! this module implement the language's abstract operations on top of it:
//! `ops.rs` (conversions, operators), `property.rs` (the object model),
//! `call.rs` (calls, construction, closures), `number.rs` (number formatting)
//! and `inspect.rs` (`console.log` formatting).

pub(crate) mod call;
pub(crate) mod eval;
mod fast;
pub(crate) mod feed;
pub(crate) mod generator;
pub(crate) mod host;
pub(crate) mod inspect;
pub(crate) mod module;
pub(crate) mod number;
pub(crate) mod ops;
mod private;
pub(crate) mod promise;
pub(crate) mod property;
mod proxy;

use std::{collections::VecDeque, mem, sync::Arc};

use monty_types::{MontyException, OsPolicy, PrintWriter, ResourceError, ResourceTracker, StackFrame};
use serde::{Deserialize, Serialize};

use self::{
    generator::ResumeMode,
    host::HostRequest,
    promise::{Job, Timer},
};
use crate::{
    builtins::{console::ConsoleState, jsx, regexp},
    bytecode::{Code, Opcode},
    dialect::Dialect,
    error::{RunResult, Throw, stack_frame},
    function::Function,
    heap::{
        ContainsHeap, GeneratorState, Heap, HeapId, JsHeapData, JsObject, MapKey, PropFlags, PropertyKey, Settled,
        Target,
    },
    intern::{AtomId, FunctionId, Interns, SourceLines, StaticAtom},
    realm::{ErrorKind, Intrinsic, Realm, ScriptScope},
    string::JsString,
    value::{Constant, JsValue},
};

/// Allocations after which a checkpoint near the memory limit collects cycles.
const PRESSURE_GC_ALLOCATIONS: u32 = 1024;

/// Instructions between resource checkpoints (time, memory, GC).
const CHECK_INTERVAL: u8 = 255;

/// Nested `run` loops a native may stack (a callback calling a builtin
/// calling a callback…) before the Rust stack is protected by a `RangeError`.
pub(super) const MAX_REENTRANCY: usize = 200;

/// Everything a session keeps between feeds.
#[derive(Serialize, Deserialize)]
pub(crate) struct Session {
    pub heap: Heap,
    pub interns: Interns,
    pub realm: Realm,
    pub script: ScriptScope,
    pub script_name: String,
    /// The syntax every feed is parsed with, fixed by the first script name.
    #[serde(default)]
    pub dialect: Dialect,
    /// Feeds run so far; the next feed's index.
    pub feed_count: u32,
    /// `Math.random`'s generator state.
    pub random_state: u64,
    /// The id the next host call announces itself with.
    pub next_call_id: u32,
    /// Where the clock, the zone and the entropy come from.
    pub os_policy: OsPolicy,
    /// The ES modules imported so far, by path (each namespace owned).
    #[serde(default)]
    pub modules: module::ModuleRegistry,
    /// `console`'s counters, timers and group indentation.
    #[serde(default)]
    pub console: ConsoleState,
    /// The first `performance.now()` reading, in milliseconds since the epoch.
    #[serde(default)]
    pub time_origin: Option<f64>,
}

impl Session {
    /// Rebuilds the lookup indexes a dump leaves out.
    pub fn restore(&mut self) {
        self.interns.restore_index();
        self.script.restore_index();
    }
}

/// The interpreter for one feed: the session plus the run-time stacks.
pub(crate) struct Vm<'p> {
    pub session: Session,
    pub print: PrintWriter<'p>,
    /// Locals and operands of every frame, interleaved.
    stack: Vec<JsValue>,
    frames: Vec<Frame>,
    /// The exception a handler is about to receive through `PushException`.
    pending: Option<JsValue>,
    /// Frames an uncaught throw has unwound, innermost first.
    traceback: Vec<StackFrame>,
    ticks: u8,
    /// Depth of nested `run` loops entered from natives.
    reentrancy: usize,
    /// Builtins on the Rust stack (a builtin calling `toString` calling a
    /// builtin…), bounded like nested runs are.
    native_depth: usize,
    /// Builtin calls so far, for the amortized time check that covers builtins
    /// calling builtins, which run no bytecode and so never reach a checkpoint.
    native_calls: usize,
    /// The microtask queue: promise reactions and `queueMicrotask` callbacks.
    jobs: VecDeque<Job>,
    /// Pending timers, run in due order once the microtasks drain.
    timers: Vec<Timer>,
    /// The virtual clock timers are scheduled against, in milliseconds.
    timer_clock: f64,
    /// Ids handed out by `setTimeout`; the next one.
    timer_seq: u32,
    /// Rejected promises that had no handler when they were rejected
    /// (owned references); the first still unhandled at the end fails the feed.
    unhandled: Vec<(HeapId, Vec<StackFrame>)>,
    /// Whether the module body ran as an async function (top-level `await`).
    module_async: bool,
    /// The module body's completion value, kept while the queues drain.
    feed_result: Option<JsValue>,
    /// Promises waiting on host futures, by call id (owned references).
    host_futures: Vec<(u32, HeapId)>,
}

/// A function activation on the shared stack.
struct Frame {
    function: Arc<Function>,
    ip: usize,
    /// Offset of the instruction being executed, for locations.
    op_start: usize,
    /// Stack index of local slot 0.
    base: usize,
    /// Stack index where the operand stack starts (`base + locals`).
    operands: usize,
    /// The function object running (an owned reference), for `super`.
    callee: Option<HeapId>,
    /// `new.target`: the constructor `new` was applied to, else `undefined`.
    new_target: JsValue,
    /// How a `new` call's result is decided when the body returns.
    construct: Construct,
    /// The generator or coroutine object this frame belongs to (an owned
    /// reference), which a `Yield` or `await` parks it in.
    generator: Option<HeapId>,
    /// What happens to the frame's result when it leaves the stack.
    completion: Completion,
}

/// What a frame does with its result (or the throw escaping it) when it
/// leaves the stack. Frames the job queue starts carry the continuation
/// here instead of a Rust caller, so the dispatch loop stays flat and a
/// host call can suspend from any of them.
#[derive(Serialize, Deserialize)]
pub(crate) enum Completion {
    /// Hand the value to the caller: push it, or return it at the stop depth.
    Deliver,
    /// An async function's first run: its coroutine's promise is the call's
    /// result, delivered through the inner completion.
    Async(Box<Self>),
    /// An async function resumed by a job: the promise is settled, nothing is delivered.
    AsyncResumed,
    /// A promise reaction handler: settle `target` with the result or the throw.
    Settle(Target),
    /// A thenable's `then`: the result is discarded, a throw calls `reject`.
    Thenable { reject: JsValue },
    /// A `finally` callback: the stored settlement passes through to `target`
    /// once the callback's result settles; a throw replaces it.
    Finally { target: Target, settled: Settled },
    /// A callback whose result is discarded (`queueMicrotask`, timers); a
    /// throw is uncaught.
    Discard,
}

/// What a frame does with its return value under `new`.
#[derive(Serialize, Deserialize)]
enum Construct {
    /// An ordinary call: the returned value.
    Call,
    /// `new` on a function or base class: the object created up front,
    /// unless the body returns an object of its own.
    Base(JsValue),
    /// `new` on a derived class: `this` as `super()` initialized it, unless
    /// the body returns an object; a primitive return or no `super()` throws.
    Derived,
}

impl<'p> Vm<'p> {
    pub fn new(session: Session, print: PrintWriter<'p>) -> Self {
        Self {
            session,
            print,
            stack: Vec::new(),
            frames: Vec::new(),
            pending: None,
            traceback: Vec::new(),
            ticks: 0,
            reentrancy: 0,
            native_depth: 0,
            native_calls: 0,
            jobs: VecDeque::new(),
            timers: Vec::new(),
            timer_clock: 0.0,
            timer_seq: 1,
            unhandled: Vec::new(),
            module_async: false,
            feed_result: None,
            host_futures: Vec::new(),
        }
    }

    /// Gives the session back once the feed is over.
    pub fn into_session(mut self) -> Session {
        self.clear_stack(0);
        if let Some(pending) = self.pending.take() {
            pending.drop_with(&mut self.session.heap);
        }
        self.discard_jobs();
        if let Some(value) = self.feed_result.take() {
            value.drop_with(&mut self.session.heap);
        }
        for (_, promise) in mem::take(&mut self.host_futures) {
            self.session.heap.dec_ref(promise);
        }
        self.session
    }

    pub fn tracker(&self) -> &ResourceTracker {
        &self.session.heap.tracker
    }

    pub fn realm(&self) -> &Realm {
        &self.session.realm
    }

    /// The frames an uncaught throw unwound, outermost first.
    pub fn take_traceback(&mut self) -> Vec<StackFrame> {
        let mut frames = mem::take(&mut self.traceback);
        frames.reverse();
        frames
    }

    // === Dispatch ===

    /// Executes frames until the one at depth `stop_depth` returns (or, for
    /// a generator or async frame, suspends). A throw no frame above
    /// `stop_depth` catches unwinds those frames and surfaces as `Err`.
    pub(super) fn run(&mut self, stop_depth: usize) -> RunResult<Outcome> {
        loop {
            let delivery = match self.fast_step() {
                Ok(Step::Continue) => continue,
                Ok(Step::Return(value)) => self.finish_return(value).and_then(|value| self.leave_frame(value)),
                Ok(Step::InitialYield) => self.create_generator().map(Delivery::Value),
                Ok(Step::Yield { value, kind }) => self.yield_frame(value, kind),
                Ok(Step::Suspend(request)) => return Ok(Outcome::Suspend(request)),
                // a builtin called from this loop asked for the host; its result arrives on resume
                Err(Throw::Suspend(request)) => return Ok(Outcome::Suspend(*request)),
                Err(throw) => Err(throw),
            };
            let delivery = match delivery {
                Ok(delivery) => delivery,
                Err(throw) => match self.handle_throw(throw, stop_depth)? {
                    Some(delivery) => delivery,
                    None => continue,
                },
            };
            let at_stop = self.frames.len() == stop_depth;
            match delivery {
                Delivery::Value(value) if at_stop => return Ok(Outcome::Return(value)),
                Delivery::Value(value) => self.stack.push(value),
                Delivery::Yielded(value) if at_stop => return Ok(Outcome::Yield(value)),
                Delivery::Nothing if at_stop => return Ok(Outcome::Done),
                Delivery::Nothing => {}
                Delivery::Yielded(value) | Delivery::Propagate(value) => {
                    value.drop_with(&mut self.session.heap);
                    return Err(self.internal_error("misdelivered frame result"));
                }
            }
        }
    }

    /// Pops a frame that returned `value` and runs its continuation.
    fn leave_frame(&mut self, value: JsValue) -> RunResult<Delivery> {
        let (owner, completion) = self.pop_frame();
        let delivery = self.complete_frame(owner, completion, Settled::Fulfilled(value));
        if let Some(owner) = owner {
            self.session.heap.dec_ref(owner);
        }
        delivery
    }

    /// Runs a popped frame's continuation on its outcome. An async frame
    /// settles its promise first and delivers the promise instead.
    fn complete_frame(
        &mut self,
        owner: Option<HeapId>,
        completion: Completion,
        outcome: Settled,
    ) -> RunResult<Delivery> {
        let (completion, outcome) = match completion {
            Completion::Async(inner) => {
                let promise = self.settle_coroutine(owner, outcome)?;
                self.session.heap.inc_ref(promise);
                (*inner, Settled::Fulfilled(JsValue::Ref(promise)))
            }
            Completion::AsyncResumed => {
                self.settle_coroutine(owner, outcome)?;
                return Ok(Delivery::Nothing);
            }
            other => (other, outcome),
        };
        self.complete(completion, outcome)
    }

    /// Settles the promise of an async frame's coroutine, which is finished.
    fn settle_coroutine(&mut self, owner: Option<HeapId>, outcome: Settled) -> RunResult<HeapId> {
        let Some(coroutine) = owner else {
            outcome.into_value().drop_with(&mut self.session.heap);
            return Err(self.internal_error("async frame without a coroutine"));
        };
        let promise = self.coroutine_promise(coroutine);
        self.set_coroutine_state(coroutine, GeneratorState::Completed);
        match outcome {
            Settled::Fulfilled(value) => self.resolve_promise(promise, value)?,
            Settled::Rejected(reason) => {
                self.reject_promise(promise, reason);
                // an unhandled rejection reports the frames the throw unwound
                let traceback = mem::take(&mut self.traceback);
                if let Some((last, kept)) = self.unhandled.last_mut()
                    && *last == promise
                {
                    *kept = traceback;
                }
            }
        }
        Ok(promise)
    }

    /// Applies a continuation to a frame's outcome.
    fn complete(&mut self, completion: Completion, outcome: Settled) -> RunResult<Delivery> {
        Ok(match (completion, outcome) {
            (Completion::Deliver, Settled::Fulfilled(value)) => Delivery::Value(value),
            (Completion::Deliver | Completion::Discard, Settled::Rejected(reason)) => Delivery::Propagate(reason),
            (Completion::Discard, Settled::Fulfilled(value)) => {
                value.drop_with(&mut self.session.heap);
                Delivery::Nothing
            }
            (Completion::Settle(target), outcome) => {
                self.settle_target(target, outcome)?;
                Delivery::Nothing
            }
            (Completion::Thenable { reject }, Settled::Fulfilled(value)) => {
                self.drop_all(value, vec![reject]);
                Delivery::Nothing
            }
            (Completion::Thenable { reject }, Settled::Rejected(reason)) => {
                let result = self.call(reject, JsValue::Undefined, vec![reason])?;
                result.drop_with(&mut self.session.heap);
                Delivery::Nothing
            }
            (Completion::Finally { target, settled }, Settled::Fulfilled(result)) => {
                self.finish_finally(target, settled, result)?;
                Delivery::Nothing
            }
            (Completion::Finally { target, settled }, Settled::Rejected(reason)) => {
                settled.into_value().drop_with(&mut self.session.heap);
                self.settle_target(target, Settled::Rejected(reason))?;
                Delivery::Nothing
            }
            (Completion::Async(_) | Completion::AsyncResumed, outcome) => {
                outcome.into_value().drop_with(&mut self.session.heap);
                return Err(self.internal_error("async completion without a coroutine"));
            }
        })
    }

    /// Parks the top frame at a `yield` or `await`.
    fn yield_frame(&mut self, value: JsValue, kind: YieldKind) -> RunResult<Delivery> {
        let frame = self.frames.last().expect("frame");
        let Some(owner) = frame.generator else {
            value.drop_with(&mut self.session.heap);
            return Err(self.internal_error("suspension outside a generator"));
        };
        let delivery = match kind {
            YieldKind::Wrap | YieldKind::Raw => {
                let result = if kind == YieldKind::Raw {
                    value
                } else {
                    self.iter_result(value, false)
                };
                self.suspend_frame(owner);
                Delivery::Yielded(result)
            }
            YieldKind::Await => {
                let completion = self.suspend_frame(owner);
                self.await_value(owner, value)?;
                match completion {
                    Completion::Async(inner) => {
                        let promise = self.coroutine_promise(owner);
                        self.session.heap.inc_ref(promise);
                        self.complete(*inner, Settled::Fulfilled(JsValue::Ref(promise)))?
                    }
                    _ => Delivery::Nothing,
                }
            }
        };
        // the frame's reference; reactions keep an awaiting coroutine alive
        self.session.heap.dec_ref(owner);
        Ok(delivery)
    }

    /// [`run`](Self::run) for a frame that cannot yield.
    pub(super) fn run_to_return(&mut self, stop_depth: usize) -> RunResult<JsValue> {
        match self.run(stop_depth)? {
            Outcome::Return(value) => Ok(value),
            Outcome::Done => Ok(JsValue::Undefined),
            Outcome::Yield(value) => {
                value.drop_with(&mut self.session.heap);
                Err(self.internal_error("unexpected yield"))
            }
            Outcome::Suspend(_) => Err(self.internal_error("a nested run suspended for the host")),
        }
    }

    /// Routes a throw: a value goes to the nearest handler (or rejects the
    /// async frame it escapes, which then delivers its promise), a resource
    /// error ends the feed after recording where it happened.
    fn handle_throw(&mut self, throw: Throw, stop_depth: usize) -> RunResult<Option<Delivery>> {
        match throw {
            Throw::Value(value) => self.unwind(value, stop_depth),
            Throw::Suspend(_) => Err(self.internal_error("a suspension reached the throw handler")),
            terminal @ (Throw::Resource(_) | Throw::Abort(_)) => {
                while self.frames.len() > stop_depth {
                    self.record_frame();
                    let (owner, completion) = self.pop_frame();
                    self.discard_completion(completion);
                    if let Some(owner) = owner {
                        self.session.heap.dec_ref(owner);
                    }
                }
                Err(terminal)
            }
        }
    }

    /// The value a returning frame hands back, by how it was called (see
    /// [`Construct`]); runs before the frame is popped so a derived
    /// constructor's `this` slot can still be read.
    fn finish_return(&mut self, value: JsValue) -> RunResult<JsValue> {
        let frame = self.frames.last_mut().expect("returning from a frame");
        match mem::replace(&mut frame.construct, Construct::Call) {
            Construct::Call => Ok(value),
            Construct::Base(this) if !value.is_object() => {
                value.drop_with(&mut self.session.heap);
                Ok(this)
            }
            Construct::Base(this) => {
                this.drop_with(&mut self.session.heap);
                Ok(value)
            }
            Construct::Derived if value.is_object() => Ok(value),
            Construct::Derived => {
                let undefined = value == JsValue::Undefined;
                value.drop_with(&mut self.session.heap);
                if !undefined {
                    return Err(self.type_error("Derived constructors may only return object or undefined"));
                }
                let this = self.derived_this();
                if this == JsValue::Hole {
                    let name = self.session.interns.intern_str("this");
                    return Err(self.tdz_error(name));
                }
                Ok(this)
            }
        }
    }

    /// A derived constructor's `this`: the receiver slot's value, through its
    /// cell when arrows capture it.
    fn derived_this(&self) -> JsValue {
        let frame = self.frames.last().expect("frame");
        let Some(slot) = frame.function.this_slot else {
            return JsValue::Hole;
        };
        if frame.function.entry_cells.iter().any(|cell| cell.slot == slot) {
            self.cell_value(slot)
        } else {
            self.local(slot).clone_with_heap(&self.session.heap)
        }
    }

    /// Writes a derived constructor's `this` once `super()` has created it.
    fn set_derived_this(&mut self, this: JsValue) -> RunResult<()> {
        let function = Arc::clone(&self.frames.last().expect("frame").function);
        let Some(slot) = function.this_slot else {
            this.drop_with(&mut self.session.heap);
            return Err(self.internal_error("super() outside a constructor"));
        };
        let existing = self.derived_this();
        let already_called = existing != JsValue::Hole;
        existing.drop_with(&mut self.session.heap);
        if already_called {
            this.drop_with(&mut self.session.heap);
            return Err(self.throw_error(ErrorKind::ReferenceError, "Super constructor may only be called once"));
        }
        if function.entry_cells.iter().any(|cell| cell.slot == slot) {
            let JsValue::Ref(cell) = self.local(slot) else {
                return Err(self.internal_error("this slot without a cell"));
            };
            let cell = *cell;
            if let JsHeapData::Cell(contents) = self.session.heap.get_mut(cell) {
                let old = mem::replace(contents, this);
                old.drop_with(&mut self.session.heap);
            }
        } else {
            let old = mem::replace(self.local_mut(slot), this);
            old.drop_with(&mut self.session.heap);
        }
        Ok(())
    }

    /// Delivers a thrown value to the nearest handler above `stop_depth`, or
    /// unwinds those frames and propagates it. A frame whose continuation
    /// consumes a throw (an async frame, a reaction handler) ends the unwinding.
    fn unwind(&mut self, mut value: JsValue, stop_depth: usize) -> RunResult<Option<Delivery>> {
        while self.frames.len() > stop_depth {
            let frame = self.frames.last().expect("frame");
            if let Some(entry) = frame.function.code.handler_for(frame.op_start).copied() {
                let operands = frame.operands;
                let frame = self.frames.last_mut().expect("frame");
                frame.ip = entry.handler as usize;
                let depth = operands + usize::from(entry.stack_depth);
                self.clear_stack(depth);
                if let Some(old) = self.pending.replace(value) {
                    old.drop_with(&mut self.session.heap);
                }
                self.traceback.clear();
                return Ok(None);
            }
            self.record_frame();
            let (owner, completion) = self.pop_frame();
            let delivery = self.complete_frame(owner, completion, Settled::Rejected(value));
            if let Some(owner) = owner {
                self.session.heap.dec_ref(owner);
            }
            match delivery? {
                Delivery::Propagate(reason) => value = reason,
                other => return Ok(Some(other)),
            }
        }
        Err(Throw::Value(value))
    }

    /// Discards the top frame's stack region and what it owned, handing back
    /// its generator (for the caller to release once done with it) and its
    /// continuation.
    fn pop_frame(&mut self) -> (Option<HeapId>, Completion) {
        let frame = self.frames.pop().expect("frame");
        self.clear_stack(frame.base);
        frame.new_target.drop_with(&mut self.session.heap);
        if let Some(callee) = frame.callee {
            self.session.heap.dec_ref(callee);
        }
        match frame.construct {
            Construct::Base(this) => this.drop_with(&mut self.session.heap),
            Construct::Call | Construct::Derived => {}
        }
        (frame.generator, frame.completion)
    }

    /// Releases a continuation that will not run (a feed ending in a resource error).
    fn discard_completion(&mut self, completion: Completion) {
        match completion {
            Completion::Deliver | Completion::AsyncResumed | Completion::Discard => {}
            Completion::Async(inner) => self.discard_completion(*inner),
            Completion::Settle(target) => self.drop_target(target),
            Completion::Thenable { reject } => reject.drop_with(&mut self.session.heap),
            Completion::Finally { target, settled } => {
                self.drop_target(target);
                settled.into_value().drop_with(&mut self.session.heap);
            }
        }
    }

    /// Appends the top frame's position to the traceback being built.
    fn record_frame(&mut self) {
        let frame = self.frames.last().expect("frame");
        let function = &frame.function;
        let (start, end) = function
            .code
            .location(frame.op_start)
            .unwrap_or((function.span.start, function.span.end));
        let interns = &self.session.interns;
        let feed = function.span.feed as usize;
        let name = interns.atom(function.name);
        let frame_name = (!name.is_empty()).then(|| name.to_string_lossy());
        let script_name = interns.source_name(feed).unwrap_or(&self.session.script_name);
        let lines = interns.source_lines(feed).unwrap_or(SourceLines {
            source: "",
            starts: &[0],
        });
        let frame = stack_frame(script_name, lines, start, end, frame_name);
        self.traceback.push(frame);
    }

    /// Executes one instruction of the top frame.
    #[expect(clippy::too_many_lines, reason = "the dispatch loop is one match over every opcode")]
    fn step(&mut self) -> RunResult<Step> {
        // a limit error raised by the checkpoint points at this instruction
        let frame = self.frames.last_mut().expect("a frame is running");
        frame.op_start = frame.ip;
        self.ticks = self.ticks.wrapping_add(1);
        if self.ticks == CHECK_INTERVAL {
            self.ticks = 0;
            self.checkpoint()?;
        }
        let frame = self.frames.last_mut().expect("a frame is running");
        let code = &frame.function.code;
        let Some(op) = code.bytecode.get(frame.ip).copied().and_then(Opcode::decode) else {
            return Err(self.internal_error("invalid opcode"));
        };
        frame.ip += 1;
        match op {
            Opcode::Pop => {
                let value = self.pop();
                value.drop_with(&mut self.session.heap);
            }
            Opcode::Dup => {
                let value = self.peek(0).clone_with_heap(&self.session.heap);
                self.stack.push(value);
            }
            Opcode::Dup2 => {
                let b = self.peek(0).clone_with_heap(&self.session.heap);
                let a = self.peek(1).clone_with_heap(&self.session.heap);
                self.stack.push(a);
                self.stack.push(b);
            }
            Opcode::Swap => {
                let len = self.stack.len();
                self.stack.swap(len - 1, len - 2);
            }
            Opcode::Rot3 => {
                let len = self.stack.len();
                self.stack[len - 3..].rotate_right(1);
            }
            Opcode::Rot4 => {
                let len = self.stack.len();
                self.stack[len - 4..].rotate_right(1);
            }
            Opcode::LoadConst => {
                let index = self.operand_u16();
                let value = self.code().constants[usize::from(index)].to_value();
                self.stack.push(value);
            }
            Opcode::LoadUndefined => self.stack.push(JsValue::Undefined),
            Opcode::LoadNull => self.stack.push(JsValue::Null),
            Opcode::LoadTrue => self.stack.push(JsValue::Bool(true)),
            Opcode::LoadFalse => self.stack.push(JsValue::Bool(false)),
            Opcode::LoadInt => {
                let value = self.operand_i8();
                self.stack.push(JsValue::Number(f64::from(value)));
            }
            Opcode::LoadHole => self.stack.push(JsValue::Hole),
            Opcode::LoadLocal => {
                let slot = self.operand_u16();
                let value = self.local(slot).clone_with_heap(&self.session.heap);
                self.stack.push(value);
            }
            Opcode::LoadLocalChecked => {
                let slot = self.operand_u16();
                let name = self.operand_atom();
                let value = self.local(slot).clone_with_heap(&self.session.heap);
                if value == JsValue::Hole {
                    return Err(self.tdz_error(name));
                }
                self.stack.push(value);
            }
            Opcode::StoreLocal => {
                let slot = self.operand_u16();
                let value = self.pop();
                let old = mem::replace(self.local_mut(slot), value);
                old.drop_with(&mut self.session.heap);
            }
            Opcode::BuildCell => {
                let slot = self.operand_u16();
                let cell = self.session.heap.allocate(JsHeapData::Cell(JsValue::Hole));
                let old = mem::replace(self.local_mut(slot), JsValue::Ref(cell));
                old.drop_with(&mut self.session.heap);
            }
            Opcode::LoadCell => {
                let slot = self.operand_u16();
                let value = self.cell_value(slot);
                self.stack.push(value);
            }
            Opcode::LoadCellChecked => {
                let slot = self.operand_u16();
                let name = self.operand_atom();
                let value = self.cell_value(slot);
                if value == JsValue::Hole {
                    return Err(self.tdz_error(name));
                }
                self.stack.push(value);
            }
            Opcode::StoreCell => {
                let slot = self.operand_u16();
                let value = self.pop();
                let JsValue::Ref(cell) = self.local(slot) else {
                    return Err(self.internal_error("StoreCell on a slot without a cell"));
                };
                let cell = *cell;
                let JsHeapData::Cell(contents) = self.session.heap.get_mut(cell) else {
                    return Err(self.internal_error("StoreCell on a non-cell"));
                };
                let old = mem::replace(contents, value);
                old.drop_with(&mut self.session.heap);
            }
            Opcode::CopyCell => {
                let slot = self.operand_u16();
                let value = self.cell_value(slot);
                let cell = self.session.heap.allocate(JsHeapData::Cell(value));
                let old = mem::replace(self.local_mut(slot), JsValue::Ref(cell));
                old.drop_with(&mut self.session.heap);
            }
            Opcode::ThrowConstAssign => {
                let _ = self.operand_u16();
                return Err(self.type_error("Assignment to constant variable."));
            }
            Opcode::LoadGlobal => {
                let name = self.operand_atom();
                let global = self.session.realm.global;
                let Some(value) = self.get_own_or_inherited(global, PropertyKey::Atom(name))? else {
                    return self.name_lookup(name, false);
                };
                self.stack.push(value);
            }
            Opcode::LoadGlobalTypeof => {
                let name = self.operand_atom();
                let global = self.session.realm.global;
                let Some(value) = self.get_own_or_inherited(global, PropertyKey::Atom(name))? else {
                    return self.name_lookup(name, true);
                };
                self.stack.push(value);
            }
            Opcode::LoadGlobalCallable => {
                let name = self.operand_atom();
                let global = self.session.realm.global;
                let value = match self.get_own_or_inherited(global, PropertyKey::Atom(name))? {
                    Some(value) => value,
                    None => self.external_function(name),
                };
                self.stack.push(value);
            }
            Opcode::LoadIntrinsic => {
                let id = Intrinsic::from_operand(self.operand_u8()).id(&self.session.realm);
                self.session.heap.inc_ref(id);
                self.stack.push(JsValue::Ref(id));
            }
            Opcode::LoadGlobalOrUndefined => {
                let name = self.operand_atom();
                let global = self.session.realm.global;
                let value = self
                    .get_own_or_inherited(global, PropertyKey::Atom(name))?
                    .unwrap_or(JsValue::Undefined);
                self.stack.push(value);
            }
            Opcode::StoreGlobal => {
                let name = self.operand_atom();
                let value = self.pop();
                let global = self.session.realm.global;
                if !self.has_property(global, PropertyKey::Atom(name)) {
                    value.drop_with(&mut self.session.heap);
                    return Err(self.reference_error(name));
                }
                self.set(&JsValue::Ref(global), PropertyKey::Atom(name), value)?;
            }
            Opcode::DefineGlobal => {
                let name = self.operand_atom();
                let value = self.pop();
                let global = self.session.realm.global;
                self.set(&JsValue::Ref(global), PropertyKey::Atom(name), value)?;
            }
            Opcode::LoadScript => {
                let index = usize::from(self.operand_u16());
                let name = self.operand_atom();
                let value = self.session.script.values[index].clone_with_heap(&self.session.heap);
                if value == JsValue::Hole {
                    return Err(self.tdz_error(name));
                }
                self.stack.push(value);
            }
            Opcode::StoreScript => {
                let index = usize::from(self.operand_u16());
                let value = self.pop();
                let old = mem::replace(&mut self.session.script.values[index], value);
                old.drop_with(&mut self.session.heap);
            }
            Opcode::Add
            | Opcode::Sub
            | Opcode::Mul
            | Opcode::Div
            | Opcode::Mod
            | Opcode::Exp
            | Opcode::BitAnd
            | Opcode::BitOr
            | Opcode::BitXor
            | Opcode::Shl
            | Opcode::Shr
            | Opcode::UShr => {
                let rhs = self.pop();
                let lhs = self.pop();
                let result = match (&lhs, &rhs) {
                    (JsValue::Number(x), JsValue::Number(y)) => JsValue::Number(ops::arithmetic(op, *x, *y)),
                    _ => self.binary(op, lhs, rhs)?,
                };
                self.stack.push(result);
            }
            Opcode::Eq | Opcode::Ne => {
                let rhs = self.pop();
                let lhs = self.pop();
                let equal = self.loose_equals(&lhs, &rhs)?;
                lhs.drop_with(&mut self.session.heap);
                rhs.drop_with(&mut self.session.heap);
                self.stack.push(JsValue::Bool(equal == (op == Opcode::Eq)));
            }
            Opcode::StrictEq | Opcode::StrictNe => {
                let rhs = self.pop();
                let lhs = self.pop();
                let equal = self.strict_equals(&lhs, &rhs);
                lhs.drop_with(&mut self.session.heap);
                rhs.drop_with(&mut self.session.heap);
                self.stack.push(JsValue::Bool(equal == (op == Opcode::StrictEq)));
            }
            Opcode::Lt | Opcode::Le | Opcode::Gt | Opcode::Ge => {
                let rhs = self.pop();
                let lhs = self.pop();
                let result = match (&lhs, &rhs) {
                    (JsValue::Number(x), JsValue::Number(y)) => ops::compare_numbers(op, *x, *y),
                    _ => self.compare(op, lhs, rhs)?,
                };
                self.stack.push(JsValue::Bool(result));
            }
            Opcode::InstanceOf => {
                let rhs = self.pop();
                let lhs = self.pop();
                let result = self.instance_of(&lhs, &rhs);
                lhs.drop_with(&mut self.session.heap);
                rhs.drop_with(&mut self.session.heap);
                self.stack.push(JsValue::Bool(result?));
            }
            Opcode::In => {
                let rhs = self.pop();
                let lhs = self.pop();
                if let Some(symbol) = self.private_symbol(&lhs) {
                    let found = self.private_has(&rhs, symbol);
                    rhs.drop_with(&mut self.session.heap);
                    self.stack.push(JsValue::Bool(found?));
                    return Ok(Step::Continue);
                }
                let JsValue::Ref(object) = rhs else {
                    let key_shown = self.display_key_value(&lhs);
                    lhs.drop_with(&mut self.session.heap);
                    let shown = self.coerce_string(&rhs).map(|s| s.to_string_lossy());
                    rhs.drop_with(&mut self.session.heap);
                    let (key_shown, shown) = (key_shown?, shown?);
                    return Err(self.type_error(&format!(
                        "Cannot use 'in' operator to search for '{key_shown}' in {shown}"
                    )));
                };
                let key = self.coerce_key(lhs);
                let found = key.and_then(|key| self.has_property_checked(object, key));
                rhs.drop_with(&mut self.session.heap);
                self.stack.push(JsValue::Bool(found?));
            }
            Opcode::Neg => {
                let value = self.pop();
                let number = self.coerce_number_owned(value)?;
                self.stack.push(JsValue::Number(-number));
            }
            Opcode::Plus => {
                let value = self.pop();
                let number = self.coerce_number_owned(value)?;
                self.stack.push(JsValue::Number(number));
            }
            Opcode::Not => {
                let value = self.pop();
                let truthy = self.to_boolean(&value);
                value.drop_with(&mut self.session.heap);
                self.stack.push(JsValue::Bool(!truthy));
            }
            Opcode::BitNot => {
                let value = self.pop();
                let number = self.coerce_number_owned(value)?;
                self.stack.push(JsValue::Number(f64::from(!number::to_int32(number))));
            }
            Opcode::TypeOf => {
                let value = self.pop();
                let name = self.type_of(&value);
                value.drop_with(&mut self.session.heap);
                self.stack.push(JsValue::Atom(self.session.interns.intern_str(name)));
            }
            Opcode::IncDec => {
                let delta = self.operand_i8();
                let value = self.pop();
                let number = self.coerce_number_owned(value)?;
                self.stack.push(JsValue::Number(number + f64::from(delta)));
            }
            Opcode::Jump => {
                let offset = self.operand_i16();
                self.jump(offset);
            }
            Opcode::JumpIfFalse | Opcode::JumpIfTrue => {
                let offset = self.operand_i16();
                let value = self.pop();
                let truthy = self.to_boolean(&value);
                value.drop_with(&mut self.session.heap);
                if truthy == (op == Opcode::JumpIfTrue) {
                    self.jump(offset);
                }
            }
            Opcode::JumpIfTrueKeep | Opcode::JumpIfFalseKeep => {
                let offset = self.operand_i16();
                let truthy = self.to_boolean(self.peek(0));
                if truthy == (op == Opcode::JumpIfTrueKeep) {
                    self.jump(offset);
                } else {
                    let value = self.pop();
                    value.drop_with(&mut self.session.heap);
                }
            }
            Opcode::JumpIfNotNullishKeep => {
                let offset = self.operand_i16();
                if self.peek(0).is_nullish() {
                    let value = self.pop();
                    value.drop_with(&mut self.session.heap);
                } else {
                    self.jump(offset);
                }
            }
            Opcode::JumpIfNullishKeep => {
                let offset = self.operand_i16();
                if self.peek(0).is_nullish() {
                    self.jump(offset);
                }
            }
            Opcode::JumpIfUndefinedKeep => {
                let offset = self.operand_i16();
                if *self.peek(0) == JsValue::Undefined {
                    self.jump(offset);
                } else {
                    let value = self.pop();
                    value.drop_with(&mut self.session.heap);
                }
            }
            Opcode::GetProp => {
                let name = self.operand_atom();
                let object = self.pop();
                let value = self.get(&object, PropertyKey::Atom(name));
                object.drop_with(&mut self.session.heap);
                self.stack.push(value?);
            }
            Opcode::GetPropKeep => {
                let name = self.operand_atom();
                let object = self.peek(0).clone_with_heap(&self.session.heap);
                let value = self.get(&object, PropertyKey::Atom(name));
                object.drop_with(&mut self.session.heap);
                self.stack.push(value?);
            }
            Opcode::SetProp => {
                let name = self.operand_atom();
                let value = self.pop();
                let object = self.pop();
                let result = value.clone_with_heap(&self.session.heap);
                let outcome = self.set(&object, PropertyKey::Atom(name), value);
                object.drop_with(&mut self.session.heap);
                self.stack.push(result);
                outcome?;
            }
            Opcode::GetElem => {
                let key = self.pop();
                let object = self.pop();
                let value = match self.private_symbol(&key) {
                    Some(symbol) => self.private_get(&object, symbol),
                    None => self.coerce_key_for(&object, key).and_then(|key| self.get(&object, key)),
                };
                object.drop_with(&mut self.session.heap);
                self.stack.push(value?);
            }
            Opcode::GetElemKeep => {
                let key = self.peek(0).clone_with_heap(&self.session.heap);
                let object = self.peek(1).clone_with_heap(&self.session.heap);
                let value = match self.private_symbol(&key) {
                    Some(symbol) => self.private_get(&object, symbol),
                    None => self.coerce_key_for(&object, key).and_then(|key| self.get(&object, key)),
                };
                object.drop_with(&mut self.session.heap);
                self.stack.push(value?);
            }
            Opcode::SetElem => {
                let value = self.pop();
                let key = self.pop();
                let object = self.pop();
                let result = value.clone_with_heap(&self.session.heap);
                let outcome = match self.private_symbol(&key) {
                    Some(symbol) => self.private_set(&object, symbol, value),
                    None => match self.coerce_key_for(&object, key) {
                        Ok(key) => self.set(&object, key, value),
                        Err(err) => {
                            value.drop_with(&mut self.session.heap);
                            Err(err)
                        }
                    },
                };
                object.drop_with(&mut self.session.heap);
                self.stack.push(result);
                outcome?;
            }
            Opcode::PrivateName => {
                let name = self.operand_atom();
                let description = self.session.interns.atom(name).clone();
                let symbol = self.session.interns.new_private_symbol(description);
                self.stack.push(JsValue::Symbol(symbol));
            }
            Opcode::DeleteProp => {
                let name = self.operand_atom();
                let object = self.pop();
                let deleted = self.delete(&object, PropertyKey::Atom(name));
                object.drop_with(&mut self.session.heap);
                self.stack.push(JsValue::Bool(deleted?));
            }
            Opcode::DeleteElem => {
                let key = self.pop();
                let object = self.pop();
                let deleted = self
                    .coerce_key_for(&object, key)
                    .and_then(|key| self.delete(&object, key));
                object.drop_with(&mut self.session.heap);
                self.stack.push(JsValue::Bool(deleted?));
            }
            Opcode::DefineOwn => {
                let name = self.operand_atom();
                let value = self.pop();
                let JsValue::Ref(object) = self.peek(0) else {
                    return Err(self.internal_error("DefineOwn on a non-object"));
                };
                let object = *object;
                self.define_data(object, PropertyKey::Atom(name), value);
            }
            Opcode::DefineOwnElem => {
                let value = self.pop();
                let key = self.pop();
                let JsValue::Ref(object) = self.peek(0) else {
                    return Err(self.internal_error("DefineOwnElem on a non-object"));
                };
                let object = *object;
                if let Some(symbol) = self.private_symbol(&key) {
                    self.private_define(object, symbol, value, false)?;
                    return Ok(Step::Continue);
                }
                let key = match self.coerce_key(key) {
                    Ok(key) => key,
                    Err(err) => {
                        value.drop_with(&mut self.session.heap);
                        return Err(err);
                    }
                };
                self.define_data(object, key, value);
            }
            Opcode::DefineAccessor => {
                let flags = self.operand_u8();
                let function = self.pop();
                let key = self.pop();
                let JsValue::Ref(object) = self.peek(0) else {
                    return Err(self.internal_error("DefineAccessor on a non-object"));
                };
                let object = *object;
                let key = match self.coerce_key(key) {
                    Ok(key) => key,
                    Err(err) => {
                        function.drop_with(&mut self.session.heap);
                        return Err(err);
                    }
                };
                self.define_accessor(object, key, function, flags & 1 != 0, flags & 2 == 0);
            }
            Opcode::DefineMethod => {
                let name = self.operand_atom();
                let function = self.pop();
                let JsValue::Ref(object) = self.peek(0) else {
                    return Err(self.internal_error("DefineMethod on a non-object"));
                };
                let object = *object;
                self.define_with_flags(object, PropertyKey::Atom(name), function, PropFlags::HIDDEN);
            }
            Opcode::DefineMethodElem => {
                let function = self.pop();
                let key = self.pop();
                let JsValue::Ref(object) = self.peek(0) else {
                    return Err(self.internal_error("DefineMethodElem on a non-object"));
                };
                let object = *object;
                if let Some(symbol) = self.private_symbol(&key) {
                    self.private_define(object, symbol, function, true)?;
                    return Ok(Step::Continue);
                }
                let key = match self.coerce_key(key) {
                    Ok(key) => key,
                    Err(err) => {
                        function.drop_with(&mut self.session.heap);
                        return Err(err);
                    }
                };
                self.define_with_flags(object, key, function, PropFlags::HIDDEN);
            }
            Opcode::SetFieldInitializer => {
                let initializer = self.pop();
                let JsValue::Ref(class) = self.peek(0) else {
                    return Err(self.internal_error("SetFieldInitializer on a non-class"));
                };
                let class = *class;
                self.set_field_initializer(class, initializer)?;
            }
            Opcode::LoadSuperBase => {
                let base = self.super_base()?;
                self.stack.push(base);
            }
            Opcode::SuperProp => {
                let flags = self.operand_u8();
                self.super_prop(flags)?;
            }
            Opcode::CopyDataProperties => {
                let source = self.pop();
                let JsValue::Ref(object) = self.peek(0) else {
                    return Err(self.internal_error("CopyDataProperties on a non-object"));
                };
                let object = *object;
                let outcome = self.copy_data_properties(object, &source);
                source.drop_with(&mut self.session.heap);
                outcome?;
            }
            Opcode::SetPrototype => {
                let proto = self.pop();
                let JsValue::Ref(object) = self.peek(0) else {
                    return Err(self.internal_error("SetPrototype on a non-object"));
                };
                let object = *object;
                match proto {
                    JsValue::Ref(proto) => self.set_prototype(object, Some(proto)),
                    JsValue::Null => self.set_prototype(object, None),
                    // any other value is ignored, as in a literal
                    other => other.drop_with(&mut self.session.heap),
                }
            }
            Opcode::NewObject => {
                let object = self.new_object();
                self.stack.push(object);
            }
            Opcode::NewArray => {
                let count = usize::from(self.operand_u16());
                let start = self.stack.len() - count;
                let items: Vec<JsValue> = self.stack.drain(start..).collect();
                let array = self.new_array(items)?;
                self.stack.push(array);
            }
            Opcode::ArrayPush => {
                let value = self.pop();
                let JsValue::Ref(array) = self.peek(0) else {
                    return Err(self.internal_error("ArrayPush on a non-array"));
                };
                let array = *array;
                self.array_push(array, value)?;
            }
            Opcode::ArrayPushHole => {
                let JsValue::Ref(array) = self.peek(0) else {
                    return Err(self.internal_error("ArrayPushHole on a non-array"));
                };
                let array = *array;
                self.array_push(array, JsValue::Hole)?;
            }
            Opcode::ArraySpread => {
                let iterable = self.pop();
                let JsValue::Ref(array) = self.peek(0) else {
                    return Err(self.internal_error("ArraySpread on a non-array"));
                };
                let array = *array;
                let items = self.iterate_to_vec(iterable)?;
                for item in items {
                    self.array_push(array, item)?;
                }
            }
            Opcode::MakeClosure => {
                let id = self.operand_function();
                let closure = self.make_closure(id, None)?;
                self.stack.push(closure);
            }
            Opcode::MakeMethod => {
                let id = self.operand_function();
                let JsValue::Ref(home) = self.peek(0) else {
                    return Err(self.internal_error("MakeMethod without a home object"));
                };
                let home = *home;
                let closure = self.make_closure(id, Some(home))?;
                self.stack.push(closure);
            }
            Opcode::LoadThis => {
                let slot = self.operand_u16();
                let value = self.local(slot).clone_with_heap(&self.session.heap);
                self.stack.push(value);
            }
            Opcode::TemplateConcat => {
                let count = usize::from(self.operand_u8());
                let start = self.stack.len() - count;
                let parts: Vec<JsValue> = self.stack.drain(start..).collect();
                let result = self.concat_strings(parts)?;
                self.stack.push(result);
            }
            Opcode::MakeClass => {
                let constructor = self.pop();
                let parent = self.pop();
                let class = self.make_class(constructor, parent)?;
                self.stack.push(class);
            }
            Opcode::MakeRegExp => {
                let pattern = self.operand_atom();
                let flags = self.operand_atom();
                let source = self.session.interns.atom(pattern).clone();
                let flags = self.session.interns.atom(flags).clone();
                let regexp = regexp::create(self, source, &flags)?;
                self.stack.push(regexp);
            }
            Opcode::JsxElement => {
                let count = usize::from(self.operand_u8());
                let start = self.stack.len() - count - 2;
                let args: Vec<JsValue> = self.stack.drain(start..).collect();
                return self.jsx_element(args);
            }
            Opcode::Call => {
                let count = usize::from(self.operand_u8());
                if self.call_closure_in_place(count) {
                    return Ok(Step::Continue);
                }
                let start = self.stack.len() - count;
                let args: Vec<JsValue> = self.stack.drain(start..).collect();
                let this = self.pop();
                let callee = self.pop();
                return self.call_from_bytecode(callee, this, args);
            }
            Opcode::CallSpread => {
                let array = self.pop();
                let this = self.pop();
                let callee = self.pop();
                let args = self.array_to_vec(array)?;
                return self.call_from_bytecode(callee, this, args);
            }
            Opcode::New => {
                let count = usize::from(self.operand_u8());
                let start = self.stack.len() - count;
                let args: Vec<JsValue> = self.stack.drain(start..).collect();
                let callee = self.pop();
                return self.construct_from_bytecode(callee, args);
            }
            Opcode::NewSpread => {
                let array = self.pop();
                let callee = self.pop();
                let args = self.array_to_vec(array)?;
                return self.construct_from_bytecode(callee, args);
            }
            Opcode::Return => {
                let value = self.pop();
                return Ok(Step::Return(value));
            }
            Opcode::InitialYield => return Ok(Step::InitialYield),
            Opcode::Yield => {
                let kind = match self.operand_u8() {
                    0 => YieldKind::Wrap,
                    1 => YieldKind::Raw,
                    _ => YieldKind::Await,
                };
                let value = self.pop();
                return Ok(Step::Yield { value, kind });
            }
            Opcode::ResumeGenerator => {
                let offset = self.operand_i16();
                let mode = self.pop();
                match ResumeMode::from_value(&mode) {
                    Some(ResumeMode::Next) => self.jump(offset),
                    Some(ResumeMode::Return) => {}
                    Some(ResumeMode::Throw) => {
                        let value = self.pop();
                        return Err(Throw::Value(value));
                    }
                    None => return Err(self.internal_error("bad resume mode")),
                }
            }
            Opcode::ImportModule => {
                let index = self.operand_u16();
                let Constant::Atom(specifier) = self.code().constants[usize::from(index)] else {
                    return Err(self.internal_error("ImportModule without a specifier"));
                };
                return self.import_module(specifier);
            }
            Opcode::ImportGet => {
                let name = self.operand_atom();
                self.import_get(name)?;
            }
            Opcode::ImportCheck => {
                let name = self.operand_atom();
                let index = self.operand_u16();
                let Constant::Atom(specifier) = self.code().constants[usize::from(index)] else {
                    return Err(self.internal_error("ImportCheck without a specifier"));
                };
                self.import_check(name, specifier)?;
            }
            Opcode::ExportCell => {
                let slot = self.operand_u16();
                let name = self.operand_atom();
                self.export_slot(slot, name)?;
            }
            Opcode::ExportValue => {
                let name = self.operand_atom();
                self.export_value(name)?;
            }
            Opcode::ExportFrom => {
                let name = self.operand_atom();
                let exported = self.operand_atom();
                self.export_from(name, exported)?;
            }
            Opcode::ExportStar => self.export_star()?,
            Opcode::ImportDynamic => return self.import_dynamic(),
            Opcode::DelegateStep => {
                let offset = self.operand_i16();
                if self.delegate_step()? {
                    self.jump(offset);
                }
            }
            Opcode::ReturnUndefined => return Ok(Step::Return(JsValue::Undefined)),
            Opcode::SuperCall => {
                let count = usize::from(self.operand_u8());
                let start = self.stack.len() - count;
                let args: Vec<JsValue> = self.stack.drain(start..).collect();
                let this = self.super_call(args)?;
                self.stack.push(this);
            }
            Opcode::SuperCallSpread => {
                let array = self.pop();
                let args = self.array_to_vec(array)?;
                let this = self.super_call(args)?;
                self.stack.push(this);
            }
            Opcode::Throw => {
                let value = self.pop();
                return Err(Throw::Value(value));
            }
            Opcode::ThrowError => {
                let kind = self.operand_u8();
                let message = self.operand_atom();
                let kind = ErrorKind::from_u8(kind).unwrap_or(ErrorKind::Error);
                let message = self.session.interns.atom(message).to_string_lossy();
                return Err(self.throw_error(kind, &message));
            }
            Opcode::PushException => {
                let value = self.pending.take().unwrap_or(JsValue::Undefined);
                self.stack.push(value);
            }
            Opcode::Rethrow => return Err(self.internal_error("Rethrow is not emitted")),
            Opcode::GetIterator => {
                let name = self.operand_atom();
                let iterable = self.pop();
                let iterator = self.get_iterator_named(iterable, name)?;
                self.stack.push(iterator);
            }
            Opcode::IteratorStep => {
                let value = self.iterator_step()?;
                self.stack.push(value);
            }
            Opcode::IteratorRest => {
                let rest = self.iterator_rest()?;
                self.stack.push(rest);
            }
            Opcode::IteratorNext => {
                let offset = self.operand_i16();
                let iterator = self.peek(0).clone_with_heap(&self.session.heap);
                let next = self.iterator_next(&iterator);
                iterator.drop_with(&mut self.session.heap);
                if let Some(value) = next? {
                    self.stack.push(value);
                } else {
                    let iterator = self.pop();
                    iterator.drop_with(&mut self.session.heap);
                    self.jump(offset);
                }
            }
            Opcode::IteratorClose => {
                let iterator = self.pop();
                let outcome = self.iterator_close(&iterator);
                iterator.drop_with(&mut self.session.heap);
                outcome?;
            }
            Opcode::ForInStart => {
                let object = self.pop();
                let iterator = self.for_in_iterator(object)?;
                self.stack.push(iterator);
            }
            Opcode::ToString => {
                let value = self.pop();
                let string = self.coerce_string_value(value)?;
                self.stack.push(string);
            }
            Opcode::ToPropertyKey => {
                let value = self.pop();
                let key = self.coerce_key(value)?;
                let value = self.key_to_value(key);
                self.stack.push(value);
            }
            Opcode::Nop => {}
            Opcode::CreateArguments => {
                let _ = self.operand_u16();
                return Err(self.internal_error("CreateArguments is not emitted"));
            }
            Opcode::RequireObjectCoercible => {
                let first = self.operand_atom();
                if self.peek(0).is_nullish() {
                    let what = if *self.peek(0) == JsValue::Null {
                        "null"
                    } else {
                        "undefined"
                    };
                    let message = if first == StaticAtom::Empty.id() {
                        format!("Cannot destructure '{what}' as it is {what}.")
                    } else {
                        let name = self.session.interns.atom(first).to_string_lossy();
                        format!("Cannot destructure property '{name}' of '{what}' as it is {what}.")
                    };
                    return Err(self.type_error(&message));
                }
            }
        }
        Ok(Step::Continue)
    }

    /// The per-interval resource checkpoint: time and memory limits, then a
    /// cycle collection when the heap asks for one.
    fn checkpoint(&mut self) -> RunResult<()> {
        // cyclic garbage (every function's prototype cycle) can hold the memory a
        // limit check would fail on, so collect it first once usage nears the limit
        if let Some(limit) = self.tracker().max_memory()
            && self.session.heap.allocations_since_gc() >= PRESSURE_GC_ALLOCATIONS
            && self.tracker().check_allocation(limit / 4).is_err()
        {
            self.session.heap.collect_cycles();
        }
        self.tracker().check_memory_time()?;
        // a promise reaction or timer queued past this point may double the queue
        self.tracker()
            .check_growth(self.jobs.len(), self.jobs.capacity(), size_of::<Job>())?;
        if self.print.wants_poll() {
            self.print.poll_flush().map_err(|exc| Self::print_failure(&exc))?;
        }
        if self.session.heap.should_gc() {
            self.session.heap.collect_cycles();
        }
        Ok(())
    }

    /// A host-side print failure (a collector over its cap) ends the feed
    /// like a resource error.
    pub(crate) fn print_failure(exc: &MontyException) -> Throw {
        Throw::Resource(ResourceError::Memory {
            limit: 0,
            used: exc.message().map_or(0, str::len),
        })
    }

    /// Preflights, then reserves, room for `additional` more code units in a
    /// string being built, so an amplifying builtin fails with `MemoryError` or
    /// `RangeError: Invalid string length` before it allocates.
    pub(crate) fn reserve_units(&mut self, units: &mut Vec<u16>, additional: usize) -> RunResult<()> {
        let len = units.len().saturating_add(additional);
        self.check_string_length(len)?;
        if len > units.capacity() {
            let capacity = len.max(units.capacity().saturating_mul(2));
            self.tracker().check_pending_allocation(capacity.saturating_mul(2))?;
            units.reserve(additional);
        }
        Ok(())
    }

    // === Operands and stack ===

    #[inline]
    fn code(&self) -> &Code {
        &self.frames.last().expect("frame").function.code
    }

    #[inline]
    fn operand_u8(&mut self) -> u8 {
        let frame = self.frames.last_mut().expect("frame");
        let byte = frame.function.code.bytecode[frame.ip];
        frame.ip += 1;
        byte
    }

    #[inline]
    fn operand_i8(&mut self) -> i8 {
        i8::from_le_bytes([self.operand_u8()])
    }

    #[inline]
    fn operand_u16(&mut self) -> u16 {
        let frame = self.frames.last_mut().expect("frame");
        let bytes = &frame.function.code.bytecode[frame.ip..frame.ip + 2];
        frame.ip += 2;
        u16::from_le_bytes([bytes[0], bytes[1]])
    }

    /// Reads an atom operand: an index into the running code's atom table.
    fn operand_atom(&mut self) -> AtomId {
        let index = usize::from(self.operand_u16());
        self.frames.last().expect("frame").function.code.atoms[index]
    }

    /// Reads a function operand: an index into the running code's function table.
    fn operand_function(&mut self) -> FunctionId {
        let index = usize::from(self.operand_u16());
        self.frames.last().expect("frame").function.code.functions[index]
    }

    #[inline]
    fn operand_i16(&mut self) -> i16 {
        let frame = self.frames.last_mut().expect("frame");
        let bytes = &frame.function.code.bytecode[frame.ip..frame.ip + 2];
        frame.ip += 2;
        i16::from_le_bytes([bytes[0], bytes[1]])
    }

    #[inline]
    fn jump(&mut self, offset: i16) {
        let frame = self.frames.last_mut().expect("frame");
        frame.ip = frame.ip.wrapping_add_signed(isize::from(offset));
    }

    #[inline]
    pub(crate) fn pop(&mut self) -> JsValue {
        self.stack.pop().expect("operand stack underflow")
    }

    #[inline]
    fn peek(&self, depth: usize) -> &JsValue {
        &self.stack[self.stack.len() - 1 - depth]
    }

    #[inline]
    fn local(&self, slot: u16) -> &JsValue {
        let base = self.frames.last().expect("frame").base;
        &self.stack[base + usize::from(slot)]
    }

    #[inline]
    fn local_mut(&mut self, slot: u16) -> &mut JsValue {
        let base = self.frames.last().expect("frame").base;
        &mut self.stack[base + usize::from(slot)]
    }

    /// The contents of the cell in `slot`.
    fn cell_value(&self, slot: u16) -> JsValue {
        match self.local(slot) {
            JsValue::Ref(cell) => match self.session.heap.get(*cell) {
                JsHeapData::Cell(value) => value.clone_with_heap(&self.session.heap),
                _ => JsValue::Undefined,
            },
            _ => JsValue::Undefined,
        }
    }

    /// Drops every stack value from `len` up.
    fn clear_stack(&mut self, len: usize) {
        while self.stack.len() > len {
            let value = self.stack.pop().expect("stack");
            value.drop_with(&mut self.session.heap);
        }
    }

    // === Errors ===

    /// Allocates a builtin error and wraps it as a throw.
    pub fn throw_error(&mut self, kind: ErrorKind, message: &str) -> Throw {
        let error = self.new_error(kind, message);
        Throw::Value(error)
    }

    pub fn type_error(&mut self, message: &str) -> Throw {
        self.throw_error(ErrorKind::TypeError, message)
    }

    pub fn range_error(&mut self, message: &str) -> Throw {
        self.throw_error(ErrorKind::RangeError, message)
    }

    pub fn syntax_error(&mut self, message: &str) -> Throw {
        self.throw_error(ErrorKind::SyntaxError, message)
    }

    pub(super) fn reference_error(&mut self, name: AtomId) -> Throw {
        let name = self.session.interns.atom(name).to_string_lossy();
        self.throw_error(ErrorKind::ReferenceError, &format!("{name} is not defined"))
    }

    fn tdz_error(&mut self, name: AtomId) -> Throw {
        let name = self.session.interns.atom(name).to_string_lossy();
        let message = if name == "this" {
            "Must call super constructor in derived class before accessing 'this' or returning from derived constructor"
                .to_owned()
        } else {
            format!("Cannot access '{name}' before initialization")
        };
        self.throw_error(ErrorKind::ReferenceError, &message)
    }

    /// A VM invariant failed: surfaces as a generic `Error` so the feed ends
    /// with a message rather than a panic.
    pub fn internal_error(&mut self, message: &str) -> Throw {
        self.throw_error(ErrorKind::Error, &format!("internal error: {message}"))
    }

    /// A collection key's `SameValueZero` identity.
    pub fn map_key(&self, value: &JsValue) -> MapKey {
        match value {
            JsValue::Undefined | JsValue::Hole => MapKey::Undefined,
            JsValue::Null => MapKey::Null,
            JsValue::Bool(b) => MapKey::Bool(*b),
            JsValue::Number(n) => {
                let canonical = if n.is_nan() {
                    f64::NAN
                } else if *n == 0.0 {
                    0.0
                } else {
                    *n
                };
                MapKey::Number(canonical.to_bits())
            }
            JsValue::Atom(_) | JsValue::Str(_) => MapKey::String(self.string_of(value).expect("string")),
            JsValue::Symbol(symbol) => MapKey::Symbol(*symbol),
            JsValue::BigInt(id) | JsValue::Ref(id) => MapKey::Ref(*id),
        }
    }

    /// Interns `text` as an atom value.
    pub fn atom_value(&mut self, text: &str) -> JsValue {
        JsValue::Atom(self.session.interns.intern_str(text))
    }

    /// The text of a string value, or `None` for anything else.
    pub fn string_of(&self, value: &JsValue) -> Option<JsString> {
        match value {
            JsValue::Atom(atom) => Some(self.session.interns.atom(*atom).clone()),
            JsValue::Str(id) => match self.session.heap.get(*id) {
                JsHeapData::String(string) => Some(string.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Allocates a string value, charging the tracker for its storage.
    pub fn alloc_string(&mut self, string: JsString) -> RunResult<JsValue> {
        self.tracker().check_allocation(string.len() * 2 + 32)?;
        Ok(JsValue::Str(self.session.heap.allocate(JsHeapData::String(string))))
    }

    /// Reads a heap object; `None` when the id holds something else.
    pub fn object(&self, id: HeapId) -> Option<&JsObject> {
        match self.session.heap.get(id) {
            JsHeapData::Object(object) => Some(object),
            _ => None,
        }
    }

    pub fn object_mut(&mut self, id: HeapId) -> Option<&mut JsObject> {
        match self.session.heap.get_mut(id) {
            JsHeapData::Object(object) => Some(object),
            _ => None,
        }
    }
}

/// What one instruction did to control flow.
enum Step {
    Continue,
    /// The frame returned this value.
    Return(JsValue),
    /// A generator's prologue finished: park the frame and return the new generator object.
    InitialYield,
    /// The frame suspended with `value`.
    Yield {
        value: JsValue,
        kind: YieldKind,
    },
    /// The feed must ask the host before continuing.
    Suspend(HostRequest),
}

/// What a `Yield` instruction's operand asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum YieldKind {
    /// Wrap the value in an iterator result.
    Wrap,
    /// Hand the value over as the iterator result itself (`yield*`).
    Raw,
    /// `await`: resume when the value settles.
    Await,
}

/// What a frame leaving the stack hands to the frame below it.
pub(crate) enum Delivery {
    /// The frame's result: pushed for a caller, or returned at the stop depth.
    Value(JsValue),
    /// A generator frame yielded this at the stop depth.
    Yielded(JsValue),
    /// The frame's continuation consumed its result: nothing to deliver.
    Nothing,
    /// A throw the frame did not consume: unwinding continues with this reason.
    Propagate(JsValue),
}

/// How a nested run ended: the frame at the stop depth returned, or it was a
/// generator frame that yielded (only `Vm::resume_generator` runs those).
pub(crate) enum Outcome {
    Return(JsValue),
    Yield(JsValue),
    /// The frame at the stop depth left without a value (its continuation consumed it).
    Done,
    /// The feed must ask the host; the frames stay as they are.
    Suspend(HostRequest),
}

impl ContainsHeap for Vm<'_> {
    fn heap(&self) -> &Heap {
        &self.session.heap
    }

    fn heap_mut(&mut self) -> &mut Heap {
        &mut self.session.heap
    }
}

impl Vm<'_> {
    /// `Opcode::JsxElement`: `args` is the type, the props and the children
    /// (all owned). A component runs as an ordinary bytecode call so that a
    /// host function it calls can suspend the feed; the other element kinds
    /// are the `jsx` native's.
    fn jsx_element(&mut self, mut args: Vec<JsValue>) -> RunResult<Step> {
        if self.is_callable(&args[0]) {
            let component = args.remove(0);
            let props = jsx::component_props(self, &args[0], &args[1..]);
            self.drop_all(JsValue::Undefined, args);
            let props = match props {
                Ok(props) => props,
                Err(err) => {
                    component.drop_with(&mut self.session.heap);
                    return Err(err);
                }
            };
            return self.call_from_bytecode(component, JsValue::Undefined, vec![props]);
        }
        let result = jsx::jsx(self, &JsValue::Undefined, &args, false);
        self.drop_all(JsValue::Undefined, args);
        self.stack.push(result?);
        Ok(Step::Continue)
    }
}
