//! Generator objects and the VM operations that run them.
//!
//! A generator's frame runs on the ordinary frame stack, so host calls inside it
//! suspend and snapshot like any other call. Advancing one is a call: `py_next`
//! pushes the frame and returns `FramePushed`, `yield` returns to the caller as
//! `ReturnValue` would (honouring `should_return`), and `return` raises
//! `StopIteration(value)` in the caller. `for`, `next()` and synchronous
//! consumers therefore drive generators through their existing frame handling.

use std::{fmt::Write, mem};

use monty_macros::pyattrs;
use serde::{Deserialize, Serialize};

use super::{CallFrame, VM, exceptions::CaughtException, namespace::function_namespace};
use crate::{
    args::{ArgValues, FromArgs},
    builtins::Builtins,
    bytecode::{CallResult, FrameExit, Opcode, code::Code, op::YIELD_FROM},
    exception_private::{ExcType, ExcTypeExt, ExceptionValue, RunError, RunResult, SimpleException},
    hash::{HashValue, identity_hash},
    heap::{
        ContainsHeap, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReadOutput,
        HeapReader,
    },
    intern::{FunctionId, Interns},
    py_attrs::PyAttrs,
    py_value::PyValue,
    types::{LazyHeapSet, PyTrait, Type, TypeRef, py_trait::PyObjectIdentity},
    value::{EitherStr, Value},
};

/// The bytes of a `Yield` instruction: the opcode and its mode operand.
const YIELD_INSTRUCTION_LEN: usize = 2;

/// A generator object: a call to a function containing `yield`, whose frame runs
/// only while the generator is advanced.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Generator {
    /// The generator function, for `repr` and to find the frame's code.
    #[serde(rename = "F")]
    function_id: FunctionId,
    /// Owned: the defining function's globals dict, `None` under slot globals.
    #[serde(rename = "G", default)]
    globals: Option<HeapId>,
    #[serde(rename = "S")]
    state: GeneratorState,
    /// Whether `close()` is unwinding this generator: a `yield` then raises
    /// `RuntimeError`, and a `return` completes the `close()` call with its value.
    #[serde(default, rename = "C")]
    closing: bool,
}

/// Where a generator's frame state lives: saved in the generator, or on the VM stacks while it runs.
#[derive(Debug, Serialize, Deserialize)]
enum GeneratorState {
    /// Arguments bound; the body has not started.
    #[serde(rename = "C")]
    Created(SavedFrame),
    /// Paused after a `yield`; resuming pushes the sent value as its result.
    #[serde(rename = "S")]
    Suspended(SavedFrame),
    /// The frame is on the VM frame stack, which owns its values. Keeps the
    /// buffers emptied by resuming, so the next yield reuses their allocations.
    #[serde(rename = "R")]
    Running {
        #[serde(skip)]
        stack: Vec<Value>,
        #[serde(skip)]
        exceptions: Vec<CaughtException>,
    },
    /// Returned or raised; advancing it again reports exhaustion.
    #[serde(rename = "D")]
    Completed,
}

/// A paused generator frame, detached from the VM's stacks.
#[derive(Debug, Serialize, Deserialize)]
struct SavedFrame {
    #[serde(rename = "P")]
    ip: usize,
    #[serde(rename = "L")]
    locals_count: u16,
    /// Owned: the frame's locals, then its operands, from its stack base.
    #[serde(rename = "S")]
    stack: Vec<Value>,
    /// Owned: exceptions the frame is handling, so a bare `raise` after a yield re-raises them.
    #[serde(rename = "E")]
    exceptions: Vec<CaughtException>,
}

impl Generator {
    /// Creates a generator from bound locals, taking ownership of them and of `globals`.
    pub(super) fn new(function_id: FunctionId, locals: Vec<Value>, globals: Option<HeapId>) -> Self {
        let locals_count = u16::try_from(locals.len()).expect("function namespace size exceeds u16");
        Self {
            function_id,
            globals,
            state: GeneratorState::Created(SavedFrame {
                ip: 0,
                locals_count,
                stack: locals,
                exceptions: Vec::new(),
            }),
            closing: false,
        }
    }

    /// What the host sees when one crosses the boundary: the sandbox `repr` without its address.
    pub(crate) fn boundary_repr(&self, interns: &Interns) -> String {
        format!("<generator object {}>", self.name(interns))
    }

    /// The generator function's name, which both reprs show.
    fn name<'a>(&self, interns: &'a Interns) -> &'a str {
        interns.get_str(interns.get_function(self.function_id).name.name_id)
    }

    /// Visits every owned heap reference, for cycle collection.
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        if let Some(globals) = self.globals {
            on_child(globals);
        }
        if let GeneratorState::Created(saved) | GeneratorState::Suspended(saved) = &self.state {
            let exceptions = saved.exceptions.iter().map(CaughtException::value);
            for value in saved.stack.iter().chain(exceptions) {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            }
        }
    }
}

