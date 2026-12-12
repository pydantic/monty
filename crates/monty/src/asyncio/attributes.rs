//! Public async objects share a snapshot representation with external futures.
//! Resolve methods once for both the direct-call opcode and extracted bound methods.

use super::{ExternalFuture, TaskFuture};
use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropWithContext, HeapObjectRead},
    modules::{
        ModuleFunctions,
        anyio::AnyioFunctions,
        asyncio::{AsyncioFunctions, task_call_method},
    },
    types::{Type, bind_method, str::PyStr},
    value::Value,
};

/// Coroutine tasks and tasks that adopt an existing wait or host call expose
/// the same methods, but their outcomes live in different heap records.
fn task_method(name: &str) -> Option<AsyncioFunctions> {
    Some(match name {
        "get_name" => AsyncioFunctions::TaskGetName,
        "set_name" => AsyncioFunctions::TaskSetName,
        "get_coro" => AsyncioFunctions::TaskGetCoro,
        "done" => AsyncioFunctions::TaskDone,
        "cancelled" => AsyncioFunctions::TaskCancelled,
        "cancel" => AsyncioFunctions::TaskCancel,
        "result" => AsyncioFunctions::TaskResult,
        "exception" => AsyncioFunctions::TaskException,
        _ => return None,
    })
}

impl<'h> HeapObjectRead<'h, TaskFuture> {
    pub(crate) fn get_task_attr(&self, vm: &VM<'h>, attr: &PyStr<'h>) -> Option<CallResult> {
        let function = ModuleFunctions::Asyncio(task_method(attr.as_str(vm))?);
        Some(CallResult::Value(bind_method(
            &Value::ModuleFunction(function),
            self.id(),
            vm,
        )))
    }

    pub(crate) fn call_task_attr(&self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        let Some(method) = task_method(attr.as_str(vm)) else {
            args.drop_with(vm);
            return Err(ExcType::attribute_error(Type::Task.name(), attr.as_str(vm)));
        };
        task_call_method(self, method, args, vm)
    }
}

impl ExternalFuture {
    /// A miss reports the Python receiver name. Private queues and host futures
    /// must never acquire the public methods merely by sharing a heap variant.
    fn public_method(&self, name: &str) -> Result<ModuleFunctions, &'static str> {
        if self.public_task.is_some() {
            return task_method(name).map(ModuleFunctions::Asyncio).ok_or("Task");
        }
        if self.queue.as_ref().is_some_and(|q| q.public_maxsize.is_some()) {
            return Ok(ModuleFunctions::Asyncio(match name {
                "put" => AsyncioFunctions::QueuePut,
                "get" => AsyncioFunctions::QueueGet,
                "qsize" => AsyncioFunctions::QueueSize,
                "empty" => AsyncioFunctions::QueueEmpty,
                "full" => AsyncioFunctions::QueueFull,
                "task_done" => AsyncioFunctions::QueueTaskDone,
                "join" => AsyncioFunctions::QueueJoin,
                _ => return Err("Queue"),
            }));
        }
        if let Some(group) = &self.task_group {
            return match (group.anyio, name) {
                (true, "start_soon") => Ok(ModuleFunctions::Anyio(AnyioFunctions::StartSoon)),
                (false, "create_task") => Ok(ModuleFunctions::Asyncio(AsyncioFunctions::GroupCreateTask)),
                _ => Err("TaskGroup"),
            };
        }
        if self.cancel_scope.is_some() {
            return Ok(ModuleFunctions::Anyio(match name {
                "cancel" => AnyioFunctions::ScopeCancel,
                "__enter__" => AnyioFunctions::ScopeEnter,
                "__exit__" => AnyioFunctions::ScopeExit,
                _ => return Err("CancelScope"),
            }));
        }
        Err(Type::Coroutine.name())
    }
}

impl<'h> HeapObjectRead<'h, ExternalFuture> {
    /// Inspect live properties or capture the receiver for a subsequent call.
    pub(crate) fn get_async_attr(&self, vm: &VM<'h>, attr: &PyStr<'h>) -> Option<CallResult> {
        let future = self.get(vm.heap);
        let name = attr.as_str(vm);
        let value = match name {
            "maxsize" => Value::Int(future.queue.as_ref()?.public_maxsize?),
            "cancel_scope" => {
                let scope = future.task_group.as_ref().filter(|group| group.anyio)?.cancel_scope?;
                vm.heap.inc_ref(scope);
                Value::Ref(scope)
            }
            "cancel_called" => Value::Bool(future.cancel_scope.as_ref()?.cancel_called),
            "cancelled_caught" => Value::Bool(future.cancel_scope.as_ref()?.cancelled_caught),
            "shield" => Value::Bool(future.cancel_scope.as_ref()?.shield),
            _ => bind_method(&Value::ModuleFunction(future.public_method(name).ok()?), self.id(), vm),
        };
        Some(CallResult::Value(value))
    }

    /// Avoid allocating a bound method when the receiver is already on the stack.
    pub(crate) fn call_async_attr(&self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        let name = attr.as_str(vm);
        let function = match self.get(vm.heap).public_method(name) {
            Ok(function) => function,
            Err(receiver) => {
                let error = ExcType::attribute_error(receiver, name);
                args.drop_with(vm);
                return Err(error);
            }
        };
        // Task methods take an explicit receiver. Avoid building and splitting a
        // positional vector for a direct keyword call such as task.cancel(msg=...).
        if let ModuleFunctions::Asyncio(method) = function
            && self.get(vm.heap).public_task.is_some()
        {
            return vm.call_public_task(self.id(), method, args);
        }
        vm.heap.inc_ref(self.id());
        function.call(vm, args.prepend(Value::Ref(self.id())))
    }
}
