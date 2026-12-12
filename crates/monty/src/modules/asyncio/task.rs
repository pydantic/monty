//! Python-visible `asyncio.Task` construction and methods.
//!
//! [`create_task`] wraps a coroutine in a scheduler task or adopts a host
//! `ExternalFuture`; [`task_call_method`] serves the non-suspending `Task`
//! attributes. The rest of the `asyncio` surface lives in the parent module.

use crate::{
    args::{ArgValues, FromArgs},
    asyncio::{Awaiter, CoroutineState, ExternalFutureState, TaskFuture, TaskFutureState},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    heap::{HeapData, HeapId, HeapObjectRead, HeapReadOutput},
    heap_traits::{DropGuard, DropWithContext},
    intern::StaticStrings,
    types::{PyTrait, Type, str::PyStr},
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

        match coro {
            Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::Coroutine(_)) => TaskStart::Coroutine,
            Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::ExternalFuture(f) if f.public_task.is_none() && f.queue.is_none() && f.task_group.is_none() && f.cancel_scope.is_none()) => {
                TaskStart::ExternalFuture
            }
            Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::WaitFuture(_)) => TaskStart::WaitFuture,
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

    if matches!(start, TaskStart::Coroutine)
        && matches!(vm.heap.get(coro_id), HeapData::Coroutine(c) if c.state == CoroutineState::New)
        && !vm.task_claimed(coro_id)
    {
        let result = {
            let arg = Value::Ref(coro_id);
            let r = vm.spawn_named_task(&arg, name);
            arg.drop_with(vm);
            r
        };
        return result;
    }
    let handle = vm
        .heap
        .allocate(HeapData::Task(Box::new(TaskFuture::new(None, coro_id, name))));

    match start {
        TaskStart::Coroutine => vm.settle_task_handle(
            handle,
            TaskFutureState::Failed(ExcType::cannot_reuse_already_awaited_coroutine()),
        ),
        TaskStart::ExternalFuture => start_external_future_task(vm, coro_id, handle),
        TaskStart::WaitFuture => vm.start_wait_task(coro_id, handle)?,
    }

    Ok(Value::Ref(handle))
}

/// How `create_task` starts the supplied awaitable.
enum TaskStart {
    Coroutine,
    ExternalFuture,
    WaitFuture,
}

/// Serves `asyncio.Task` attributes that are plain Python values.
///
/// Methods that can run bytecode are not here: `Task` has none in the
/// supported subset. `result` and `exception` clone the cached record, while
/// pending access raises CPython's `InvalidStateError`.
pub(crate) fn task_call_method<'h>(
    task: &HeapObjectRead<'h, TaskFuture>,
    attr: &PyStr<'h>,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    let Some(name) = attr.static_string(vm) else {
        args.drop_with(vm);

        return Err(ExcType::attribute_error(Type::Task.name(), attr.as_str(vm)));
    };

    let value = match name {
        StaticStrings::Done => {
            args.check_zero_args("Task.done", vm.heap)?;
            Value::Bool(task.get(vm.heap).is_done())
        }
        StaticStrings::Cancelled => {
            args.check_zero_args("Task.cancelled", vm.heap)?;
            Value::Bool(
                matches!(&task.get(vm.heap).state,TaskFutureState::Failed(e) if e.is_catchable(ExcType::CancelledError)),
            )
        }
        StaticStrings::Cancel => {
            let reason = cancel_reason(args, vm)?;
            let pending = !task.get(vm.heap).is_done();
            if pending {
                vm.cancel_adopted_task(task.id(), task.get(vm.heap).coroutine_id, &reason);
            }
            Value::Bool(pending)
        }
        StaticStrings::GetName => {
            args.check_zero_args("Task.get_name", vm.heap)?;
            let name = &task.get(vm.heap).name;
            if let Err(error) = vm.heap.tracker().check_allocation(name.len()) {
                return Err(error.into());
            }
            Value::from_str(name.as_str(), vm.heap)
        }
        StaticStrings::SetName => {
            let name = args.get_one_arg("Task.set_name", vm.heap)?;
            defer_drop!(name, vm);

            let name = value_to_string(name, vm)?;
            task.get_mut(vm.heap).name = name;

            Value::None
        }
        StaticStrings::GetCoro => {
            args.check_zero_args("Task.get_coro", vm.heap)?;
            let id = task.get(vm.heap).coroutine_id;
            vm.heap.inc_ref(id);

            Value::Ref(id)
        }
        StaticStrings::Result => {
            args.check_zero_args("Task.result", vm.heap)?;
            match &task.get(vm.heap).state {
                TaskFutureState::Pending => {
                    return Err(SimpleException::new_msg(ExcType::InvalidStateError, "Result is not set.").into());
                }
                TaskFutureState::Completed(value) => value.clone_with_heap(vm),
                TaskFutureState::Failed(error) => {
                    vm.heap.tracker().check_allocation(error.clone_allocation_size())?;
                    return Err(error.clone_with_heap(vm.heap));
                }
            }
        }
        StaticStrings::Exception => {
            args.check_zero_args("Task.exception", vm.heap)?;
            match &task.get(vm.heap).state {
                TaskFutureState::Pending => {
                    return Err(SimpleException::new_msg(ExcType::InvalidStateError, "Exception is not set.").into());
                }
                TaskFutureState::Completed(_) => Value::None,
                TaskFutureState::Failed(error) => {
                    if let RunError::Exc(e) = error
                        && !error.is_catchable(ExcType::CancelledError)
                        && let Some(value) = &e.object
                    {
                        value.clone_with_heap(vm.heap)
                    } else {
                        return Err(error.clone_with_heap(vm.heap));
                    }
                }
            }
        }
        _ => {
            args.drop_with(vm);
            return Err(ExcType::attribute_error(Type::Task.name(), attr.as_str(vm)));
        }
    };
    Ok(CallResult::Value(value))
}

