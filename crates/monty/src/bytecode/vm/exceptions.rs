//! Exception handling helpers for the VM.

use std::fmt::{self, Write};

use monty_types::ResourceError;

use super::VM;
use crate::{
    builtins::Builtins,
    bytecode::code::HandlerKind,
    defer_drop,
    exception_private::{
        ExcType, ExcTypeExt, ExceptionRaise, ExceptionValue, RawStackFrame, RunError, RunResult, SimpleException,
    },
    expressions::CmpOperator,
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput},
    intern::{StaticStrings, StringId},
    types::{LazyHeapSet, PyTrait, Tuple, Type, TypeRef},
    value::Value,
};

/// An active exception, preserving its traceback across invisible implementation handlers.
/// Ordinary entries keep the existing serialized `Value` shape for upstream dump compatibility.
// drop-lint: ignore dde2458e3d34f3ff,9729c6ebb1609536 — The untagged decoder only drops Err when retrying an alternative.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum CaughtException {
    /// An exception handled by user code, retaining its existing dump representation.
    Value(Value),
    /// An internal handler must not replace the original traceback when its match fails.
    Frozen { value: Value, error: Box<ExceptionRaise> },
}

impl CaughtException {
    /// Borrows the exception object without exposing its internal traceback metadata.
    pub(super) fn value(&self) -> &Value {
        match self {
            Self::Value(value) | Self::Frozen { value, .. } => value,
        }
    }

