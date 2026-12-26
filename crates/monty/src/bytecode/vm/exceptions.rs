//! Exception handling helpers for the VM.

use std::fmt::{self, Write};

use monty_types::ResourceError;

use super::{FrameResult, VM};
use crate::{
    args::ArgValues,
    builtins::Builtins,
    bytecode::code::HandlerKind,
    defer_drop,
    exception_private::{
        ExcType, ExcTypeExt, ExceptionArgs, ExceptionRaise, PyException, RawStackFrame, RunError, RunResult,
        SimpleException, format_custom_exc_str,
    },
    expressions::CmpOperator,
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput},
    intern::{StaticStrings, StringId},
    types::{LazyHeapSet, OwnedTypeRef, PyTrait, Tuple, Type, TypeRef, instance::class_dunder},
    value::Value,
};

/// An active exception, preserving its traceback across invisible implementation handlers.
/// Ordinary entries keep the existing serialized `Value` shape for upstream dump compatibility.
// drop-lint: ignore 2 drop std::result::Result<bytecode::vm::exceptions::CaughtException, <__D as heap::_::_serde::Deserializer<'_>>::Error> — TODO: triage refcount finding.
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
            Self::Value(value) => value.drop_with(ctx),
            Self::Frozen { value, error } => {
                error.drop_with(ctx);
                value.drop_with(ctx);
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

    /// Import resolver failures appear at the read that invoked them.
    fn hides_traceback_frame(&self) -> bool {
        matches!(self.current_frame.result, FrameResult::LazyImport(_)) || self.current_frame_is_frozen()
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
    fn attach_frame_to_error(&self, error: RunError) -> RunError {
        match error {
            RunError::Exc(mut exc) => {
                if exc.frame.is_none() && !self.hides_traceback_frame() {
                    let mut frame = self.make_stack_frame();
                    // Use the hide_caret flag from the error (set by error creators)
                    frame.hide_caret = exc.hide_caret;
                    exc.frame = Some(frame);
                }
                RunError::Exc(exc)
            }
            RunError::UncatchableExc(mut exc) => {
                if exc.frame.is_none() && !self.hides_traceback_frame() {
                    let mut frame = self.make_stack_frame();
                    frame.hide_caret = exc.hide_caret;
                    exc.frame = Some(frame);
                }
                RunError::UncatchableExc(exc)
            }
            RunError::Internal(_) => error,
        }
    }

    /// Converts an exception instance on the heap to a `SimpleException`.
    pub(crate) fn exception_to_simple_exception(&mut self, id: HeapId) -> RunResult<Option<SimpleException>> {
        let (exc_type, args, data, custom_type_name) = match self.heap.get(id) {
            HeapData::Exception(e) => {
                let (name, has_custom_str) = match e.class {
                    OwnedTypeRef::Class(cid) => {
                        let name = match self.heap.get(cid) {
                            HeapData::Class(c) => Some(c.name().as_str(self.heap, self.interns).to_owned()),
                            _ => None,
                        };
                        (name, class_dunder(cid, "__str__", self).is_some())
                    }
                    OwnedTypeRef::Native(_) => (None, false),
                };
                let args = (!has_custom_str).then(|| e.args.clone_with_heap(self.heap));
                (e.exc_type, args, e.data.clone(), name)
            }
            _ => return Ok(None),
        };
        if let Some(args) = args {
            let simple = PyException::to_simple_exception_from_parts(exc_type, args, data, self)?;
            Ok(Some(simple.with_custom_type_name(custom_type_name)))
        } else {
            let arg = format_custom_exc_str(id, self)?;
            Ok(Some(
                SimpleException::new(exc_type, arg)
                    .with_data(data)
                    .with_custom_type_name(custom_type_name),
            ))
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
            Value::Ref(heap_id) => match self.heap.get(*heap_id) {
                HeapData::Exception(e) => {
                    // Only copy inline `OneStr` here; `OneValue`/`Tuple` args are formatted
                    // lazily in `handle_exception_step` if the exception escapes unhandled,
                    // avoiding running `__str__`/`__repr__` when caught.
                    let arg = match &e.args {
                        ExceptionArgs::OneStr(s) => Some(s.clone()),
                        _ => None,
                    };
                    let custom_type_name = match e.class {
                        OwnedTypeRef::Class(id) => match self.heap.get(id) {
                            HeapData::Class(c) => Some(c.name().as_str(self.heap, self.interns).to_owned()),
                            _ => None,
                        },
                        OwnedTypeRef::Native(_) => None,
                    };
                    SimpleException::new(e.exc_type, arg)
                        .with_data(e.data.clone())
                        .with_custom_type_name(custom_type_name)
                }
                _ => SimpleException::new_msg(ExcType::TypeError, "exceptions must derive from BaseException"),
            },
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
            instance: None,
            frame,
            snippet_frame: None,
            hide_caret: false,
        })
    }

    /// Instantiates a user exception class with no arguments if `value` is one,
    /// verifying that the constructor returns an exception instance.
    pub(super) fn instantiate_if_user_class(&mut self, value: Value) -> RunResult<Value> {
        if let Value::Ref(id) = value
            && matches!(self.heap.get(id), HeapData::Class(_))
            && TypeRef::Class(id).nearest_exc_type(self.heap).is_some()
        {
            let cls_name = TypeRef::Class(id).name(self.heap, self.interns).into_owned();
            let result = {
                let this = &mut *self;
                defer_drop!(value, this);
                this.evaluate_function(value, ArgValues::Empty)?
            };
            if matches!(result, Value::Ref(res_id) if matches!(self.heap.get(res_id), HeapData::Exception(_))) {
                return Ok(result);
            }
            let ret_type = result.py_type(self).name(self.heap, self.interns).into_owned();
            result.drop_with(self);
            return Err(ExcType::type_error(format!(
                "calling <class '{cls_name}'> should have returned an instance of BaseException, not <class '{ret_type}'>"
            )));
        }
        Ok(value)
    }

    /// Runs `raise exc from cause`.
    ///
    /// `exc` is checked first, as in CPython, then `cause` must be `None`, an
    /// exception or an exception class (instantiated without a message). The
    /// raised object records the cause and suppresses its context; a bare class
    /// is instantiated here so there is an object to record it on.
    pub(super) fn raise_with_cause(&mut self, exc: Value, cause: Value) -> Option<RunError> {
        let mut cause_guard = DropGuard::new(cause, self);
        let this = cause_guard.ctx();
        let exc = match this.instantiate_if_user_class(exc) {
            Ok(v) => v,
            Err(err) => return this.handle_exception(err),
        };
        let error = this.make_exception(&exc, true);
        let raised = match this.exception_object(exc) {
            Ok(raised) => raised,
            Err(other) => {
                // `error` is the `exceptions must derive from BaseException` TypeError.
                other.drop_with(this);
                return this.handle_exception_with_value(error, None);
            }
        };
        let (cause, this) = cause_guard.into_parts();
        let mut raised_guard = DropGuard::new(raised, this);
        let this = raised_guard.ctx();
        let cause = match this.instantiate_if_user_class(cause) {
            Ok(v) => v,
            Err(err) => return this.handle_exception(err),
        };
        let (raised, this) = raised_guard.into_parts();
        let cause = match cause {
            Value::None => None,
            other => match this.exception_object(other) {
                Ok(cause) => cause.into_ref_id(),
                Err(other) => {
                    other.drop_with(this);
                    raised.drop_with(this);
                    let error = ExcType::type_error("exception causes must derive from BaseException");
                    return this.handle_exception_with_value(error, None);
                }
            },
        };
        let Value::Ref(raised_id) = &raised else {
            unreachable!("exceptions are heap values")
        };
        this.set_exception_cause(*raised_id, cause);
        this.handle_exception_with_value(error, Some(raised))
        // drop-lint: ignore drop exception_private::RunError -- TODO: triage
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
        Value::allocate(PyException::new(exc_type, None), self.heap)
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
            CaughtException::Value(Value::Ref(id)) => Some(*id),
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
                RunError::Exc((**error).clone())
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

    /// Consumes a completed truth test and its retained assertion operands.
    /// Formatting happens only on failure, after any suspension in the test.
    pub(super) fn assert_test(&mut self, cmp_op: Option<CmpOperator>) -> Result<(), RunError> {
        let passed = self.pop_bool();
        self.finish_assert(cmp_op, passed)
    }

    /// Drops assertion operands, formatting them first only on failure.
    fn finish_assert(&mut self, cmp_op: Option<CmpOperator>, passed: bool) -> RunResult<()> {
        if passed {
            self.pop().drop_with(self);
            if cmp_op.is_some() {
                self.pop().drop_with(self);
            }
            Ok(())
        } else {
            let detail = self.assert_detail(cmp_op);
            Err(self.assert_failure(detail))
        }
    }

    /// Runs an assertion saved before bytecode separated evaluation from failure formatting.
    pub(super) fn assert_legacy(&mut self, cmp_op: Option<CmpOperator>) -> RunResult<()> {
        let passed = if let Some(op) = cmp_op {
            let this = &mut *self;
            let rhs = this.peek().clone_with_heap(this.heap);
            let lhs = this.stack[this.stack.len() - 2].clone_with_heap(this.heap);
            defer_drop!(rhs, this);
            defer_drop!(lhs, this);
            this.cmp_values(op, lhs, rhs)?
        } else {
            self.peek_truth_sync()?
        };
        self.finish_assert(cmp_op, passed)
    }

    /// Converts best-effort detail into an `AssertionError` message.
    /// Catchable formatting errors fall back to no detail; terminal errors propagate.
    fn assert_failure(&mut self, detail: RunResult<Option<String>>) -> RunError {
        match detail {
            Ok(Some(detail)) => self.assertion_error(Some(format!("assert {detail}"))),
            Ok(None) => self.assertion_error(None),
            Err(RunError::Exc(exc)) => {
                exc.drop_with(self);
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
            Err(RunError::Exc(exc)) => {
                exc.drop_with(this);
                None
            }
            Err(e) => return e,
        };
        let msg = match assert_msg_str(msg_value, this) {
            // An empty message adds nothing, so treat it like an absent one and
            // show only the detail — avoids a stray leading `\n` before `assert`.
            Ok(msg) if msg.is_empty() => None,
            Ok(msg) => Some(msg),
            Err(RunError::Exc(exc)) => {
                exc.drop_with(this);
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
            instance: None,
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
        // Reclaim an instance that crossed a synchronous boundary before anything
        // else, so every exit path below owns exactly one reference.
        let carried = match &mut error {
            RunError::Exc(exc) | RunError::UncatchableExc(exc) => exc.take_instance(),
            RunError::Internal(_) => None,
        };
        let from_sync_boundary = raised.is_none() && carried.is_some();
        let raised = match (raised, carried) {
            (Some(raised), Some(carried)) => {
                carried.drop_with(self);
                Some(raised)
            }
            (Some(raised), None) => Some(raised),
            (None, Some(carried)) => Some(carried),
            (None, None) => None,
        };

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
        if !from_sync_boundary && let Err(error) = self.attach_context(&exc_value) {
            exc_value.drop_with(self);
            return ExceptionHandlingResult::Unhandled(self.unwind_for_traceback(error.into()));
        }

        // Use DropGuard because exc_value is conditionally consumed (pushed onto
        // exception_stack when handler found) or dropped (when no handler found)
        let mut exc_guard = DropGuard::new(exc_value, self);

        // Search for handler in current and outer frames
        loop {
            let (exc_value, this) = exc_guard.as_parts();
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
                    let exc_for_stack = exc_value.clone_with_heap(this);
                    this.push(exc_for_stack);
                }

                // Reclaim exc_value from guard - it's being pushed onto exception_stack
                let (exc_value, this) = exc_guard.into_parts();

                // Push exception onto the exception_stack for bare raise.
                // This allows nested except handlers to restore outer
                // exception context.
                let caught = if this.current_frame_is_frozen() {
                    let RunError::Exc(error) = error else {
                        unreachable!("only catchable exceptions enter handlers")
                    };
                    CaughtException::Frozen {
                        value: exc_value,
                        error: Box::new(error),
                    }
                } else {
                    CaughtException::Value(exc_value)
                };
                this.exception_stack.push(caught);

                return ExceptionHandlingResult::Caught;
            }

            // A `StopIteration` leaving a generator or coroutine becomes `RuntimeError`
            // (PEP 479); leaving a `yield from` delegate, it ends the delegation instead.
            let is_stop_iter = error.is_stop_iteration()
                || matches!(
                    exc_value,
                    Value::Ref(id) if matches!(
                        this.heap.get(*id),
                        HeapData::Exception(e)
                            if e.class().borrow().is_subclass_of(TypeRef::Native(Type::StopIteration), this.heap)
                    )
                );
            if is_stop_iter {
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
                    let (stop, this) = exc_guard.into_parts();
                    this.end_yield_from_with(stop);
                    return ExceptionHandlingResult::Caught;
                }
                if let Some(kind) = kind {
                    let (stop, this) = exc_guard.into_parts();
                    let (runtime_error, replacement) = this.stop_iteration_runtime_error(stop, kind);
                    // drop-lint: ignore drop RunError -- TODO: triage
                    // drop-lint: ignore drop exception_private::ExceptionRaise -- TODO: triage
                    error = runtime_error;
                    exc_guard = DropGuard::new(replacement, this);
                    continue;
                }
            }

            // No handler in this frame - pop frame and try outer
            if this.suspended_frames.is_empty() {
                // No more frames - exception is unhandled
                let is_spawned = this.is_spawned_task();

                // Refresh error.exc from exc_value before dropping it at top level
                if let RunError::Exc(exc_raise) = &mut error {
                    let (exc_val, vm_ref) = exc_guard.as_parts_mut();
                    if let Value::Ref(id) = exc_val {
                        let id = *id;
                        match vm_ref.exception_to_simple_exception(id) {
                            Ok(Some(simple)) => exc_raise.exc = simple,
                            Ok(None) => {}
                            Err(terminal) => {
                                drop(exc_guard);
                                return ExceptionHandlingResult::Unhandled(terminal);
                            }
                        }
                    }
                }

                // Preserve custom exception instances when failing a spawned task so
                // awaits, `task.exception()`, and `task.result()` keep the Python object.
                if is_spawned {
                    let (exc_val, vm_ref) = exc_guard.into_parts();
                    if let Value::Ref(id) = &exc_val
                        && matches!(
                            vm_ref.heap.get(*id),
                            HeapData::Exception(e) if matches!(e.class(), OwnedTypeRef::Class(_))
                        )
                        && let RunError::Exc(exc_raise) = &mut error
                    {
                        exc_raise.set_instance(exc_val);
                    } else {
                        exc_val.drop_with(vm_ref);
                    }
                    return match self.handle_task_failure(error) {
                        Ok(()) => {
                            // Switched to next task - continue execution
                            ExceptionHandlingResult::Caught
                        }
                        Err(next_error) => ExceptionHandlingResult::NextTask(next_error),
                    };
                }

                // Drop exc_value before returning unhandled error
                drop(exc_guard);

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
                && !this.hides_traceback_frame()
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
                let (exc_value, this) = exc_guard.into_parts();
                if let RunError::Exc(exc) = &mut error {
                    exc.set_instance(exc_value);
                } else {
                    exc_value.drop_with(this);
                }
                return ExceptionHandlingResult::Unhandled(error);
            }
            // Look up the caller's handler at the faulting call, not its return IP
            // (which may already be outside the protected region).
            if let Some(offset) = call_offset {
                this.instruction_ip = offset as usize;
            }
        }
        // drop-lint: ignore drop RunError -- TODO: triage
        // drop-lint: ignore drop exception_private::ExceptionRaise -- TODO: triage
    }

    /// Materializes `SimpleException` from a carried exception instance if present,
    /// releasing the carried heap reference.
    ///
    /// Used by Rust callers that inspect or format `exc.exc` directly instead of
    /// returning the `RunError` to Python.
    pub(crate) fn resolve_exception_instance(&mut self, exc: &mut ExceptionRaise) -> RunResult<()> {
        let Some(exc_value) = exc.take_instance() else {
            return Ok(());
        };
        let this = self;
        defer_drop!(exc_value, this);
        if let Value::Ref(id) = exc_value {
            let id = *id;
            if let Some(simple) = this.exception_to_simple_exception(id)? {
                exc.exc = simple;
            }
        }
        Ok(())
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
                && !self.hides_traceback_frame()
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
    fn create_exception_value(&mut self, exc: &ExceptionRaise) -> Value {
        let exception = PyException::from_simple_exception(&exc.exc, self);
        Value::allocate(exception, self.heap)
    }

    /// Wraps an escaping `StopIteration` as a `RuntimeError` (PEP 479).
    /// The owned `stop` is both the cause and the context.
    fn stop_iteration_runtime_error(&mut self, stop: Value, kind: &str) -> (RunError, Value) {
        let error = self.attach_frame_to_error(ExcType::runtime_error_raised_stop_iteration(kind));
        let RunError::Exc(raise) = &error else {
            unreachable!("a fresh RuntimeError is catchable")
        };
        let replacement = self.create_exception_value(raise);
        let Value::Ref(id) = &replacement else {
            unreachable!("raised exceptions are heap objects")
        };
        self.set_exception_context(*id, stop.clone_with_heap(self).into_ref_id());
        self.set_exception_cause(*id, stop.into_ref_id());
        (error, replacement)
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
        // drop-lint: ignore drop exception_private::RunError -- TODO: triage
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
