//! Python-visible `asyncio.Task` construction and methods.
//!
//! [`create_task`] wraps a coroutine in a scheduler task or adopts a host
//! `ExternalFuture`; [`PyTaskImpl`] serves the non-suspending `Task`
//! attributes. The rest of the `asyncio` surface lives in the parent module.

use crate::{
    args::{ArgValues, FromArgs},
    asyncio::{Awaiter, Coroutine, ExternalFuture, ExternalFutureState, TaskFuture, TaskFutureState, WaitFuture},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, PyException, RunError, RunResult, SimpleException},
    heap::{HEAP_ENTRY_SIZE, HeapData, HeapId, HeapObjectRead, HeapReadOutput},
    heap_traits::{DropGuard, DropWithContext},
    py_attrs::PyAttrs,
    types::PyTrait,
    value::Value,
};

/// Implementation of `asyncio.create_task(coro, *, name=None)`.
///
/// The wrapped coroutine is handed to the scheduler as a user task. An
/// external host future or wait future needs no scheduler task: each already
/// owns its own completion state, so this registers a [`Awaiter::UserTask`]
/// that completes the Python-visible task when it settles. A coroutine that is
/// already driving another task yields a task that fails on first access with
/// CPython's reuse error.
pub(crate) fn create_task(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let CreateTaskArgs { coro, name } = CreateTaskArgs::from_args(args, vm)?;
    // The name is heap-backed whenever the caller supplied a non-string value,
    // so every validation failure below must release it as well as `coro`.
    let mut args_guard = DropGuard::new((coro, name), vm);

    let start = {
        let ((coro, _), vm) = args_guard.as_parts();

        match coro.ref_id().map(|id| vm.heap.read(id)) {
            Some(HeapReadOutput::Coroutine(coro)) => TaskStart::Coroutine(coro),
            Some(HeapReadOutput::ExternalFuture(future)) => TaskStart::ExternalFuture(future),
            Some(HeapReadOutput::WaitFuture(wait)) => TaskStart::WaitFuture(wait),
            _ => {
                let rendered = coro.py_repr(vm)?;
                defer_drop!(rendered, vm);

                let text = value_to_string(rendered, vm)?;
                return Err(ExcType::type_error(format!("a coroutine was expected, got {text}")));
            }
        }
    };

    // CPython's running task is Task-1, so the first created task is Task-2.
    // Only a default name consumes a counter value, matching CPython.
    let name = {
        let ((_, name), vm) = args_guard.as_parts();
        match name {
            Some(Value::None) | None => vm.allocate_task_name(),
            Some(value) => value_to_string(value, vm)?,
        }
    };

    let ((coro, name_arg), vm) = args_guard.into_parts();
    // The task keeps the computed string, not the argument value.
    name_arg.drop_with(vm);
    let coro_id = coro
        .into_ref_id()
        .expect("validated create_task argument is heap-backed");

    let handle = vm
        .heap
        .allocate(HeapData::Task(Box::new(TaskFuture::new(None, coro_id, name))));

    match start {
        TaskStart::Coroutine(coro) => start_coroutine_task(vm, coro.id(), handle),
        TaskStart::ExternalFuture(future) => start_external_future_task(vm, &future, handle),
        TaskStart::WaitFuture(wait) => vm.start_wait_task(wait, handle)?,
    }

    Ok(Value::Ref(handle))
}

/// Typed access to the awaitable validated by `create_task`.
enum TaskStart<'h> {
    Coroutine(HeapObjectRead<'h, Coroutine>),
    ExternalFuture(HeapObjectRead<'h, ExternalFuture>),
    WaitFuture(HeapObjectRead<'h, WaitFuture>),
}

/// Task methods read the current state even when bound before the task finishes.
pub(crate) struct PyTaskImpl;

#[monty_macros::pyattrs]
impl<'heap> PyAttrs<'heap> for PyTaskImpl {
    type Receiver = HeapObjectRead<'heap, TaskFuture>;

    #[pymethod(Done)]
    fn done<'h>(task: &HeapObjectRead<'h, TaskFuture>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("Task.done", vm.heap)?;
        Ok(Value::Bool(task.get(vm.heap).is_done()))
    }

    #[pymethod(Cancelled)]
    fn cancelled(_: &HeapObjectRead<'_, TaskFuture>, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
        args.check_zero_args("Task.cancelled", vm.heap)?;
        // Monty never cancels a task, so every task it can produce reports
        // the same answer CPython gives a task that was not cancelled.
        Ok(Value::Bool(false))
    }

    #[pymethod(Cancel)]
    fn cancel<'h>(task: &HeapObjectRead<'h, TaskFuture>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let message = args.get_zero_one_arg("Task.cancel", vm.heap)?;
        message.drop_with(vm);

        // CPython refuses to cancel a finished task. Monty cannot stop a
        // pending one at all, and `False` would claim it had refused.
        if !task.get(vm.heap).is_done() {
            return Err(ExcType::not_implemented(
                "Task.cancel() is not implemented: Monty does not support cancelling tasks",
            )
            .into());
        }
        Ok(Value::Bool(false))
    }

    #[pymethod(GetName)]
    fn get_name<'h>(task: &HeapObjectRead<'h, TaskFuture>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("Task.get_name", vm.heap)?;
        let name = &task.get(vm.heap).name;
        vm.heap.tracker().check_allocation(name.len())?;
        Ok(Value::from_str(name.as_str(), vm.heap))
    }

    #[pymethod(SetName)]
    fn set_name<'h>(task: &HeapObjectRead<'h, TaskFuture>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let name = args.get_one_arg("Task.set_name", vm.heap)?;
        defer_drop!(name, vm);

        let name = value_to_string(name, vm)?;
        task.get_mut(vm.heap).name = name;

        Ok(Value::None)
    }

    #[pymethod(GetCoro)]
    fn get_coro<'h>(task: &HeapObjectRead<'h, TaskFuture>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("Task.get_coro", vm.heap)?;
        let id = task.get(vm.heap).coroutine_id;
        vm.heap.inc_ref(id);

        Ok(Value::Ref(id))
    }

    #[pymethod(Result)]
    fn result<'h>(task: &HeapObjectRead<'h, TaskFuture>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("Task.result", vm.heap)?;
        match &task.get(vm.heap).state {
            TaskFutureState::Pending => {
                Err(SimpleException::new_msg(ExcType::InvalidStateError, "Result is not set.").into())
            }
            TaskFutureState::Completed(value) => Ok(value.clone_with_heap(vm)),
            TaskFutureState::Failed(error) => {
                let exc = task.get(vm.heap).exception.as_ref().map(|v| v.clone_with_heap(vm.heap));
                Err(error.clone_without_instance().with_instance(exc))
            }
        }
    }

    #[pymethod(Exception)]
    fn exception<'h>(task: &HeapObjectRead<'h, TaskFuture>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("Task.exception", vm.heap)?;
        match &task.get(vm.heap).state {
            TaskFutureState::Pending => {
                Err(SimpleException::new_msg(ExcType::InvalidStateError, "Exception is not set.").into())
            }
            TaskFutureState::Completed(_) => Ok(Value::None),
            TaskFutureState::Failed(error) => {
                if let Some(exc) = &task.get(vm.heap).exception {
                    return Ok(exc.clone_with_heap(vm));
                }
                // The cached error and the exception object built from it
                // are alive together, so preflight both copies and the new
                // heap entry.
                vm.heap
                    .tracker()
                    .check_allocation(exception_value_allocation_size(error))?;
                let error = error.clone();
                Ok(exception_value(&error, vm))
                // drop-lint: ignore drop exception_private::RunError -- TODO: triage
            }
        }
    }
}