impl HeapItem for Generator {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Some(globals) = self.globals.take() {
            stack.push(globals);
        }
        if let GeneratorState::Created(saved) | GeneratorState::Suspended(saved) = &mut self.state {
            let exceptions = saved.exceptions.iter_mut().map(CaughtException::value_mut);
            for value in saved.stack.iter_mut().chain(exceptions) {
                value.py_dec_ref_ids(stack);
            }
        }
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Generator> {
    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::WalkGenerator.into()
    }

    fn py_hash(&self, _: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(identity_hash(self.id())))
    }

    fn py_len(&self, _: &VM<'h>) -> Option<usize> {
        None
    }

    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_is_iterator(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        vm.resume_generator(self.id(), Value::None)
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _: &mut LazyHeapSet) -> RunResult<()> {
        let name = self.get(vm.heap).name(vm.interns);
        let identity = self.py_identity().encoded();
        Ok(write!(f, "<generator object {name} at 0x{identity:x}>")?)
    }
}

/// The `generator` type's methods.
pub(crate) struct PyGeneratorImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyGeneratorImpl {
    type Receiver = HeapObjectRead<'heap, Generator>;

    #[pymethod(Send)]
    fn send<'h>(this: &HeapObjectRead<'h, Generator>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let value = args.get_one_arg("generator.send", vm.heap)?;
        vm.resume_generator(this.id(), value)?
            .ok_or_else(ExcType::stop_iteration)
    }

    #[pymethod(DunderNext)]
    fn next<'h>(this: &HeapObjectRead<'h, Generator>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        args.check_zero_args("generator.__next__", vm.heap)?;
        vm.resume_generator(this.id(), Value::None)?
            .ok_or_else(ExcType::stop_iteration)
    }

    #[pymethod(Throw)]
    fn throw<'h>(this: &HeapObjectRead<'h, Generator>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let ThrowArgs { typ, val, tb } = ThrowArgs::from_args(args.reject_kwargs("generator.throw", vm.heap)?, vm)?;
        if let Some(tb) = tb {
            // Monty has no traceback objects, so a supplied one is dropped.
            tb.drop_with(&mut *vm);
        }
        let exception = throw_exception(typ, val, vm)?;
        vm.throw_into_generator(this.id(), exception)
    }

    #[pymethod(Close)]
    fn close<'h>(this: &HeapObjectRead<'h, Generator>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        args.check_zero_args("generator.close", vm.heap)?;
        vm.close_generator(this.id())
    }
}

/// `generator.throw(typ, val=None, tb=None)`; CPython deprecated the trailing
/// two, which Monty accepts and ignores as it has no traceback objects.
#[derive(FromArgs)]
#[from_args(name = "generator.throw")]
struct ThrowArgs {
    /// The exception class or instance to raise at the paused `yield`.
    #[from_args(pos_only)]
    typ: Value,
    /// The argument an exception class is instantiated with, or an instance.
    #[from_args(pos_only, default)]
    val: Option<Value>,
    /// A traceback to attach, which Monty drops.
    #[from_args(pos_only, default)]
    tb: Option<Value>,
}

/// The exception `throw()` raises: an instance is raised as-is, and a class is
/// instantiated from `val`, which becomes the message when it is not an exception.
fn throw_exception(typ: Value, val: Option<Value>, vm: &mut VM<'_>) -> RunResult<Value> {
    let Some(exc_type) = exception_class(&typ, vm) else {
        typ.drop_with(&mut *vm);
        if let Some(val) = val {
            val.drop_with(&mut *vm);
        }
        return Err(ExcType::type_error("exceptions must derive from BaseException"));
    };
    if let Value::Ref(_) = typ {
        // An exception instance is raised as it is, keeping its identity.
        if let Some(val) = val {
            val.drop_with(&mut *vm);
        }
        return Ok(typ);
    }
    match val {
        None => exc_type.call(vm, ArgValues::Empty),
        Some(val) if is_exception(&val, vm) => Ok(val),
        Some(val) if matches!(val.py_value(vm), PyValue::Str(_)) => exc_type.call(vm, ArgValues::One(val)),
        Some(val) => {
            let text = val.py_str(&mut *vm)?;
            let message = text.as_str(vm).unwrap_or_default().to_owned();
            text.drop_with(&mut *vm);
            val.drop_with(&mut *vm);
            let exception = SimpleException::new_msg(exc_type, message);
            Ok(Value::allocate(ExceptionValue::from(exception), vm.heap))
        }
    }
}

