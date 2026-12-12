//! Exception handling helpers for the VM.

use std::{
    fmt::{self, Write},
    mem,
};

use monty_types::ResourceError;

use super::VM;
#[cfg(feature = "cancellation-test-hooks")]
use crate::cancellation_test_hooks;
use crate::{
    builtins::Builtins,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, ExceptionRaise, RawStackFrame, RunError, RunResult, SimpleException},
    expressions::CmpOperator,
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput},
    intern::{StaticStrings, StringId},
    types::{LazyHeapSet, PyTrait, Tuple, Type, TypeRef},
    value::Value,
};

/// An active exception, preserving its traceback across invisible implementation handlers.
/// Ordinary entries keep the existing serialized `Value` shape for upstream dump compatibility.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum CaughtException {
    /// An exception handled by user code, retaining its existing dump representation.
    Value(Value),
    /// An internal handler must not replace the original traceback when its match fails.
    Frozen {
        value: Value,
        error: Box<ExceptionRaise>,
        /// Still escaping through finally/context cleanup, rather than caught by except.
        /// Legacy snapshots did not record this distinction.
        #[serde(default)]
        unwinding: bool,
    },
}

impl CaughtException {
    #[cfg(feature = "memory-model-checks")]
    pub(super) fn forget_owned_value(&mut self) {
        match self {
            Self::Value(value) => value.dec_ref_forget(),
            Self::Frozen { value, error, .. } => {
                value.dec_ref_forget();
                error.forget_owned_value();
            }
        }
    }

    pub(super) fn for_each_owned_id(&self, mut visit: impl FnMut(HeapId)) {
        if let Value::Ref(id) = self.value() {
            visit(*id);
        }
        if let Self::Frozen { error, .. } = self {
            error.for_each_owned_id(visit);
        }
    }

