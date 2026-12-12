//! Implementation of the `asyncio` module.
//!
//! Provides a minimal implementation of Python's `asyncio` module with:
//! - `run(coro)`: Runs a coroutine to completion, equivalent to `await coro`
//! - `gather(*awaitables)`: Collects coroutines for concurrent execution
//! - `sleep(delay, result=None)`: An awaitable governed by the session's `SleepMode`
//!
//! `create_task` and the `Task` methods live in the [`task`] submodule, and
//! `wait` lives in [`wait`]. The host acts as the event loop - Monty yields
//! control when tasks are blocked.

mod task;
mod wait;

use std::mem;

use monty_types::{OsFunctionCall, sleep_duration_saturating};
use num_traits::ToPrimitive;
pub(crate) use task::{cancel_reason, create_task, task_call_method, value_to_string};
pub(crate) use wait::wait;

use crate::{
    args::{ArgValues, FromArgs},
    asyncio::GatherFuture,
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::FrozenFunction,
    heap::{HeapData, HeapReader},
    heap_traits::DropGuard,
    intern::StaticStrings,
    modules::{
        ModuleFunctions,
        time::{HostSleep, host_sleep},
    },
    os_dispatch::{PostConversionEffect, SleepDestination},
    types::{
        Module, PyTrait, Type,
        str::{InlineStr, PyStr},
    },
    value::Value,
};

/// Async Functions.
#[monty_macros::explicit_discriminants(checksum = 0xfabd_a6a0_02ac_4684)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum AsyncioFunctions {
    Gather = 0,
    Run = 1,
    Sleep = 2,
    #[strum(serialize = "create_task")]
    CreateTask = 3,
    TaskGroup = 4,
    GroupCreateTask = 5,
    TaskDone = 6,
    TaskCancelled = 7,
    TaskCancel = 8,
    TaskResult = 9,
    TaskException = 10,
    NativeSpawn = 11,
    NativeScope = 12,
    NativeCancel = 13,
    NativeDrain = 14,
    NativeQueue = 15,
    NativeQueuePut = 16,
    NativeQueueGet = 17,
    Queue = 18,
    QueuePut = 19,
    QueueGet = 20,
    QueueSize = 21,
    QueueEmpty = 22,
    QueueFull = 23,
    QueueTaskDone = 24,
    QueueJoin = 25,
    Wait = 26,
    TaskGetName = 27,
    TaskSetName = 28,
    TaskGetCoro = 29,
}