/// The [`ExcType`] of an exception class, or of an exception instance's class.
fn exception_class(value: &Value, vm: &VM<'_>) -> Option<ExcType> {
    match value {
        Value::Builtin(Builtins::Type(ty)) => ty.exc_type(),
        _ => value
            .get_as::<ExceptionValue>(vm.heap)
            .map(|exception| exception.exc_type()),
    }
}

/// Whether `value` is an exception instance.
fn is_exception(value: &Value, vm: &VM<'_>) -> bool {
    value.get_as::<ExceptionValue>(vm.heap).is_some()
}

/// A frame's part in running generators; `Plain` for ordinary frames.
///
/// An enum rather than an `Option` and a flag, which would pad every `CallFrame` by 8 bytes.
/// A delegate frame advances its caller's `yield from`: the caller yields what the
/// frame produces, and resumes when it is exhausted.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) enum GeneratorRole {
    #[default]
    #[serde(rename = "P")]
    Plain,
    /// A generator's own body; see [`RunningGenerator`].
    #[serde(rename = "G")]
    Generator(RunningGenerator),
    /// A `__next__` method or frozen helper advancing a delegate.
    #[serde(rename = "D")]
    Delegate,
    /// A generator's body that is also its caller's delegate.
    #[serde(rename = "B")]
    DelegateGenerator(RunningGenerator),
}

impl GeneratorRole {
    /// Whether this is an ordinary frame, which serialization can omit.
    pub(super) fn is_plain(&self) -> bool {
        matches!(self, Self::Plain)
    }

    /// Whether this frame is a generator's own body.
    pub(super) fn is_generator(&self) -> bool {
        matches!(self, Self::Generator(_) | Self::DelegateGenerator(_))
    }

    /// Whether this frame advances its caller's `yield from` delegate.
    fn is_delegate(&self) -> bool {
        matches!(self, Self::Delegate | Self::DelegateGenerator(_))
    }

    /// The generator any generator frame runs, including one whose body is its
    /// caller's delegate.
    pub(super) fn running_id(&self) -> Option<HeapId> {
        match self {
            Self::Generator(running) | Self::DelegateGenerator(running) => Some(running.id()),
            Self::Plain | Self::Delegate => None,
        }
    }

    /// The generator whose own body is paused at a `yield`, excluding a body
    /// advanced as its caller's delegate.
    pub(super) fn body_id(&self) -> Option<HeapId> {
        match self {
            Self::Generator(running) => Some(running.id()),
            Self::Plain | Self::Delegate | Self::DelegateGenerator(_) => None,
        }
    }

    /// Marks a frame just pushed by `yield from` as advancing its delegate.
    fn mark_delegate(&mut self) {
        *self = match mem::take(self) {
            Self::Generator(running) => Self::DelegateGenerator(running),
            _ => Self::Delegate,
        };
    }