    /// Borrows the exception object without exposing its internal traceback metadata.
    pub(super) fn value(&self) -> &Value {
        match self {
            Self::Value(value) | Self::Frozen { value, .. } => value,
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for CaughtException {
    fn drop_with(self, ctx: &mut C) {
        match self {
            Self::Value(value) => value.drop_with(ctx),
            Self::Frozen { value, error, .. } => {
                value.drop_with(ctx);
                error.drop_with(ctx);
            }
        }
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

    /// Attaches initial frame information to an error if it doesn't have any.
    ///
    /// Only sets the innermost frame if the exception doesn't already have one.
    /// Caller frames are added separately during exception propagation.
    ///
    /// Uses the `hide_caret` flag from `ExceptionRaise` to determine whether to show
    /// the caret marker in the traceback. This flag is set by error creators that know
    /// whether CPython would show a caret for this specific error type.
    fn attach_frame_to_error(&self, error: RunError) -> RunError {
        match error {
            RunError::Exc(mut exc) => {
                if exc.frame.is_none() && !self.current_frame_is_frozen() {
                    let mut frame = self.make_stack_frame();
                    // Use the hide_caret flag from the error (set by error creators)
                    frame.hide_caret = exc.hide_caret;
                    exc.frame = Some(frame);
                }
                RunError::Exc(exc)
            }
            RunError::UncatchableExc(mut exc) => {
                if exc.frame.is_none() && !self.current_frame_is_frozen() {
                    let mut frame = self.make_stack_frame();
                    frame.hide_caret = exc.hide_caret;
                    exc.frame = Some(frame);
                }
                RunError::UncatchableExc(exc)
            }
            RunError::Internal(_) => error,
        }
    }

    /// Creates a RunError from a Value that should be an exception.
    ///
    /// Borrows the value so callers that already own one can keep it — the
    /// `raise`/`Reraise` paths reuse it as the raised object itself.
    /// The `is_raise` flag indicates if this is from a `raise` statement (hide caret).
    pub(super) fn make_exception(&mut self, exc_value: &Value, is_raise: bool) -> RunError {
        let simple_exc = match exc_value {
            // Exception instance on heap
            Value::Ref(heap_id) => {
                if let HeapData::Exception(exc) = self.heap.get(*heap_id) {
                    exc.simple.clone()
                } else {
                    // Not an exception type
                    SimpleException::new_msg(ExcType::TypeError, "exceptions must derive from BaseException")
                }
            }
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

        RunError::Exc(ExceptionRaise {
            exc: simple_exc,
            object: match exc_value {
                Value::Ref(id) if matches!(self.heap.get(*id), HeapData::Exception(_)) => {
                    Some(exc_value.clone_with_heap(self.heap))
                }
                _ => None,
            },
            frame,
            snippet_frame: None,
            hide_caret: false,
        })
    }

    /// Runs `raise exc from cause`.
    ///
    /// `exc` is checked first, as in CPython, then `cause` must be `None`, an
    /// exception or an exception class (instantiated without a message). The
    /// raised object records the cause and suppresses its context; a bare class
    /// is instantiated here so there is an object to record it on.
    pub(super) fn raise_with_cause(&mut self, exc: Value, cause: Value) -> Option<RunError> {
        let error = self.make_exception(&exc, true);
        let raised = match self.exception_object(exc) {
            Ok(raised) => raised,
            Err(other) => {
                // `error` is the `exceptions must derive from BaseException` TypeError.
                other.drop_with(self);
                cause.drop_with(self);
                return self.handle_exception_with_value(error, None);
            }
        };
        let cause = match cause {
            Value::None => None,
            other => match self.exception_object(other) {
                Ok(cause) => cause.into_ref_id(),
                Err(other) => {
                    other.drop_with(self);
                    raised.drop_with(self);
                    error.drop_with(self);
                    let error = ExcType::type_error("exception causes must derive from BaseException");
                    return self.handle_exception_with_value(error, None);
                }
            },
        };
        let Value::Ref(raised_id) = &raised else {
            unreachable!("exceptions are heap values")
        };
        self.set_exception_cause(*raised_id, cause);
        self.handle_exception_with_value(error, Some(raised))
    }

    /// The exception object `value` denotes: itself for an exception, a fresh
    /// instance for an exception class. Anything else comes back as `Err` for the
    /// caller to release and report.
    fn exception_object(&mut self, value: Value) -> Result<Value, Value> {
        match value {
            Value::Ref(id) if matches!(self.heap.get(id), HeapData::Exception(_)) => Ok(value),
            Value::Builtin(Builtins::Type(ty)) if let Some(exc_type) = ty.exc_type() => {
                Ok(self.allocate_exception(exc_type))
            }
            other => Err(other),
        }
    }

    /// Allocates `exc_type()` with no message, for `raise ExcType from ...` and its cause.
    fn allocate_exception(&mut self, exc_type: ExcType) -> Value {
        Value::Ref(self.heap.allocate(HeapData::Exception(Box::new(
            SimpleException::new_none(exc_type).into(),
        ))))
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
    fn attach_context(&mut self, raised: &Value) -> Result<(), ResourceError> {
        let handled = self.exception_stack.iter().rev().find_map(|caught| match caught {
            CaughtException::Value(Value::Ref(id))
            | CaughtException::Frozen {
                value: Value::Ref(id),
                unwinding: true,
                ..
            } => Some(*id),
            _ => None,
        });
        let Some(handled_id) = handled else {
            return Ok(());
        };
        let Value::Ref(raised_id) = raised else {
            return Ok(());
        };
        if *raised_id == handled_id {
            return Ok(());
        }
        // Each re-raise inside a handler adds a link, so an unchecked scan of a
        // chain grown by a loop would be quadratic: poll the clock.
        let mut cursor = handled_id;
        for step in 0usize.. {
            let Some(next) = self.exception_context(cursor) else {
                break;
            };
            if next == *raised_id {
                self.set_exception_context(cursor, None);
                break;
            }
            self.heap.tracker().check_time_every(step)?;
            cursor = next;
        }
        self.heap.inc_ref(handled_id);
        self.set_exception_context(*raised_id, Some(handled_id));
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
    pub(super) fn reraise_exception(&mut self) -> (RunError, Option<Value>) {
        if let Some(caught) = self.exception_stack.last() {
            let raised = caught.value().clone_with_heap(self.heap);
            let error = if self.current_frame_is_frozen()
                && let CaughtException::Frozen { error, .. } = caught
            {
                RunError::Exc(error.clone_with_heap(self.heap))
            } else {
                self.make_exception(&raised, true)
            };
            (error, Some(raised))
        } else {
            (
                SimpleException::new_msg(ExcType::RuntimeError, "No active exception to reraise").into(),
                None,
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
    fn assert_failure(&mut self, detail: RunResult<Option<String>>) -> RunError {
        match detail {
            Ok(Some(detail)) => self.assertion_error(Some(format!("assert {detail}"))),
            Ok(None) => self.assertion_error(None),
            Err(error @ RunError::Exc(_)) => {
                error.drop_with(self);
                self.assertion_error(None)
            }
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
            Err(error @ RunError::Exc(_)) => {
                error.drop_with(this);
                None
            }
            Err(e) => return e,
        };
        let msg = match assert_msg_str(msg_value, this) {
            // An empty message adds nothing, so treat it like an absent one and
            // show only the detail — avoids a stray leading `\n` before `assert`.
            Ok(msg) if msg.is_empty() => None,
            Ok(msg) => Some(msg),
            Err(error @ RunError::Exc(_)) => {
                error.drop_with(this);
                None
            }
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
            object: None,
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
        self.handle_exception_with_value(error, None)
    }

    /// [`handle_exception`](Self::handle_exception) reusing an already-built
    /// exception instead of reallocating an identical one per level; this also
    /// preserves its identity, as CPython does. Owned: dropped if unused.
    pub(super) fn handle_exception_with_value(
        &mut self,
        mut error: RunError,
        mut raised: Option<Value>,
    ) -> Option<RunError> {
        loop {
            match self.handle_exception_step(error, raised.take()) {
                ExceptionHandlingResult::Caught => return None,
                ExceptionHandlingResult::Unhandled(error) => return Some(error),
                ExceptionHandlingResult::NextTask(next_error) => error = next_error,
            }
        }
    }

    /// Handles one task's exception, returning to the caller's loop if another task must raise.
    fn handle_exception_step(&mut self, mut error: RunError, raised: Option<Value>) -> ExceptionHandlingResult {
        #[cfg(feature = "cancellation-test-hooks")]
        if self.native_cancel_reason().is_some()
            && let Some(fatal) = cancellation_test_hooks::delivery_error()
        {
            error.drop_with(self);
            error = fatal;
        }
        // Ensure exception has initial frame info
        error = self.attach_frame_to_error(error);

        // For terminal resource errors such as memory limits,
        // we still need to unwind the stack to collect all frames for the traceback
        if matches!(error, RunError::UncatchableExc(_) | RunError::Internal(_)) {
            if let Some(raised) = raised {
                raised.drop_with(self);
            }
            return ExceptionHandlingResult::Unhandled(self.unwind_for_traceback(error));
        }

        let exc_value = if let Some(raised) = raised {
            raised
        } else {
            // Nothing to reuse: build it from `error`, borrowed rather than
            // cloned since it is a local and so cannot alias `self`.
            let RunError::Exc(exc) = &error else {
                unreachable!("terminal errors returned above")
            };
            self.create_exception_value(exc)
        };
        if let Err(context_error) = self.attach_context(&exc_value) {
            exc_value.drop_with(self);
            error.drop_with(self);
            return ExceptionHandlingResult::Unhandled(self.unwind_for_traceback(context_error.into()));
        }

        // Once materialized, the diagnostic and handler must share this exact
        // identity, including when a Frozen handler or task caches the error.
        if let RunError::Exc(exc) = &mut error
            && exc.object.is_none()
        {
            exc.object = Some(exc_value.clone_with_heap(self.heap));
        }

        // The saved handler role is durable across suspension and helper frames.
        // Match the actual object: an unrelated caught exception on the stack
        // must not shield new body work from cancellation.
        let unresolved_cleanup_error = self.exception_stack.iter().any(|caught| {
            matches!(caught, CaughtException::Frozen { unwinding: true, .. })
                && matches!((caught.value(), &exc_value), (Value::Ref(a), Value::Ref(b)) if a == b)
        });
        let public_cleanup_error = self
            .scheduler
            .current_task_id()
            .is_some_and(|id| self.is_public_task(id))
            && (unresolved_cleanup_error
                || self.current_frame.code.native_cleanup_at(self.instruction_ip)
                || self
                    .suspended_frames
                    .iter()
                    .any(|frame| frame.code.native_cleanup_at(frame.ip.saturating_sub(1))));

        // Use DropGuard because exc_value is conditionally consumed (pushed onto
        // exception_stack when handler found) or dropped (when no handler found)
        let mut exc_guard = DropGuard::new(exc_value, self);

        // Search for handler in current and outer frames
        loop {
            let (exc_value, this) = exc_guard.as_parts_mut();
            if let Some(activation) = &mut this.current_frame.generator_activation {
                activation.delegating = false;
            }
            let frame = this.current_frame();
            let code = frame.code;
            let ip = u32::try_from(this.instruction_ip).unwrap_or(u32::MAX);

            let entry = code.find_exception_handler(ip, false);
            let pending = this
                .scheduler
                .current_task()
                .filter(|task| !task.gather_protected)
                .and_then(|task| task.native_cancel.as_ref())
                .is_some_and(|cancel| !cancel.delivered);
            let protected_caller = this
                .suspended_frames
                .iter()
                .any(|frame| frame.code.native_cleanup_at(frame.ip.saturating_sub(1)));
            // Replace at the remaining search site, after all nearer required cleanup.
            // Do not replay a previously completed finally from the original raise site.
            if pending
                && !protected_caller
                && entry.is_none_or(|entry| entry.is_except() && !code.native_cleanup_at(entry.handler() as usize))
            {
                let RunError::Exc(exc) = &error else {
                    unreachable!("catchable error");
                };
                let diagnostic = super::scheduler::InterruptedError::capture(&exc.exc);
                let signal = this.native_delivery(Some(diagnostic));
                // Cancellation deferred by a public Task's authored cleanup
                // cannot replace that cleanup's actual failure. Consume the
                // delivery, retaining the exact object for joins/group outcomes.
                if public_cleanup_error {
                    signal.drop_with(this);
                    continue;
                }
                error.drop_with(this);
                error = this.attach_frame_to_error(signal);
                let RunError::Exc(exc) = &error else {
                    unreachable!("catchable signal");
                };
                let replacement = this.create_exception_value(exc);
                mem::replace(exc_value, replacement).drop_with(this);
                continue;
            }
            if let Some(entry) = entry {
                // Unwind operands to the compiler-recorded region depth,
                // including any in-flight comprehension values.
                let handler_offset = entry.handler() as usize;
                let target_stack_depth =
                    frame.stack_base() + frame.locals_count as usize + entry.stack_depth() as usize;
                let target_exc_stack_depth = frame.exception_stack_base() + entry.exception_stack_count() as usize;
                let pushes_exception = entry.pushes_exception();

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
                if pushes_exception {
                    let exc_for_stack = exc_value.clone_with_heap(this);
                    this.push(exc_for_stack);
                }

                // Reclaim exc_value from guard - it's being pushed onto exception_stack
                let (exc_value, this) = exc_guard.into_parts();

                // Push exception onto the exception_stack for bare raise.
                // This allows nested except handlers to restore outer
                // exception context.
                let unwinding = !entry.is_except();
                let caught = if this.current_frame_is_frozen() || unwinding {
                    let RunError::Exc(error) = error else {
                        unreachable!("only catchable exceptions enter handlers")
                    };
                    CaughtException::Frozen {
                        value: exc_value,
                        error: Box::new(error),
                        unwinding,
                    }
                } else {
                    error.drop_with(this);
                    CaughtException::Value(exc_value)
                };
                this.exception_stack.push(caught);

                return ExceptionHandlingResult::Caught;
            }

            // PEP 479 applies only after the body's handlers have declined the
            // error. A normal generator return bypasses this path entirely.
            if (this.current_frame.generator_activation.is_some()
                || this.is_coroutine_frame(this.current_frame.function_id))
                && error.is_stop_iteration()
            {
                error.drop_with(this);
                let message = if this.current_frame.generator_activation.is_none() {
                    "coroutine raised StopIteration"
                } else if this.is_coroutine_frame(this.current_frame.function_id) {
                    "async generator raised StopIteration"
                } else {
                    "generator raised StopIteration"
                };
                error = this.attach_frame_to_error(SimpleException::new_msg(ExcType::RuntimeError, message).into());
                let RunError::Exc(exc) = &error else {
                    unreachable!("catchable generator error")
                };
                let replacement = this.create_exception_value(exc);
                let original = mem::replace(exc_value, replacement);
                let Some(HeapReadOutput::Exception(object)) = exc_value.read_heap(this) else {
                    unreachable!("PEP 479 replacement")
                };
                let original_id = original.into_ref_id().expect("materialized StopIteration");
                this.heap.inc_ref(original_id);
                let object = object.get_mut(this.heap);
                object.set_cause(Some(original_id));
                // Transfer the original owned reference to context; cause owns the clone.
                object.set_context(Some(original_id));
                let RunError::Exc(exc) = &mut error else {
                    unreachable!("PEP 479 RuntimeError")
                };
                exc.object = Some(exc_value.clone_with_heap(this.heap));
            }

            // An escaping asyncio root error also cancels/drains unfinished
            // Tasks before crossing the public run boundary. Retain its identity
            // and original handler-search position across host-driven cleanup.
            if this.root_error_needs_shutdown() {
                drop(exc_guard);
                return match self.root_error_shutdown(error) {
                    Ok(()) => ExceptionHandlingResult::Caught,
                    Err(error) => ExceptionHandlingResult::NextTask(error),
                };
            }

            this.leave_cleanup_frame();
            this.leave_run_frame();

            // No handler in this frame - pop frame and try outer
            if this.suspended_frames.is_empty() {
                // No more frames - exception is unhandled
                let is_spawned = this.is_spawned_task();

                // Drop exc_value before potentially switching tasks
                drop(exc_guard);

                // For spawned tasks, fail the task instead of propagating
                if is_spawned {
                    return match self.handle_task_failure(error) {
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
            let was_generator = this.current_frame.generator_activation.is_some();
            let closed = error.is_catchable(ExcType::GeneratorExit)
                && this
                    .current_frame
                    .generator_activation
                    .as_ref()
                    .is_some_and(|a| a.return_route == super::generator::GeneratorReturn::Close && !a.delegated);
            let should_return = this.pop_frame();
            if closed {
                error.drop_with(this);
                this.push(Value::None);
                return ExceptionHandlingResult::Caught;
            }
            if was_generator && let Some(offset) = call_offset {
                this.instruction_ip = offset as usize;
            }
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
                match &mut error {
                    RunError::Exc(exc) => exc.add_caller_frame(pos, frame_name, from_module_body),
                    RunError::UncatchableExc(exc) => exc.add_caller_frame(pos, frame_name, from_module_body),
                    RunError::Internal(_) => {}
                }
            }
            if should_return {
                return ExceptionHandlingResult::Unhandled(error);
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

    /// Creates an exception Value from exception info.
    ///
    /// Allocates an Exception on the heap and returns a Value::Ref to it.
    pub(crate) fn create_exception_value(&mut self, exc: &ExceptionRaise) -> Value {
        if let Some(object) = &exc.object {
            return object.clone_with_heap(self.heap);
        }
        let exception = exc.exc.clone();
        let heap_id = self.heap.allocate(HeapData::Exception(Box::new(exception.into())));
        Value::Ref(heap_id)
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
        Err(error) if writer.truncated && !matches!(error, RunError::UncatchableExc(_)) => {
            error.drop_with(vm);
            Ok(writer.into_string())
        }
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