/// Queues a coroutine-backed task, or marks its handle failed when the
/// coroutine is already driving another scheduler task.
fn start_coroutine_task(vm: &mut VM<'_>, coro_id: HeapId, handle: HeapId) {
    if let Some(task_id) = vm.spawn_python_task(coro_id, handle) {
        let HeapReadOutput::Task(task) = vm.heap.read(handle) else {
            unreachable!("create_task allocated a non-task handle")
        };

        task.get_mut(vm.heap).task_id = Some(task_id);
    } else {
        vm.settle_task_handle(
            handle,
            TaskFutureState::Failed(ExcType::cannot_reuse_already_awaited_coroutine()),
        );
    }
}

/// Adopts a host future as the state source for a Python-visible task.
fn start_external_future_task<'h>(vm: &mut VM<'h>, future: &HeapObjectRead<'h, ExternalFuture>, handle: HeapId) {
    let state = match &future.get(vm.heap).state {
        ExternalFutureState::Pending { awaiter: None } => {
            let awaiter = Awaiter::user_task(handle, vm.heap);
            // drop-lint: ignore drop asyncio::ExternalFutureState -- `Pending { awaiter: None }` owns no refs.
            future.get_mut(vm.heap).state = ExternalFutureState::Pending { awaiter: Some(awaiter) };
            return;
        }
        ExternalFutureState::Pending { awaiter: Some(_) } => {
            TaskFutureState::Failed(ExcType::cannot_reuse_already_awaited_future())
        }
        ExternalFutureState::Resolved(value) => TaskFutureState::Completed(value.clone_with_heap(vm.heap)),
        ExternalFutureState::Failed(error) => TaskFutureState::Failed(error.clone()),
    };

    vm.settle_task_handle(handle, state);
}

/// `asyncio.create_task(coro, *, name=None)` — a Python `def`, so `coro`
/// binds positionally or by keyword and `name` is keyword-only.
#[derive(FromArgs)]
#[from_args(name = "create_task", style = def)]
struct CreateTaskArgs {
    coro: Value,
    #[from_args(kw_only, default)]
    name: Option<Value>,
}

/// Heap bytes `exception_value` needs for a cached error: the run-error copy,
/// the exception payload it materialises, and that exception's heap entry.
fn exception_value_allocation_size(error: &RunError) -> usize {
    let copies = match error {
        RunError::Exc(_) | RunError::UncatchableExc(_) => error.clone_allocation_size().saturating_mul(2),
        // A borrowed internal message costs nothing to clone, but `new_msg`
        // still allocates it for the exception argument.
        RunError::Internal(message) => error.clone_allocation_size().saturating_add(message.len()),
    };
    copies.saturating_add(HEAP_ENTRY_SIZE)
}

/// Materialises a task's cached [`RunError`] as a Python exception object for
/// `Task.exception()`. Internal errors have no exception payload, so they
/// surface as a `RuntimeError` carrying the internal message.
fn exception_value(error: &RunError, vm: &mut VM<'_>) -> Value {
    let exception = match error {
        RunError::Exc(raise) | RunError::UncatchableExc(raise) => PyException::from_simple_exception(&raise.exc, vm),
        RunError::Internal(message) => {
            PyException::from_simple_exception(&SimpleException::new_msg(ExcType::RuntimeError, message), vm)
        }
    };
    Value::allocate(exception, vm.heap)
}

/// Renders a value with `str()` and extracts the resulting text.
fn value_to_string(value: &Value, vm: &mut VM<'_>) -> RunResult<String> {
    let rendered = value.py_str(vm)?;
    defer_drop!(rendered, vm);
    let text = rendered.as_str(vm).unwrap_or_default();
    vm.heap.tracker().check_allocation(text.len())?;
    Ok(text.to_owned())
}