/// Creates the `asyncio` module.
///
/// The module exposes `run`, `gather`, `sleep`, `create_task`, `wait`, `Task`,
/// `InvalidStateError` and the `wait` completion constants.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::Asyncio, vm.interns);
    module.set_attr(
        StaticStrings::CancelledError,
        Value::from(crate::types::Type::CancelledError),
        vm,
    );

    module.set_attr(
        StaticStrings::Gather,
        Value::ModuleFunction(ModuleFunctions::Asyncio(AsyncioFunctions::Gather)),
        vm,
    );
    module.set_attr(
        StaticStrings::Run,
        Value::ModuleFunction(ModuleFunctions::Asyncio(AsyncioFunctions::Run)),
        vm,
    );
    module.set_attr(
        StaticStrings::Sleep,
        Value::ModuleFunction(ModuleFunctions::Asyncio(AsyncioFunctions::Sleep)),
        vm,
    );
    module.set_attr(
        StaticStrings::Wait,
        Value::ModuleFunction(ModuleFunctions::Asyncio(AsyncioFunctions::Wait)),
        vm,
    );
    module.set_attr(StaticStrings::Task, Value::from(Type::Task), vm);
    module.set_attr(
        StaticStrings::InvalidStateError,
        Value::from(Type::InvalidStateError),
        vm,
    );
    module.set_attr(
        StaticStrings::FirstCompleted,
        Value::from_str("FIRST_COMPLETED", vm.heap),
        vm,
    );
    module.set_attr(
        StaticStrings::FirstException,
        Value::from_str("FIRST_EXCEPTION", vm.heap),
        vm,
    );
    module.set_attr(
        StaticStrings::AllCompleted,
        Value::from_str("ALL_COMPLETED", vm.heap),
        vm,
    );

    module.set_attr(
        StaticStrings::CreateTask,
        Value::ModuleFunction(ModuleFunctions::Asyncio(AsyncioFunctions::CreateTask)),
        vm,
    );

    module.set_attr(
        StaticStrings::TaskGroup,
        Value::ModuleFunction(ModuleFunctions::Asyncio(AsyncioFunctions::TaskGroup)),
        vm,
    );
    module.set_attr(
        StaticStrings::AsyncioQueue,
        Value::ModuleFunction(ModuleFunctions::Asyncio(AsyncioFunctions::Queue)),
        vm,
    );
    for (name, function) in [
        (StaticStrings::NativeScope, AsyncioFunctions::NativeScope),
        (StaticStrings::NativeSpawn, AsyncioFunctions::NativeSpawn),
        (StaticStrings::NativeCancel, AsyncioFunctions::NativeCancel),
        (StaticStrings::NativeDrain, AsyncioFunctions::NativeDrain),
        (StaticStrings::NativeQueue, AsyncioFunctions::NativeQueue),
        (StaticStrings::NativeQueuePut, AsyncioFunctions::NativeQueuePut),
        (StaticStrings::NativeQueueGet, AsyncioFunctions::NativeQueueGet),
    ] {
        module.set_attr(name, Value::ModuleFunction(ModuleFunctions::Asyncio(function)), vm);
    }
    module
}
pub(crate) fn call(vm: &mut VM<'_>, functions: AsyncioFunctions, args: ArgValues) -> RunResult<CallResult> {
    match functions {
        AsyncioFunctions::Queue => {
            let QueueArgs { maxsize } = QueueArgs::from_args(args, vm)?;
            defer_drop!(maxsize, vm);
            vm.new_public_queue(maxsize).map(CallResult::Value)
        }
        AsyncioFunctions::QueuePut => {
            let QueuePutArgs { queue, item } = QueuePutArgs::from_args(args, vm)?;
            defer_drop!(queue, vm);
            defer_drop!(item, vm);
            let operation = vm.new_queue_operation(queue, Some(item))?;
            vm.frozen_awaitable(FrozenFunction::QueueOperation, vec![operation], false)
                .map(CallResult::Value)
        }
        AsyncioFunctions::QueueGet => {
            let queue = args.get_one_arg("get", vm.heap)?;
            defer_drop!(queue, vm);
            let operation = vm.new_queue_operation(queue, None)?;
            vm.frozen_awaitable(FrozenFunction::QueueOperation, vec![operation], false)
                .map(CallResult::Value)
        }
        AsyncioFunctions::QueueTaskDone => {
            let queue = args.get_one_arg("task_done", vm.heap)?;
            defer_drop!(queue, vm);
            vm.queue_task_done(queue)?;
            Ok(CallResult::Value(Value::None))
        }
        AsyncioFunctions::QueueJoin => {
            let queue = args.get_one_arg("join", vm.heap)?;
            defer_drop!(queue, vm);
            let operation = vm.new_queue_join(queue)?;
            vm.frozen_awaitable(FrozenFunction::QueueOperation, vec![operation], false)
                .map(CallResult::Value)
        }
        AsyncioFunctions::QueueSize | AsyncioFunctions::QueueEmpty | AsyncioFunctions::QueueFull => {
            let queue = args.get_one_arg("Queue inspection", vm.heap)?;
            defer_drop!(queue, vm);
            let Value::Ref(id) = queue else {
                return Err(ExcType::type_error("Queue receiver required"));
            };
            let HeapData::ExternalFuture(future) = vm.heap.get(*id) else {
                return Err(ExcType::type_error("Queue receiver required"));
            };
            let queue = future
                .queue
                .as_ref()
                .ok_or_else(|| ExcType::type_error("Queue receiver required"))?;
            Ok(CallResult::Value(match functions {
                AsyncioFunctions::QueueSize => {
                    Value::Int(i64::try_from(queue.values.len()).expect("queue length fits i64"))
                }
                AsyncioFunctions::QueueEmpty => Value::Bool(queue.values.is_empty()),
                _ => Value::Bool(queue.capacity > 0 && queue.values.len() >= queue.capacity),
            }))
        }

        AsyncioFunctions::TaskGroup => {
            args.check_zero_args("TaskGroup", vm.heap)?;
            Ok(CallResult::Value(vm.new_task_group()))
        }
        AsyncioFunctions::GroupCreateTask => {
            let (group, coro) = args.get_two_args("create_task", vm.heap)?;
            defer_drop!(group, vm);
            defer_drop!(coro, vm);
            let Value::Ref(id) = group else {
                return Err(ExcType::type_error("TaskGroup receiver required"));
            };
            vm.group_create_task(*id, coro).map(CallResult::Value)
        }

        AsyncioFunctions::TaskGetName
        | AsyncioFunctions::TaskSetName
        | AsyncioFunctions::TaskGetCoro
        | AsyncioFunctions::TaskDone
        | AsyncioFunctions::TaskCancelled
        | AsyncioFunctions::TaskCancel
        | AsyncioFunctions::TaskResult
        | AsyncioFunctions::TaskException => {
            let (value, extra) = args.get_one_two_args("Task method", vm.heap)?;
            crate::defer_drop!(extra, vm);
            defer_drop!(value, vm);
            let Value::Ref(id) = value else {
                return Err(ExcType::type_error("Task method requires a Task receiver"));
            };
            if !matches!(vm.heap.get(*id), HeapData::ExternalFuture(future) if future.public_task.is_some()) {
                return Err(ExcType::type_error("Task method requires a Task receiver"));
            }
            let name = match functions {
                AsyncioFunctions::TaskGetName => "get_name",
                AsyncioFunctions::TaskSetName => "set_name",
                AsyncioFunctions::TaskGetCoro => "get_coro",
                AsyncioFunctions::TaskDone => "done",
                AsyncioFunctions::TaskCancelled => "cancelled",
                AsyncioFunctions::TaskCancel => "cancel",
                AsyncioFunctions::TaskResult => "result",
                _ => "exception",
            };
            vm.call_public_task(
                *id,
                &PyStr::Inline(InlineStr::new(name).expect("task method names fit inline")),
                extra
                    .as_ref()
                    .map_or(ArgValues::Empty, |v| ArgValues::One(v.clone_with_heap(vm.heap))),
            )
        }
        AsyncioFunctions::CreateTask => create_task(vm, args).map(CallResult::Value),
        AsyncioFunctions::Gather => gather(vm, args).map(CallResult::Value),
        AsyncioFunctions::Run => run(vm.heap, args),
        AsyncioFunctions::Sleep => sleep(vm, args),
        AsyncioFunctions::NativeQueue => {
            let capacity = args.get_one_arg("_queue", vm.heap)?;
            defer_drop!(capacity, vm);
            vm.new_guest_queue(capacity).map(CallResult::Value)
        }
        AsyncioFunctions::NativeQueueGet => {
            let queue = args.get_one_arg("_queue_get", vm.heap)?;
            defer_drop!(queue, vm);
            vm.new_queue_operation(queue, None).map(CallResult::Value)
        }
        AsyncioFunctions::NativeQueuePut => {
            let (queue, value) = args.get_two_args("_queue_put", vm.heap)?;
            defer_drop!(queue, vm);
            defer_drop!(value, vm);
            vm.new_queue_operation(queue, Some(value)).map(CallResult::Value)
        }
        AsyncioFunctions::NativeScope => {
            args.check_zero_args("_scope", vm.heap)?;
            vm.open_child_scope().map(|()| CallResult::Value(Value::None))
        }
        AsyncioFunctions::NativeSpawn => {
            let value = args.get_one_arg("_spawn", vm.heap)?;
            defer_drop!(value, vm);
            vm.spawn_owned_child(value).map(CallResult::Value)
        }
        AsyncioFunctions::NativeCancel => {
            let value = args.get_one_arg("_cancel", vm.heap)?;
            defer_drop!(value, vm);
            vm.cancel_owned_child(value, "guest")
                .map(|()| CallResult::Value(Value::None))
        }
        AsyncioFunctions::NativeDrain => {
            args.check_zero_args("_drain", vm.heap)?;
            vm.drain_owned_children().map(CallResult::Value)
        }
        AsyncioFunctions::Wait => wait(vm, args),
    }
}