/// Adopts a host future as the state source for a Python-visible task.
fn start_external_future_task(vm: &mut VM<'_>, future_id: HeapId, handle: HeapId) {
    let start = match vm.heap.get(future_id) {
        HeapData::ExternalFuture(future) => match &future.state {
            ExternalFutureState::Pending { awaiter: None } => ExternalStart::Pending,
            ExternalFutureState::Pending { awaiter: Some(_) } => ExternalStart::Busy,
            ExternalFutureState::Resolved(value) => ExternalStart::Resolved(value.clone_with_heap(vm.heap)),
            ExternalFutureState::Failed(error) => ExternalStart::Failed(error.clone_with_heap(vm.heap)),
        },
        _ => unreachable!("create_task accepted a non-coroutine, non-future value"),
    };

    match start {
        ExternalStart::Pending => {
            let HeapReadOutput::ExternalFuture(future) = vm.heap.read(future_id) else {
                unreachable!("create_task's future disappeared")
            };

            let awaiter = Awaiter::user_task(handle, vm.heap);
            future.get_mut(vm.heap).state = ExternalFutureState::Pending { awaiter: Some(awaiter) };
        }
        ExternalStart::Busy => vm.settle_task_handle(
            handle,
            TaskFutureState::Failed(ExcType::cannot_reuse_already_awaited_future()),
        ),
        ExternalStart::Resolved(value) => vm.settle_task_handle(handle, TaskFutureState::Completed(value)),
        ExternalStart::Failed(error) => vm.settle_task_handle(handle, TaskFutureState::Failed(error)),
    }
}

/// How `create_task` starts a host-future-backed task.
enum ExternalStart {
    /// The future is pending with no awaiter.
    Pending,
    /// Somebody else already awaits the single-awaiter future.
    Busy,
    /// Already resolved; the new task starts completed with this value.
    Resolved(Value),
    /// Already failed; the new task starts failed with this error.
    Failed(RunError),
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

/// Both coroutine tasks and adopted futures accept `cancel(msg=None)`.
#[derive(FromArgs)]
#[from_args(name = "cancel", style = c_named, at_most_total)]
struct CancelArgs {
    #[from_args(default = Value::None)]
    msg: Value,
}

/// The fork stores a text reason in the cancellation latch.
pub(crate) fn cancel_reason(args: ArgValues, vm: &mut VM<'_>) -> RunResult<String> {
    let CancelArgs { msg: message } = CancelArgs::from_args(args, vm)?;
    defer_drop!(message, vm);
    if matches!(message, Value::None) {
        Ok("guest".to_owned())
    } else {
        value_to_string(message, vm)
    }
}

/// Renders a value with `str()` and extracts the resulting text.
pub(crate) fn value_to_string(value: &Value, vm: &mut VM<'_>) -> RunResult<String> {
    let rendered = value.py_str(vm)?;
    defer_drop!(rendered, vm);
    let text = rendered.as_str(vm).unwrap_or_default();
    vm.heap.tracker().check_allocation(text.len())?;
    Ok(text.to_owned())
}