    /// Mutably borrows the exception object, for a saved generator frame's cleanup.
    pub(super) fn value_mut(&mut self) -> &mut Value {
        match self {
            Self::Value(value) | Self::Frozen { value, .. } => value,
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for CaughtException {
    fn drop_with(self, ctx: &mut C) {
        match self {
            Self::Value(value) | Self::Frozen { value, .. } => value.drop_with(ctx),
        }
    }
}

/// An exception entering VM unwinding, before crossing a native-call or task boundary.
pub(super) enum PendingException {
    Deferred(RunError),
    Raised(RaisedException),
}

/// A raised exception whose Python object must be preserved during unwinding.
pub(super) struct RaisedException {
    trace: ExceptionRaise,
    object: OwnedException,
}

/// One owned reference to an exception object, distinct from ordinary VM values.
struct OwnedException(Value);

impl OwnedException {
    fn id(&self) -> HeapId {
        self.0.ref_id().expect("exception objects are heap values")
    }

    fn into_value(self) -> Value {
        self.0
    }
}

impl<C: ContainsHeap> DropWithContext<C> for OwnedException {
    fn drop_with(self, ctx: &mut C) {
        self.0.drop_with(ctx);
    }
}

impl RaisedException {
    /// Releases the Python object when only the detached error crosses the boundary.
    pub(super) fn into_run_error(self, ctx: &mut impl ContainsHeap) -> RunError {
        let Self { trace, object } = self;
        object.drop_with(ctx);
        trace.into()
    }
}

impl<C: ContainsHeap> DropWithContext<C> for RaisedException {
    fn drop_with(self, ctx: &mut C) {
        self.object.drop_with(ctx);
    }
}

/// Whether exception handling finished or must continue in a newly activated task.
enum ExceptionHandlingResult {
    /// Execution can resume without propagating an error to the caller.
    Caught,
    /// The error should be returned to the VM caller.
    Unhandled(RunError),
    /// The newly activated task has an exception to handle before running bytecode.
    NextTask(RunError),
}

impl VM<'_> {
    /// Returns the current function name, or `<module>` outside a function.
    fn current_frame_name(&self) -> StringId {
        match self.current_frame().function_id {
            Some(func_id) => self.interns.get_function(func_id).name.name_id,
            None => self.interns.intern_static(StaticStrings::Module),
        }
    }

    /// Creates a `RawStackFrame` for the current execution point.
    ///
    /// Used when raising exceptions to capture traceback information.
    fn make_stack_frame(&self) -> RawStackFrame {
        RawStackFrame::new(self.current_position(), self.current_frame_name(), None)
    }

    /// Returns whether the active frame implements a builtin in frozen Python.
    pub(super) fn current_frame_is_frozen(&self) -> bool {
        self.current_frame()
            .function_id
            .is_some_and(|id| self.interns.is_internal_function(id))
    }

    /// Whether the current frame runs an `async def` body, whose `StopIteration`
    /// PEP 479 turns into `RuntimeError` like a generator's.
    fn current_frame_is_coroutine(&self) -> bool {
        self.current_frame()
            .function_id
            .is_some_and(|id| self.interns.get_function(id).is_async)
    }

    /// Attaches initial frame information to an error if it doesn't have any.
    ///
    /// Only sets the innermost frame if the exception doesn't already have one.
    /// Caller frames are added separately during exception propagation.
    ///
    /// Uses the `hide_caret` flag from `ExceptionRaise` to determine whether to show
    /// the caret marker in the traceback. This flag is set by error creators that know
    /// whether CPython would show a caret for this specific error type.
    fn attach_exception_frame(&self, exc: &mut ExceptionRaise) {
        if exc.frame.is_none() && !self.current_frame_is_frozen() {
            let mut frame = self.make_stack_frame();
            frame.hide_caret = exc.hide_caret;
            exc.frame = Some(frame);
        }
    }

    /// Captures an exception and its traceback at the current instruction.
    /// `is_raise` hides the caret on explicit `raise` statements.
    fn exception_trace(&self, exc_value: &Value, is_raise: bool) -> ExceptionRaise {
        let simple_exc = match exc_value {
            // Exception instance on heap
            value if let Some(exc) = value.get_as::<ExceptionValue>(self.heap) => exc.exception.clone(),
            // Exception type (e.g., `raise ValueError` instead of `raise ValueError()`)
            // Instantiate with no message
            Value::Builtin(Builtins::Type(ty)) if let Some(exc_type) = ty.exc_type() => {
                SimpleException::new_none(exc_type)
            }
            // Invalid exception value
            _ => SimpleException::new_msg(ExcType::TypeError, "exceptions must derive from BaseException"),
        };

        let frame = (!self.current_frame_is_frozen()).then(|| {
            if is_raise {
                RawStackFrame::from_raise(self.current_position(), self.current_frame_name())
            } else {
                self.make_stack_frame()
            }
        });

        ExceptionRaise {
            exc: simple_exc,
            frame,
            snippet_frame: None,
            hide_caret: false,
        }
    }

    /// Takes ownership of an already-materialized exception instance.
    pub(super) fn raised_exception(&self, object: Value, is_raise: bool) -> RaisedException {
        let trace = self.exception_trace(&object, is_raise);
        RaisedException {
            trace,
            object: OwnedException(object),
        }
    }

    /// Runs `raise exc`, preserving the identity of an exception instance.
    pub(super) fn raise_exception(&mut self, exc: Value) -> Option<RunError> {
        if exc.get_as::<ExceptionValue>(self.heap).is_some() {
            let raised = self.raised_exception(exc, true);
            self.handle_pending_exception(PendingException::Raised(raised))
        } else {
            let trace = self.exception_trace(&exc, true);
            exc.drop_with(self);
            self.handle_exception(trace.into())
        }
    }

    /// Runs `raise exc from cause`.
    ///
    /// `exc` is checked first, as in CPython, then `cause` must be `None`, an
    /// exception or an exception class (instantiated without a message). The
    /// raised object records the cause and suppresses its context; a bare class
    /// is instantiated here so there is an object to record it on.
    pub(super) fn raise_with_cause(&mut self, exc: Value, cause: Value) -> Option<RunError> {
        let trace = self.exception_trace(&exc, true);
        let raised = match self.exception_object(exc) {
            Ok(raised) => raised,
            Err(other) => {
                other.drop_with(self);
                cause.drop_with(self);
                return self.handle_exception(trace.into());
            }
        };
        let cause = match cause {
            Value::None => None,
            other => match self.exception_object(other) {
                Ok(cause) => cause.into_value().into_ref_id(),
                Err(other) => {
                    other.drop_with(self);
                    raised.drop_with(self);
                    let error = ExcType::type_error("exception causes must derive from BaseException");
                    return self.handle_exception(error);
                }
            },
        };
        self.set_exception_cause(raised.id(), cause);
        self.handle_pending_exception(PendingException::Raised(RaisedException { trace, object: raised }))
    }

    /// The exception object `value` denotes: itself for an exception, a fresh
    /// instance for an exception class. Anything else comes back as `Err` for the
    /// caller to release and report.
    fn exception_object(&self, value: Value) -> Result<OwnedException, Value> {
        match value {
            Value::Ref(id) if matches!(self.heap.get(id), HeapData::Exception(_)) => Ok(OwnedException(value)),
            Value::Builtin(Builtins::Type(ty)) if let Some(exc_type) = ty.exc_type() => {
                Ok(self.allocate_exception(exc_type))
            }
            other => Err(other),
        }
    }

    /// Allocates `exc_type()` with no message, for `raise ExcType from ...` and its cause.
    fn allocate_exception(&self, exc_type: ExcType) -> OwnedException {
        OwnedException(Value::allocate(
            ExceptionValue::from(SimpleException::new_none(exc_type)),
            self.heap,
        ))
    }

    /// Stores `cause` (an owned reference) as `__cause__` of the exception `id`,
    /// releasing any previous cause, and sets `__suppress_context__`.
    fn set_exception_cause(&mut self, id: HeapId, cause: Option<HeapId>) {
        let previous = match self.heap.read(id) {
            HeapReadOutput::Exception(exc) => exc.get_mut(self.heap).set_cause(cause),
            _ => unreachable!("set_exception_cause is only called on exceptions"),
        };
        previous.map(Value::Ref).drop_with(self);
    }

    /// Records the exception being handled as `__context__` of the newly raised
    /// `raised`, as CPython's `_PyErr_SetObject` does: a bare `raise` of the handled
    /// exception itself gets none, and a link that would make the chain circular is
    /// cut first. An internal (frozen) handler's exception is skipped, since the
    /// equivalent CPython code is C and leaves the user's handled exception in place.
    fn attach_context(&mut self, raised_id: HeapId) -> Result<(), ResourceError> {
        let handled = self.exception_stack.iter().rev().find_map(|caught| match caught {
            CaughtException::Value(Value::Ref(id)) => Some(*id),
            _ => None,
        });
        let Some(handled_id) = handled else {
            return Ok(());
        };
        if raised_id == handled_id {
            return Ok(());
        }
        // Each re-raise inside a handler adds a link, so an unchecked scan of a
        // chain grown by a loop would be quadratic: poll the clock.
        let mut cursor = handled_id;
        for step in 0usize.. {
            let Some(next) = self.exception_context(cursor) else {
                break;
            };
            if next == raised_id {
                self.set_exception_context(cursor, None);
                break;
            }
            self.heap.tracker.check_time_every(step)?;
            cursor = next;
        }
        self.heap.inc_ref(handled_id);
        self.set_exception_context(raised_id, Some(handled_id));
        Ok(())
    }

    /// The `__context__` of the exception `id`, borrowed.
    fn exception_context(&self, id: HeapId) -> Option<HeapId> {
        match self.heap.get(id) {
            HeapData::Exception(exc) => exc.context(),
            _ => None,
        }
    }

    /// Stores `context` (an owned reference) as `__context__` of the exception
    /// `id`, releasing any previous context.
    fn set_exception_context(&mut self, id: HeapId, context: Option<HeapId>) {
        let previous = match self.heap.read(id) {
            HeapReadOutput::Exception(exc) => exc.get_mut(self.heap).set_context(context),
            _ => unreachable!("set_exception_context is only called on exceptions"),
        };
        previous.map(Value::Ref).drop_with(self);
    }

    /// Re-raises the active exception without replacing a user traceback with an internal handler.
    pub(super) fn reraise_exception(&mut self) -> Option<RunError> {
        if let Some(caught) = self.exception_stack.last() {
            let trace = if self.current_frame_is_frozen()
                && let CaughtException::Frozen { error, .. } = caught
            {
                (**error).clone()
            } else {
                self.exception_trace(caught.value(), true)
            };
            // Clone rather than pop: a locally caught bare raise must retain its enclosing handler.
            let object = OwnedException(caught.value().clone_with_heap(self.heap));
            self.handle_pending_exception(PendingException::Raised(RaisedException { trace, object }))
        } else {
            self.handle_exception(
                SimpleException::new_msg(ExcType::RuntimeError, "No active exception to reraise").into(),
            )
        }
    }

    /// Runs fused bare `assert test`.
    ///
    /// Truthy values pass; falsy values raise with their repr, except literal
    /// `False` has no detail because `assert False` adds no information.
    pub(super) fn assert_test(&mut self) -> Result<(), RunError> {
        let this = self;
        let test = this.pop();
        defer_drop!(test, this);
        if test.py_bool(this)? {
            Ok(())
        } else if matches!(test, Value::Bool(false)) {
            Err(this.assertion_error(None))
        } else {
            let detail = assert_operand_repr(test, this).map(Some);
            Err(this.assert_failure(detail))
        }
    }

    /// Runs fused bare `assert lhs OP rhs`.
    ///
    /// Shares [`cmp_values`](VM::cmp_values) with the `Compare*` opcodes, so
    /// the comparison (and any `TypeError` it raises) behaves identically to
    /// the unfused form; only a `false` result diverges, raising with both
    /// operand reprs.
    pub(super) fn assert_cmp(&mut self, op: CmpOperator) -> Result<(), RunError> {
        let this = self;
        let rhs = this.pop();
        defer_drop!(rhs, this);
        let lhs = this.pop();
        defer_drop!(lhs, this);
        if this.cmp_values(op, lhs, rhs)? {
            Ok(())
        } else {
            let detail = assert_operand_repr(lhs, this).and_then(|lhs_repr| {
                let rhs_repr = assert_operand_repr(rhs, this)?;
                Ok(Some(format!("{lhs_repr} {op} {rhs_repr}")))
            });
            Err(this.assert_failure(detail))
        }
    }

    /// Converts best-effort detail into an `AssertionError` message.
    /// Catchable formatting errors fall back to no detail; terminal errors propagate.
    fn assert_failure(&self, detail: RunResult<Option<String>>) -> RunError {
        match detail {
            Ok(Some(detail)) => self.assertion_error(Some(format!("assert {detail}"))),
            Ok(None) | Err(RunError::Exc(_)) => self.assertion_error(None),
            Err(e) => e,
        }
    }

    /// Raises for failed `assert test, msg`.
    ///
    /// Uses `msg` first and appends introspected detail when available. If
    /// either formatting path raises a Python exception, the other still wins.
    pub(super) fn assert_failed_msg(&mut self, cmp_op: Option<CmpOperator>) -> RunError {
        let this = self;
        let msg_value = this.pop();
        defer_drop!(msg_value, this);
        // Format the operands first so they are popped and released even if
        // the message itself fails to stringify.
        let detail = match this.assert_detail(cmp_op) {
            Ok(detail) => detail,
            Err(RunError::Exc(_)) => None,
            Err(e) => return e,
        };
        let msg = match assert_msg_str(msg_value, this) {
            // An empty message adds nothing, so treat it like an absent one and
            // show only the detail — avoids a stray leading `\n` before `assert`.
            Ok(msg) if msg.is_empty() => None,
            Ok(msg) => Some(msg),
            Err(RunError::Exc(_)) => None,
            Err(e) => return e,
        };
        let full = match (msg, detail) {
            (Some(msg), Some(detail)) => Some(format!("{msg}\nassert {detail}")),
            (Some(msg), None) => Some(msg),
            (None, Some(detail)) => Some(format!("assert {detail}")),
            (None, None) => None,
        };
        this.assertion_error(full)
    }

    /// Pops failed assert operands and formats their detail.
    ///
    /// Comparisons produce `{lhs!r} {op} {rhs!r}`; other tests use the falsy
    /// value repr. Literal `False` returns no detail.
    fn assert_detail(&mut self, cmp_op: Option<CmpOperator>) -> RunResult<Option<String>> {
        let this = self;
        if let Some(op) = cmp_op {
            let rhs = this.pop();
            defer_drop!(rhs, this);
            let lhs = this.pop();
            defer_drop!(lhs, this);
            let lhs_repr = assert_operand_repr(lhs, this)?;
            let rhs_repr = assert_operand_repr(rhs, this)?;
            Ok(Some(format!("{lhs_repr} {op} {rhs_repr}")))
        } else {
            let test = this.pop();
            defer_drop!(test, this);
            if matches!(test, Value::Bool(false)) {
                Ok(None)
            } else {
                assert_operand_repr(test, this).map(Some)
            }
        }
    }

    /// Creates an `AssertionError` raised at the current source position.
    fn assertion_error(&self, msg: Option<String>) -> RunError {
        let frame = (!self.current_frame_is_frozen())
            .then(|| RawStackFrame::from_raise(self.current_position(), self.current_frame_name()));
        RunError::Exc(ExceptionRaise {
            exc: SimpleException::new(ExcType::AssertionError, msg),
            frame,
            snippet_frame: None,
            hide_caret: false,
        })
    }

    /// Handles an exception by searching for a handler in the exception table.
    ///
    /// Returns:
    /// - `Some(VMResult)` if the exception was not caught (should return from run loop)
    /// - `None` if the exception was caught (continue execution)
    ///
    /// When an exception is caught:
    /// 1. Unwinds the stack to the handler's expected depth
    /// 2. Pushes the exception value onto the stack
    /// 3. Sets `current_exception` for bare `raise`
    /// 4. Jumps to the handler code
    pub(super) fn handle_exception(&mut self, error: RunError) -> Option<RunError> {
        self.handle_pending_exception(PendingException::Deferred(error))
    }

    /// Unwinds with the original exception object if one has already been created.
    pub(super) fn handle_pending_exception(&mut self, mut pending: PendingException) -> Option<RunError> {
        loop {
            match self.handle_exception_step(pending) {
                ExceptionHandlingResult::Caught => return None,
                ExceptionHandlingResult::Unhandled(error) => return Some(error),
                ExceptionHandlingResult::NextTask(error) => pending = PendingException::Deferred(error),
            }
        }
    }

    /// Handles one task's exception, returning to the caller's loop if another task must raise.
    fn handle_exception_step(&mut self, pending: PendingException) -> ExceptionHandlingResult {
        let mut raised = match pending {
            PendingException::Raised(raised) => raised,
            PendingException::Deferred(RunError::Exc(trace)) => self.materialize_exception(trace),
            PendingException::Deferred(mut terminal) => {
                if let RunError::UncatchableExc(trace) = &mut terminal {
                    self.attach_exception_frame(trace);
                }
                return ExceptionHandlingResult::Unhandled(self.unwind_for_traceback(terminal));
            }
        };
        self.attach_exception_frame(&mut raised.trace);
        if let Err(error) = self.attach_context(raised.object.id()) {
            raised.drop_with(self);
            return ExceptionHandlingResult::Unhandled(self.unwind_for_traceback(error.into()));
        }

        let mut exc_guard = DropGuard::new(raised, self);
        loop {
            let (raised, this) = exc_guard.as_parts_mut();
            let frame = this.current_frame();
            let code = frame.code;
            let ip = u32::try_from(this.instruction_ip).unwrap_or(u32::MAX);

            // Search exception table for a handler covering this IP
            if let Some(entry) = code.find_exception_handler(ip) {
                // Unwind operands to the compiler-recorded region depth,
                // including any in-flight comprehension values.
                let handler_offset = entry.handler() as usize;
                let target_stack_depth =
                    frame.stack_base() + frame.locals_count as usize + entry.stack_depth() as usize;
                let target_exc_stack_depth = frame.exception_stack_base() + entry.exception_stack_count() as usize;
                let kind = entry.kind();

                // Unwind stack to target depth (drop excess values)
                for value in this.stack.drain(target_stack_depth..).rev() {
                    value.drop_with(this.heap);
                }

                // Drop exceptions from bypassed handlers so a later bare
                // `raise` cannot revive them.
                while this.exception_stack.len() > target_exc_stack_depth {
                    let value = this.exception_stack.pop().unwrap();
                    value.drop_with(this);
                }

                this.current_frame_mut().ip = handler_offset;
                if kind == HandlerKind::Consuming {
                    let exc_for_stack = raised.object.0.clone_with_heap(this);
                    this.push(exc_for_stack);
                }

                let (RaisedException { trace, object }, this) = exc_guard.into_parts();
                let object = object.into_value();
                let caught = if this.current_frame_is_frozen() {
                    CaughtException::Frozen {
                        value: object,
                        error: Box::new(trace),
                    }
                } else {
                    CaughtException::Value(object)
                };
                this.exception_stack.push(caught);

                return ExceptionHandlingResult::Caught;
            }

            // A `StopIteration` leaving a generator or coroutine becomes `RuntimeError`
            // (PEP 479); leaving a `yield from` delegate, it ends the delegation instead.
            if raised.trace.exc.exc_type() == ExcType::StopIteration {
                let role = &this.current_frame.generator;
                let kind = if role.is_generator() {
                    Some("generator")
                } else if role.is_plain() {
                    this.current_frame_is_coroutine().then_some("coroutine")
                } else {
                    None
                };
                let is_delegate = !role.is_plain() && kind.is_none();
                if is_delegate {
                    let (RaisedException { object, .. }, this) = exc_guard.into_parts();
                    this.end_yield_from_with(object.into_value());
                    return ExceptionHandlingResult::Caught;
                }
                if let Some(kind) = kind {
                    let (RaisedException { object, .. }, this) = exc_guard.into_parts();
                    let replacement = this.stop_iteration_runtime_error(object, kind);
                    exc_guard = DropGuard::new(replacement, this);
                    continue;
                }
            }

            // No handler in this frame - pop frame and try outer
            if this.suspended_frames.is_empty() {
                let (raised, this) = exc_guard.into_parts();
                let error = raised.into_run_error(this);
                if this.is_spawned_task() {
                    return match this.handle_task_failure(error) {
                        Ok(()) => {
                            // Switched to next task - continue execution
                            ExceptionHandlingResult::Caught
                        }
                        Err(next_error) => ExceptionHandlingResult::NextTask(next_error),
                    };
                }

                return ExceptionHandlingResult::Unhandled(error);
            }

            // Get the caller's call-site offset before popping frame.
            // This is where the caller invoked the function that's failing.
            let call_offset = this.current_frame().call_offset;

            // A raising module body must not stay cached; checked before the pop.
            let is_initializer = this.current_frame().is_initializer;
            // Synchronous evaluation stops unwinding here, but its caller still
            // belongs in the traceback when the error crosses that boundary.
            let should_return = this.pop_frame();
            // CPython shows no carets under the `import` a module body's error unwinds through.
            let from_module_body = is_initializer && this.forget_failed_module();

            // Add caller frame info to traceback (if we have a call site).
            // Resolve the offset now — against the caller, which is the current
            // frame after the pop above.
            if let Some(off) = call_offset
                && !this.current_frame_is_frozen()
            {
                let pos = this.resolve_offset(off);
                let frame_name = this.current_frame_name();
                raised.trace.add_caller_frame(pos, frame_name, from_module_body);
            }
            if should_return {
                let (raised, this) = exc_guard.into_parts();
                return ExceptionHandlingResult::Unhandled(raised.into_run_error(this));
            }
            // Look up the caller's handler at the faulting call, not its return IP
            // (which may already be outside the protected region).
            if let Some(offset) = call_offset {
                this.instruction_ip = offset as usize;
            }
        }
    }

    /// Collects terminal-error traceback frames up to the next synchronous boundary.
    /// Native callers must release their borrows before their Python frames are unwound.
    fn unwind_for_traceback(&mut self, mut error: RunError) -> RunError {
        // Pop frames and add caller frame info to the traceback
        while !self.suspended_frames.is_empty() {
            // Get the caller's call-site offset before popping frame
            let call_offset = self.current_frame().call_offset;

            let is_initializer = self.current_frame().is_initializer;
            let should_return = self.pop_frame();
            // CPython shows no carets under the `import` a module body's error unwinds through.
            let from_module_body = is_initializer && self.forget_failed_module();

            // Add caller frame info to traceback. Resolve the offset against the
            // caller, which is the current frame after the pop above.
            if let Some(off) = call_offset
                && !self.current_frame_is_frozen()
            {
                let pos = self.resolve_offset(off);
                let frame_name = self.current_frame_name();
                match &mut error {
                    RunError::Exc(exc) => exc.add_caller_frame(pos, frame_name, from_module_body),
                    RunError::UncatchableExc(exc) => exc.add_caller_frame(pos, frame_name, from_module_body),
                    RunError::Internal(_) => {}
                }
            }
            if should_return {
                break;
            }
        }
        error
    }

    /// Creates a Python object for an exception that does not already have one.
    fn materialize_exception(&self, trace: ExceptionRaise) -> RaisedException {
        let object = OwnedException(Value::allocate(ExceptionValue::from(trace.exc.clone()), self.heap));
        RaisedException { trace, object }
    }

    /// Wraps an escaping `StopIteration` as a `RuntimeError` (PEP 479).
    /// The owned `stop` is both the cause and the context.
    fn stop_iteration_runtime_error(&mut self, stop: OwnedException, kind: &str) -> RaisedException {
        let RunError::Exc(mut trace) = ExcType::runtime_error_raised_stop_iteration(kind) else {
            unreachable!("a fresh RuntimeError is catchable")
        };
        self.attach_exception_frame(&mut trace);
        let replacement = self.materialize_exception(trace);
        let id = replacement.object.id();
        let stop = stop.into_value();
        self.set_exception_context(id, stop.clone_with_heap(self).into_ref_id());
        self.set_exception_cause(id, stop.into_ref_id());
        replacement
    }

    /// Checks if an exception matches an `except` clause's exception type.
    ///
    /// `exc_type` must be either a single exception class, or a *flat* tuple of
    /// exception classes. Returns `Ok(true)` if the exception matches, `Ok(false)`
    /// if it doesn't, or `Err` if `exc_type` is not a valid exception type.
    ///
    /// This deliberately does **not** recurse into nested tuples. The exception
    /// type handed to `except` is constructed at runtime, so a tuple could be
    /// nested arbitrarily deeply regardless of source nesting limits; a recursive
    /// matcher would overflow the host's native stack inside this single bytecode
    /// instruction. Mirroring CPython's `check_except_type_valid` (the
    /// `CHECK_EXC_MATCH` opcode), only one level of tuple is accepted: a nested
    /// tuple element — or any non-exception value — raises
    /// `TypeError: catching classes that do not inherit from BaseException is not
    /// allowed`. Removing the recursion both keeps parity with CPython and
    /// eliminates the unbounded-recursion footgun entirely, so no recursion-depth
    /// or time bound is needed here.
    ///
    /// Like CPython, the *whole* tuple is validated rather than short-circuiting
    /// on the first match: an invalid element raises the `TypeError` even when an
    /// earlier element already matched (e.g. `except (TypeError, (ValueError,))`
    /// raising `TypeError` still raises the `TypeError` about catching classes).
    pub(super) fn check_exc_match(&self, exception: &Value, exc_type: &Value) -> Result<bool, RunError> {
        let raised = exception.py_type(self);
        if let Some(handler) = self.exception_class(exc_type) {
            return Ok(raised.is_subclass_of(handler, self.heap));
        }
        // Flat tuple of exception classes. CPython does not descend into
        // nested tuples in this position, so neither do we.
        let Some(tuple) = exc_type.get_as::<Tuple>(self.heap) else {
            // A non-tuple heap value (e.g. an exception instance) is not a
            // valid exception type for an `except` clause.
            return Err(ExcType::except_invalid_type_error());
        };
        let mut matched = false;
        for value in tuple.as_slice() {
            // A nested tuple or any non-exception value is rejected exactly as
            // CPython rejects it, even if a previous element already matched.
            let handler = self
                .exception_class(value)
                .ok_or_else(ExcType::except_invalid_type_error)?;
            matched = matched || raised.is_subclass_of(handler, self.heap);
        }
        Ok(matched)
    }

    /// The type `value` denotes if it is an exception class, for an `except` clause.
    ///
    /// Every native exception class carries an `ExcType`, so only a user class
    /// needs its MRO walked.
    fn exception_class(&self, value: &Value) -> Option<TypeRef> {
        match TypeRef::from_value(value, self.heap)? {
            native @ TypeRef::Native(ty) => ty.exc_type().is_some().then_some(native),
            class => class
                .is_subclass_of(TypeRef::Native(Type::BaseException), self.heap)
                .then_some(class),
        }
    }
}

/// Streams an assert operand's repr into the configured byte-capped writer.
/// Reaching the cap stops formatting the remainder and appends `…`.
fn assert_operand_repr(value: &Value, vm: &mut VM<'_>) -> RunResult<String> {
    let mut writer = TruncatingWriter::new(vm.env.assert_repr_max_bytes as usize);
    let mut heap_ids = LazyHeapSet::default();
    match value.py_repr_fmt(&mut writer, vm, &mut heap_ids) {
        Ok(()) => Ok(writer.into_string()),
        // The cap abort is ours: the partial repr is the result. Genuine
        // errors can only surface before the cap (post-cap writes do no VM work).
        Err(_) if writer.truncated => Ok(writer.into_string()),
        Err(e) => Err(e),
    }
}

/// `str()` of an explicit assert message, matching how the message renders in
/// `AssertionError: {msg}` — not truncated, since the user chose it explicitly.
fn assert_msg_str(value: &Value, vm: &mut VM<'_>) -> RunResult<String> {
    let str_value = value.py_str(vm)?;
    defer_drop!(str_value, vm);
    Ok(str_value.as_str(vm).expect("py_str returns str").to_owned())
}

/// Byte-capped sink that stops repr formatting on a character boundary.
/// Its buffer is untracked because `py_repr_fmt` also needs mutable VM access.
struct TruncatingWriter {
    buf: String,
    /// Bytes still accepted before the cap.
    remaining: usize,
    /// Set when input was cut at the cap; `into_string` then appends `…`.
    truncated: bool,
}

impl TruncatingWriter {
    fn new(max_bytes: usize) -> Self {
        Self {
            buf: String::new(),
            remaining: max_bytes,
            truncated: false,
        }
    }

    /// Consumes the writer, appending `…` when input was cut at the cap.
    fn into_string(mut self) -> String {
        if self.truncated {
            self.buf.push('…');
        }
        self.buf
    }
}

impl Write for TruncatingWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.truncated {
            Err(fmt::Error)
        } else if let Some(remaining) = self.remaining.checked_sub(s.len()) {
            self.remaining = remaining;
            self.buf.push_str(s);
            Ok(())
        } else {
            // Over budget: cut at the last char boundary in budget (≤3 steps back).
            let mut idx = self.remaining;
            while !s.is_char_boundary(idx) {
                idx -= 1;
            }
            self.buf.push_str(&s[..idx]);
            self.remaining = 0;
            self.truncated = true;
            Err(fmt::Error)
        }
    }
}