/// Returns an awaitable producing `result`, retained by [`PostConversionEffect::SleepResult`].
/// Unlike CPython, waiting starts at the call. The host answers with a future
/// or inline; [`host_sleep`] determines the destination and delay.
/// `Zero` and zero-length system sleeps settle immediately. See `limitations/asyncio.md`.
fn sleep(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let SleepArgs { delay, result } = SleepArgs::from_args(args, vm)?;
    // `result` outlives `delay`: it moves into the awaitable once the delay is valid.
    let mut result_guard = DropGuard::new(result, vm);
    let delay = {
        let (_, vm) = result_guard.as_parts_mut();
        defer_drop!(delay, vm);
        let seconds = delay_seconds(delay, vm)?;
        // NaN is the one delay CPython refuses; the rest clamp.
        let delay = sleep_duration_saturating(seconds)
            .map_err(|_| ExcType::value_error("Invalid delay: NaN (not a number)"))?;
        host_sleep(vm, delay)
    };
    let (result, vm) = result_guard.into_parts();
    let call = match delay {
        Some(HostSleep::CallHost(delay)) => OsFunctionCall::AsyncSleep(delay),
        // Avoid a host round trip for a zero-length system sleep.
        Some(HostSleep::System(delay)) if !delay.is_zero() => OsFunctionCall::AsyncSystemSleep(delay),
        _ => return Ok(CallResult::Value(vm.settled_sleep(result))),
    };
    Ok(CallResult::OsCallWithEffect {
        call,
        effect: PostConversionEffect::SleepResult {
            result,
            destination: SleepDestination::Value,
        }
        .into(),
    })
}