    /// Takes the running generator's reference, keeping whether the frame is a delegate.
    fn take_running(&mut self) -> Option<RunningGenerator> {
        match mem::take(self) {
            Self::Generator(running) => Some(running),
            Self::DelegateGenerator(running) => {
                *self = Self::Delegate;
                Some(running)
            }
            other => {
                *self = other;
                None
            }
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for GeneratorRole {
    fn drop_with(self, ctx: &mut C) {
        if let Self::Generator(running) | Self::DelegateGenerator(running) = self {
            running.drop_with(ctx);
        }
    }
}

/// Owned reference from a running generator's frame to its [`Generator`], which
/// stays `Running` until the frame yields or returns. Dropping it means the frame
/// was abandoned (an exception unwound it, or its task or snapshot was discarded),
/// so the generator completes.
#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct RunningGenerator(HeapId);

impl<C: ContainsHeap> DropWithContext<C> for RunningGenerator {
    fn drop_with(self, ctx: &mut C) {
        set_state(ctx.heap_mut(), self.0, GeneratorState::Completed);
        ctx.heap_mut().dec_ref(self.0);
    }
}

impl RunningGenerator {
    /// The generator this frame runs, which `close()` marks while it unwinds.
    pub(super) fn id(&self) -> HeapId {
        self.0
    }
}

/// Where a generator's frame is, for the `throw()`/`close()` walk down a `yield from` chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeneratorPhase {
    /// Its frame is on the VM stacks; advancing it again is an error.
    Running,
    /// Bound arguments, body never started.
    Created,
    /// Paused at a `yield`, resumable.
    Suspended,
    /// Returned or raised.
    Completed,
}

/// Whether a suspension saved at `ip` is a `yield from`, whose delegate the
/// `throw()` and `close()` walks follow.
///
/// A plain `yield` saves the instruction after itself, and the compiler always
/// loads the delegate before a `yield from`, so the opcode at the saved pointer
/// is a `yield from` only when the frame is paused in one.
fn paused_in_yield_from(code: &Code, ip: usize) -> bool {
    code.bytecode().get(ip).and_then(|&byte| Opcode::from_repr(byte)) == Some(Opcode::Yield)
        && code.bytecode().get(ip + 1) == Some(&YIELD_FROM)
}

/// Replaces a generator's state through a short-lived heap reader.
fn set_state(heap: &mut Heap, id: HeapId, state: GeneratorState) {
    HeapReader::with(heap, &mut (), |heap, ()| {
        if let HeapReadOutput::Generator(generator) = heap.read(id) {
            generator.get_mut(heap).state = state;
        }
    });
}

impl VM<'_> {
    /// Creates the generator a call to a generator function returns, owning `locals`.
    pub(super) fn create_generator(
        &mut self,
        function_id: FunctionId,
        locals: Vec<Value>,
        globals: Option<HeapId>,
    ) -> Value {
        if let Some(globals) = globals {
            self.heap.inc_ref(globals);
        }
        let generator = Generator::new(function_id, locals, globals);
        Value::allocate(generator, self.heap)
    }

    /// Resumes a generator with `sent` (`None` for `next()`), pushing its frame.
    ///
    /// Returns `None` when it is already exhausted. The frame's yield becomes the
    /// call's result and its return raises `StopIteration` in the caller.
    pub(crate) fn resume_generator(&mut self, id: HeapId, sent: Value) -> RunResult<Option<CallResult>> {
        let mut sent = DropGuard::new(sent, self);
        let (value, this) = sent.as_parts();
        let HeapReadOutput::Generator(generator) = this.heap.read(id) else {
            unreachable!("resume_generator requires a generator")
        };
        match &generator.get(this.heap).state {
            GeneratorState::Running { .. } => return Err(ExcType::value_error("generator already executing")),
            GeneratorState::Completed => return Ok(None),
            GeneratorState::Created(_) if !matches!(value, Value::None) => {
                return Err(ExcType::type_error(
                    "can't send non-None value to a just-started generator",
                ));
            }
            GeneratorState::Created(_) | GeneratorState::Suspended(_) => {}
        }
        let (sent, _) = sent.into_parts();
        self.push_generator_frame(id, Some(sent))?;
        Ok(Some(CallResult::FramePushed))
    }

    /// Raises `exception` at a suspended generator's `yield`, as `throw()` and `close()` do.
    ///
    /// A created or finished generator has no frame left to raise in, so the
    /// exception goes to the caller. Otherwise the frames from it down to the
    /// generator its `yield from` chain ends in are pushed and the exception is
    /// handled at the innermost `yield`, running every `except` and `finally` in
    /// between.
    ///
    /// Returns `CallerRestored` when a frame handled the exception and execution
    /// continues in whatever frame is now current.
    pub(crate) fn throw_into_generator(&mut self, id: HeapId, exception: Value) -> RunResult<CallResult> {
        let mut exception = DropGuard::new(exception, self);
        let chain = {
            let (_, this) = exception.as_parts();
            this.raise_chain(id)?
        };
        let (exception, this) = exception.into_parts();
        let Some(chain) = chain else {
            // No frame is left to raise in; a generator that never ran releases
            // its arguments unread.
            this.discard_unstarted_generator(id);
            let error = this.make_exception(&exception, false);
            return match this.handle_exception_with_value(error, Some(exception)) {
                Some(error) => Err(error),
                None => Ok(CallResult::CallerRestored),
            };
        };
        this.raise_in_chain(&chain, exception)
    }

    /// The generators a raise at `id`'s `yield` passes through: itself, then each
    /// generator its `yield from` delegates to, outermost first.
    ///
    /// `None` when `id` has no frame to raise in: it never started or it finished.
    fn raise_chain(&mut self, id: HeapId) -> RunResult<Option<Vec<HeapId>>> {
        let mut chain = Vec::new();
        let mut current = id;
        loop {
            match self.generator_phase(current) {
                GeneratorPhase::Running => return Err(ExcType::value_error("generator already executing")),
                // A finished delegate leaves nothing to raise in, so the exception
                // lands at the `yield from` of the generator that delegated to it.
                GeneratorPhase::Created | GeneratorPhase::Completed => {
                    return Ok((!chain.is_empty()).then_some(chain));
                }
                GeneratorPhase::Suspended => chain.push(current),
            }
            match self.yield_from_delegate(current) {
                Some(delegate) => current = delegate,
                None => return Ok(Some(chain)),
            }
        }
    }

    /// Pushes `chain`'s generator frames and raises `exception` at the innermost
    /// one's suspended `yield`, which ends up being the `throw()` call's outcome:
    /// a value it yields, or the exception it lets escape.
    fn raise_in_chain(&mut self, chain: &[HeapId], exception: Value) -> RunResult<CallResult> {
        // Charge every frame before pushing any: a `RecursionError` part way
        // through would leave the VM running frames the raise cannot unwind.
        let innermost = *chain.last().expect("raise_in_chain needs at least one generator");
        let (yield_ip, yield_from) = self
            .suspended_yield(innermost)
            .expect("raise_in_chain requires a suspended generator");
        self.reserve_generator_frames(chain.len())?;
        for (index, &generator) in chain.iter().enumerate() {
            self.push_generator_frame(generator, None)?;
            // Sync the frame's own `yield` as the call site the next frame is
            // pushed at, so unwinding into it finds its handlers.
            self.instruction_ip = self.current_frame_mut().ip;
            if index > 0 {
                // Each frame hands what it yields on to the generator above it.
                self.current_frame_mut().generator.mark_delegate();
            }
        }
        // Raise at the suspended `yield` itself, so the handler search and the
        // traceback caret both land on the statement that was paused.
        let ip = if yield_from {
            yield_ip
        } else {
            yield_ip.saturating_sub(YIELD_INSTRUCTION_LEN)
        };
        self.current_frame_mut().ip = ip;
        self.instruction_ip = ip;
        let error = self.make_exception(&exception, false);
        match self.handle_exception_with_value(error, Some(exception)) {
            Some(error) => Err(error),
            None => Ok(CallResult::CallerRestored),
        }
    }

    /// What kind of frame, if any, a generator's state has on the VM stacks.
    fn generator_phase(&mut self, id: HeapId) -> GeneratorPhase {
        let HeapReadOutput::Generator(generator) = self.heap.read(id) else {
            unreachable!("generator_phase requires a generator")
        };
        match &generator.get(self.heap).state {
            GeneratorState::Running { .. } => GeneratorPhase::Running,
            GeneratorState::Created(_) => GeneratorPhase::Created,
            GeneratorState::Suspended(_) => GeneratorPhase::Suspended,
            GeneratorState::Completed => GeneratorPhase::Completed,
        }
    }

    /// The saved instruction pointer of a suspended generator and whether it is
    /// paused in a `yield from`.
    fn suspended_yield(&mut self, id: HeapId) -> Option<(usize, bool)> {
        let HeapReadOutput::Generator(generator) = self.heap.read(id) else {
            return None;
        };
        let generator = generator.get(self.heap);
        let GeneratorState::Suspended(saved) = &generator.state else {
            return None;
        };
        let code = &self.interns.get_function(generator.function_id).code;
        Some((saved.ip, paused_in_yield_from(code, saved.ip)))
    }

    /// The generator a suspended generator's `yield from` is advancing, when the
    /// delegate it paused on is a generator.
    fn yield_from_delegate(&mut self, id: HeapId) -> Option<HeapId> {
        let (ip, yield_from) = self.suspended_yield(id)?;
        if !yield_from {
            return None;
        }
        let HeapReadOutput::Generator(generator) = self.heap.read(id) else {
            return None;
        };
        let GeneratorState::Suspended(saved) = &generator.get(self.heap).state else {
            return None;
        };
        debug_assert_eq!(saved.ip, ip);
        let Value::Ref(delegate) = saved.stack.last()? else {
            return None;
        };
        matches!(self.heap.get(*delegate), HeapData::Generator(_)).then_some(*delegate)
    }

    /// Reserves `count` generator frames at once, so pushing a delegation chain
    /// cannot fail after part of it is in place.
    fn reserve_generator_frames(&mut self, count: usize) -> RunResult<()> {
        if count > 0 {
            self.heap
                .tracker
                .check_recursion_depth(self.recursion_depth + count - 1)
                .map_err(RunError::from)?;
        }
        Ok(())
    }

    /// Completes a generator and reports whether `close()` was unwinding it.
    fn mark_generator_completed(&mut self, id: HeapId) -> bool {
        let closing = match self.heap.read(id) {
            HeapReadOutput::Generator(generator) => generator.get(self.heap).closing,
            _ => false,
        };
        set_state(self.heap.heap_mut(), id, GeneratorState::Completed);
        closing
    }

    /// `generator.close()`: raises `GeneratorExit` at the generator's `yield`.
    ///
    /// A generator that stops or returns completes quietly and `close()` gives
    /// `None` or its return value; one that yields raises `RuntimeError:
    /// generator ignored GeneratorExit`, and any other exception propagates.
    /// The generators it is `yield from`-ing are closed too, as CPython does.
    pub(crate) fn close_generator(&mut self, id: HeapId) -> RunResult<CallResult> {
        let Some(chain) = self.raise_chain(id)? else {
            // Closing a generator that never started runs none of its body.
            self.discard_unstarted_generator(id);
            return Ok(CallResult::Value(Value::None));
        };
        // Every generator in the chain must stop when the exit reaches it rather
        // than resume the `yield from` that is being abandoned.
        for &generator in &chain {
            if let HeapReadOutput::Generator(generator) = self.heap.read(generator) {
                generator.get_mut(self.heap).closing = true;
            }
        }
        let exit = ExcType::GeneratorExit.call(self, ArgValues::Empty)?;
        self.raise_in_chain(&chain, exit)
    }

    /// Whether the frame now suspended at a `yield` is a generator `close()` is
    /// unwinding, clearing the mark: the generator must stop, not yield again.
    pub(super) fn generator_ignored_close(&mut self) -> Option<RunError> {
        let id = self.current_frame.generator.running_id()?;
        let HeapReadOutput::Generator(generator) = self.heap.read(id) else {
            return None;
        };
        let generator = generator.get_mut(self.heap);
        generator.closing.then(|| {
            generator.closing = false;
            ExcType::runtime_error_generator_ignored_exit()
        })
    }

    /// Whether the current frame is the body of a generator `close()` is unwinding.
    pub(super) fn current_generator_is_closing(&mut self) -> bool {
        let Some(id) = self.current_frame.generator.body_id() else {
            return false;
        };
        match self.heap.read(id) {
            HeapReadOutput::Generator(generator) => generator.get(self.heap).closing,
            _ => false,
        }
    }

    /// Completes the closing generator whose frame is current, releasing it and
    /// giving `close()` the `None` CPython returns.
    pub(super) fn finish_closing_generator(&mut self) {
        let RunningGenerator(id) = self
            .current_frame
            .generator
            .take_running()
            .expect("finish_closing_generator outside a generator frame");
        set_state(self.heap.heap_mut(), id, GeneratorState::Completed);
        let should_return = self.pop_frame();
        debug_assert!(!should_return, "close() runs a generator frame through the run loop");
        self.heap.dec_ref(id);
        self.push(Value::None);
    }

    /// Closes a generator whose body never ran, releasing its bound arguments.
    fn discard_unstarted_generator(&mut self, id: HeapId) {
        let saved = {
            let HeapReadOutput::Generator(generator) = self.heap.read(id) else {
                unreachable!("discard_unstarted_generator requires a generator")
            };
            let generator = generator.get_mut(self.heap);
            match mem::replace(&mut generator.state, GeneratorState::Completed) {
                created @ GeneratorState::Created(_) => Some(created),
                other => {
                    generator.state = other;
                    None
                }
            }
        };
        let Some(GeneratorState::Created(saved)) = saved else {
            return;
        };
        for value in saved.stack {
            value.drop_with(&mut *self);
        }
        for exception in saved.exceptions {
            exception.drop_with(&mut *self);
        }
    }

    /// Moves a generator's saved frame onto the VM's frame stack, where it runs.
    ///
    /// `sent` becomes the paused `yield`'s result; `None` leaves the operand
    /// stack alone, for `throw()` and `close()` which raise at the yield.
    fn push_generator_frame(&mut self, id: HeapId, sent: Option<Value>) -> RunResult<()> {
        // Reserve the frame's recursion level before taking any state, so a
        // `RecursionError` leaves the generator resumable.
        if !self.current_frame.is_parked {
            self.incr_recursion()?;
        }
        let running = GeneratorState::Running {
            stack: Vec::new(),
            exceptions: Vec::new(),
        };
        let (started, mut saved, function_id, globals) = {
            let HeapReadOutput::Generator(generator) = self.heap.read(id) else {
                unreachable!("push_generator_frame requires a generator")
            };
            let generator = generator.get_mut(self.heap);
            let function_id = generator.function_id;
            let globals = generator.globals;
            let (started, saved) = match mem::replace(&mut generator.state, running) {
                GeneratorState::Created(saved) => (false, saved),
                GeneratorState::Suspended(saved) => (true, saved),
                _ => unreachable!("only a created or suspended generator is pushed"),
            };
            (started, saved, function_id, globals)
        };

        let stack_base = self.stack.len();
        let exception_stack_base = self.exception_stack.len();
        self.stack.append(&mut saved.stack);
        self.exception_stack.append(&mut saved.exceptions);
        if started {
            if let Some(sent) = sent {
                self.push(sent);
            }
        } else if let Some(sent) = sent {
            sent.drop_with(&mut *self);
        }
        // Keep the emptied buffers for the next yield.
        if let HeapReadOutput::Generator(generator) = self.heap.read(id)
            && let GeneratorState::Running { stack, exceptions } = &mut generator.get_mut(self.heap).state
        {
            *stack = saved.stack;
            *exceptions = saved.exceptions;
        }

        self.heap.inc_ref(id);
        let mut frame = CallFrame::new_function(
            &self.interns.get_function(function_id).code,
            stack_base,
            saved.locals_count,
            exception_stack_base,
            function_id,
            self.current_offset(),
            function_namespace(globals, &*self.heap),
        );
        frame.ip = saved.ip;
        frame.generator = GeneratorRole::Generator(RunningGenerator(id));
        self.push_admitted_frame(frame);
        Ok(())
    }

    /// Executes `Yield` in `YIELD_VALUE` mode: pops the value and suspends.
    ///
    /// Returns the value when the generator's frame was run by a synchronous
    /// consumer, which must leave the run loop with it.
    pub(super) fn yield_value(&mut self) -> Option<FrameExit> {
        let value = self.pop();
        self.yield_to_caller(value)
    }

    /// Suspends the current generator frame and gives `value` to its caller.
    ///
    /// A delegate's caller is an outer generator paused at its `yield from`,
    /// which yields the same value in turn, so this repeats up the chain.
    fn yield_to_caller(&mut self, value: Value) -> Option<FrameExit> {
        loop {
            let (should_return, delegate) = self.suspend_generator_frame();
            if should_return {
                return Some(FrameExit::Return(value));
            }
            if !delegate {
                self.push(value);
                return None;
            }
        }
    }

    /// Moves the current generator frame's state into its generator and
    /// restores the caller, returning the frame's `should_return` and delegate flags.
    fn suspend_generator_frame(&mut self) -> (bool, bool) {
        let caller = self.suspended_frames.pop().expect("a generator frame has a caller");
        let mut frame = mem::replace(&mut self.current_frame, caller);
        let RunningGenerator(id) = frame.generator.take_running().expect("yield outside a generator frame");
        // Generator frames only ever carry their function's globals, which the generator owns.
        frame.namespace.take().drop_with(self.heap);

        // Scoped so the reader is released before the `dec_ref` below can free the generator.
        {
            let HeapReadOutput::Generator(generator) = self.heap.read(id) else {
                unreachable!("a running generator frame owns its generator")
            };
            let generator = generator.get_mut(self.heap);
            let GeneratorState::Running {
                mut stack,
                mut exceptions,
            } = mem::replace(&mut generator.state, GeneratorState::Completed)
            else {
                unreachable!("a generator frame's generator is running")
            };
            stack.extend(self.stack.drain(frame.stack_base()..));
            exceptions.extend(self.exception_stack.drain(frame.exception_stack_base()..));
            generator.state = GeneratorState::Suspended(SavedFrame {
                ip: frame.ip,
                locals_count: frame.locals_count,
                stack,
                exceptions,
            });
        }

        self.instruction_ip = self.current_frame.ip;
        if !self.current_frame.is_parked {
            self.decr_recursion();
        }
        // Possibly the last reference: `next(make_generator())`.
        self.heap.dec_ref(id);
        (frame.should_return, frame.generator.is_delegate())
    }

    /// Executes `ReturnValue` in a generator frame: completes the generator and
    /// raises `StopIteration(value)` in the caller, or resumes a delegating caller.
    ///
    /// Returns an exception the caller's frames did not handle.
    pub(super) fn return_from_generator(&mut self, value: Value) -> Option<RunError> {
        let RunningGenerator(id) = self
            .current_frame
            .generator
            .take_running()
            .expect("generator return outside a generator frame");
        let delegate = self.current_frame.generator.is_delegate();
        let call_offset = self.current_frame.call_offset;
        let closing = self.mark_generator_completed(id);
        let should_return = self.pop_frame();
        self.heap.dec_ref(id);

        if closing {
            debug_assert!(!should_return, "close() runs a generator frame through the run loop");
            if delegate {
                // A delegate stopped by `close()` hands `GeneratorExit` on to the
                // `yield from` that was advancing it, as CPython's template does.
                value.drop_with(self);
                let exit = match ExcType::GeneratorExit.call(self, ArgValues::Empty) {
                    Ok(exit) => exit,
                    Err(error) => return Some(error),
                };
                let error = self.make_exception(&exit, false);
                return self.handle_exception_with_value(error, Some(exit));
            }
            // `close()` raised `GeneratorExit`: returning stops it quietly, and
            // since Python 3.14 the call gives what it returned, `None` when the
            // generator does not return a value.
            self.push(value);
            return None;
        }
        if delegate {
            self.finish_yield_from(value);
            return None;
        }
        // Raise at the call that advanced the generator, as for any failing callee.
        if let Some(offset) = call_offset {
            self.instruction_ip = offset as usize;
        }
        let exception = ExceptionValue::stop_iteration(value, self);
        let exception = Value::allocate(exception, self.heap);
        let error = self.make_exception(&exception, false);
        if should_return {
            exception.drop_with(self);
            return Some(error);
        }
        self.handle_exception_with_value(error, Some(exception))
    }

    /// Executes `Yield` in `YIELD_FROM` mode on `[iterator, sent]`.
    ///
    /// Each execution advances the delegate once. Rewinding to this instruction
    /// before yielding makes the next resume advance it again; exhaustion
    /// replaces the iterator with its `StopIteration` value and moves on.
    pub(super) fn yield_from(&mut self) -> RunResult<Option<FrameExit>> {
        let sent = self.pop();
        let Value::Ref(id) = *self.peek() else {
            sent.drop_with(self);
            return Err(RunError::internal("yield from: expected iterator ref on stack"));
        };
        self.current_frame.ip = self.instruction_ip;
        let advanced = if matches!(sent, Value::None) {
            PyValue::from_heap(id, self.heap).py_next(self)
        } else if matches!(self.heap.read(id), HeapReadOutput::Generator(_)) {
            self.resume_generator(id, sent)
        } else {
            // As in CPython, other delegates receive a sent value through their own `send`.
            let send = EitherStr::from("send".to_owned());
            PyValue::from_heap(id, self.heap)
                .py_call_attr(self, &send, ArgValues::One(sent))
                .map(Some)
        };
        match advanced {
            Ok(Some(CallResult::Value(value))) => Ok(self.yield_to_caller(value)),
            Ok(Some(CallResult::FramePushed)) => {
                self.current_frame.generator.mark_delegate();
                Ok(None)
            }
            Ok(None) => {
                self.finish_yield_from(Value::None);
                Ok(None)
            }
            Err(error) if error.is_stop_iteration() => {
                self.finish_yield_from(Value::None);
                Ok(None)
            }
            Err(error) => Err(error),
            Ok(Some(other)) => {
                other.drop_with(self);
                Err(ExcType::not_implemented("yield from: this iterator cannot suspend to the host").into())
            }
        }
    }

    /// Ends a `yield from`: replaces the delegate with its result and steps past the
    /// `Yield` instruction, to which the delegating frame's `ip` was rewound.
    fn finish_yield_from(&mut self, result: Value) {
        self.pop().drop_with(self);
        self.push(result);
        self.current_frame.ip += YIELD_INSTRUCTION_LEN;
    }

    /// `ReturnValue` in a frame advancing a `yield from` delegate (a `__next__`
    /// method or a frozen helper): the caller yields the returned item.
    ///
    /// When `__next__` or `send` is a class, the frame is its `__init__`, and the
    /// instance `instantiate_class` left on the generator's stack is the item.
    pub(super) fn return_to_delegating_generator(&mut self, value: Value) -> RunResult<Option<FrameExit>> {
        let is_initializer = self.current_frame.is_initializer;
        let should_return = self.pop_frame();
        debug_assert!(!should_return, "a delegate frame is pushed by its generator's dispatch");
        if is_initializer && !matches!(value, Value::None) {
            let type_name = value.py_type_name(self);
            value.drop_with(self);
            self.pop().drop_with(self);
            Err(ExcType::type_error_init_return(type_name))
        } else {
            let item = if is_initializer { self.pop() } else { value };
            Ok(self.yield_to_caller(item))
        }
    }

    /// A `StopIteration` escaping a `yield from` delegate's frame ends the
    /// delegation: the delegating generator resumes with the exception's `value`.
    pub(super) fn end_yield_from_with(&mut self, stop: Value) {
        let result = match &stop {
            Value::Ref(id) => match self.heap.get(*id) {
                HeapData::Exception(exception) => exception.stop_iteration_value(self),
                _ => Value::None,
            },
            _ => Value::None,
        };
        stop.drop_with(self);
        let is_initializer = self.current_frame.is_initializer;
        self.pop_frame();
        if is_initializer {
            // The pending instance of a class-valued `__next__` sits above the delegate.
            self.pop().drop_with(self);
        }
        self.finish_yield_from(result);
    }
}

impl ExceptionValue {
    /// The `StopIteration` a generator's `return value` raises: no arguments for
    /// `None`, else the value itself, also as the message when it is a string.
    pub(crate) fn stop_iteration(value: Value, vm: &mut VM<'_>) -> Self {
        let message = match value.py_value(vm) {
            PyValue::Str(string) => Some(string.as_str(vm).to_owned()),
            _ => None,
        };
        let value = if matches!(value, Value::None) {
            None
        } else {
            Some(Box::new(value))
        };
        Self {
            exception: SimpleException::new(ExcType::StopIteration, message),
            value,
        }
    }
}