/// `asyncio.sleep(delay, result=None)` — a pure-Python `def` in CPython, so
/// both parameters bind by keyword and neither is type-checked while binding.
#[derive(FromArgs)]
#[from_args(name = "sleep", style = def)]
struct SleepArgs {
    #[from_args(static_string = "Delay")]
    delay: Value,
    #[from_args(static_string = "Result", default = Value::None)]
    result: Value,
}

/// Reads `delay` as float seconds.
///
/// CPython never converts it: it compares `delay <= 0` and hands whatever is
/// left to the loop, so only real numbers work — an `__index__`-able class is
/// rejected here although `time.sleep()` accepts it — and a non-number fails as
/// an unsupported comparison rather than as a bad argument.
fn delay_seconds(delay: &Value, vm: &VM<'_>) -> RunResult<f64> {
    match delay {
        Value::Float(f) => Ok(*f),
        Value::Int(n) => Ok(*n as f64),
        Value::Bool(b) => Ok(f64::from(*b)),
        _ => match delay.as_long_int(vm) {
            Some(n) => Ok(n.to_f64().unwrap_or(f64::INFINITY)),
            None => Err(ExcType::type_error_ordering("<=", &delay.py_type_name(vm), "int")),
        },
    }
}

/// Implementation of `asyncio.run(coro)`.
///
/// Runs a single coroutine to completion with an explicit VM-owned shutdown boundary.
/// Accepts exactly one positional argument (the coroutine) and no keyword arguments.
///
/// Returns `CallResult::AwaitValue` so the VM executes `exec_get_awaitable` on
/// the value, which handles validation that it's actually a coroutine/awaitable.
fn run(heap: &mut HeapReader<'_>, args: ArgValues) -> RunResult<CallResult> {
    let coroutine = args.get_one_arg("asyncio.run", heap)?;
    Ok(CallResult::AwaitValue(coroutine))
}

/// Implementation of `asyncio.gather(*awaitables)`.
///
/// Collects awaitables for concurrent execution. Does NOT spawn tasks
/// immediately - just validates and stores the references. Tasks are spawned
/// when the returned `GatherFuture` is awaited (in the `Await` opcode handler).
///
/// # Behavior when awaited
///
/// 1. Each coroutine is spawned as a separate Task
/// 2. External futures are tracked for resolution by the host
/// 3. Nested gather and wait futures use the existing awaiter chains
/// 4. The current task blocks until all items complete
/// 5. Results are collected in order and returned as a list
/// 6. On any task failure the exception propagates; siblings keep running and
///    their later results are discarded (see `GatherFuture::fail`)
///
/// # Arguments
/// * `heap` - The heap for allocating the GatherFuture
/// * `args` - Variadic awaitable arguments
///
/// # Errors
/// Returns `TypeError` if any argument is not awaitable.
pub(crate) fn gather(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let GatherArgs {
        awaitables,
        return_exceptions,
    } = GatherArgs::from_args(args, vm)?;
    defer_drop_mut!(awaitables, vm);
    defer_drop!(return_exceptions, vm);
    let return_exceptions = return_exceptions.py_bool(vm)?;

    // Validate every argument before transferring any references to the gather,
    // so an invalid later argument needs no raw-HeapId rollback.
    for arg in awaitables.iter() {
        if !matches!(
            arg,
            Value::Ref(id)
                if matches!(
                    vm.heap.get(*id),
                    HeapData::Coroutine(_)
                        | HeapData::ExternalFuture(_)
                        | HeapData::GatherFuture(_)
                        | HeapData::Task(_)
                        | HeapData::WaitFuture(_)
                )
        ) {
            return Err(ExcType::type_error(
                "An asyncio.Future, a coroutine or an awaitable is required",
            ));
        }
    }

    // Keep the vector guarded through every fallible bridge compilation. Each
    // replacement transfers exactly one owned reference into a VM coroutine.
    for arg in awaitables.iter_mut() {
        if matches!(arg, Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::Generator(_))) {
            let continuation = mem::replace(arg, Value::None);
            *arg = vm.host_continuation_coroutine(continuation)?;
        }
    }

    let items = awaitables
        .drain(..)
        .map(|arg| arg.into_ref_id().expect("validated gather awaitable is heap-backed"))
        .collect();
    let mut gather_future = GatherFuture::new(items);
    gather_future.return_exceptions = return_exceptions;
    let id = vm.heap.allocate(HeapData::GatherFuture(Box::new(gather_future)));
    Ok(Value::Ref(id))
}

/// Bind the public keyword-only collection policy.
#[derive(FromArgs)]
#[from_args(name = "gather", style = def)]
struct GatherArgs {
    #[from_args(varargs)]
    awaitables: Vec<Value>,
    #[from_args(kw_only, default = Value::Bool(false))]
    return_exceptions: Value,
}

/// Public constructor supports the ordinary positional/keyword maxsize binding.
#[derive(FromArgs)]
#[from_args(name = "Queue", style = def)]
struct QueueArgs {
    #[from_args(static_string = "Maxsize", default = Value::Int(0))]
    maxsize: Value,
}

#[derive(FromArgs)]
#[from_args(name = "put", style = def)]
struct QueuePutArgs {
    #[from_args(pos_only)]
    queue: Value,
    item: Value,
}
