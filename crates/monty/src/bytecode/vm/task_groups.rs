//! Public structured groups over scheduler-owned Tasks, never private scope aliases.
use std::mem;

use super::{CallResult, VM};
use crate::{
    asyncio::{CallId, ExternalFuture, ExternalFutureState, TaskGroup, TaskGroupState, TaskId},
    exception_private::{ExcType, ExcTypeExt, ExceptionObject, ExceptionRaise, RunError, RunResult, SimpleException},
    heap::{DropWithContext, HeapData, HeapId, HeapReadOutput},
    types::Tuple,
    value::Value,
};

impl VM<'_> {
    /// Park the root's pending return while unfinished scheduler obligations
    /// logically cancel and drain. The authored return remains on its saved stack.
    pub(super) fn root_shutdown_return(&mut self) -> Option<RunResult<super::AwaitResult>> {
        if !self.at_run_frame() {
            return None;
        }
        let owner = self.scheduler.current_task_id().expect("run owner");
        if let Some(id) = self.scheduler.get_task_mut(owner).root_shutdown.take() {
            // The barrier wake pushed only a sentinel above the pending return.
            self.pop().drop_with(self);
            Value::Ref(id).drop_with(self);
            return None;
        }
        let mut children: Vec<_> = self.scheduler.run_tasks(owner).collect();
        if children.is_empty() && self.scheduler.run_externals(owner).next().is_none() {
            return None;
        }
        let id = self.new_task_barrier(Some(owner));
        self.scheduler.get_task_mut(owner).root_shutdown = Some(id);
        self.current_frame.ip = self.instruction_ip;
        self.scheduler.get_task_mut(owner).native_protected = true;
        self.scheduler.block_current_on(id, self.heap);
        children.sort_unstable();
        for child in children {
            if self.scheduler.task(child).is_some() {
                self.cancel_public_task(child);
            }
        }
        for call in self.scheduler.run_externals(owner).collect::<Vec<_>>() {
            self.fail_future(call.raw(), ExcType::cancelled_error("guest"));
        }
        self.finish_root_shutdown(owner);
        Some(self.switch_or_yield())
    }

    pub(super) fn root_error_needs_shutdown(&self) -> bool {
        self.at_run_frame()
            && self
                .scheduler
                .current_task()
                .is_some_and(|task| task.root_shutdown.is_none() && self.scheduler.run_pending(task.id))
    }

    fn at_run_frame(&self) -> bool {
        self.scheduler.current_task().is_some_and(|task| {
            task.run_frame == Some(self.suspended_frames.len())
                    // A genuine old producer already established this barrier.
                    // Its saved continuation is authoritative; do not infer a new
                    // boundary for older states which have no barrier at all.
                    || (task.run_frame.is_none() && task.root_shutdown.is_some())
        })
    }

    pub(super) fn leave_run_frame(&mut self) {
        if self.at_run_frame() {
            let owner = self.scheduler.current_task_id().expect("run owner");
            let task = self.scheduler.get_task_mut(owner);
            task.run_frame = None;
            task.anyio_run = 0;
            // Malformed manual __enter__ use must not retain scope history
            // after the owning run has ended. No authored cleanup runs here.
            let scopes = mem::take(&mut task.anyio_scopes);
            for scope in scopes {
                Value::Ref(scope).drop_with(self);
            }
        }
    }

    pub(super) fn root_error_shutdown(&mut self, error: RunError) -> RunResult<()> {
        let owner = self.scheduler.current_task_id().expect("run owner");
        self.scheduler.get_task_mut(owner).root_shutdown_error = Some(error);
        let result = self.root_shutdown_return().expect("root obligations");
        match result? {
            super::AwaitResult::Yield(_) => {
                self.save_task_context(owner);
                self.current_frame.park(self.module_code);
                self.scheduler.set_current_task(None);
            }
            super::AwaitResult::FramePushed | super::AwaitResult::ValueReady(_) => {}
        }
        Ok(())
    }

    pub(super) fn finish_root_shutdown(&mut self, owner: TaskId) {
        let Some(task) = self.scheduler.task(owner) else {
            return;
        };
        let Some(id) = task.root_shutdown else {
            return;
        };
        let pending = if task.run_frame.is_none() {
            !task.gather_children.is_empty() || self.scheduler.gather_externals.values().any(|t| *t == owner)
        } else {
            self.scheduler.run_pending(owner)
        };
        if pending {
            return;
        }
        if let Some(awaiter) = self.finish_task_barrier(id) {
            let result = if let Some(error) = self.scheduler.get_task_mut(owner).root_shutdown_error.take() {
                self.scheduler.get_task_mut(owner).root_shutdown.take();
                Value::Ref(id).drop_with(self);
                Err(error)
            } else {
                Ok(Value::None)
            };
            self.deliver_awaiter_result(Some(awaiter), result);
        }
    }

    pub(crate) fn new_task_group(&mut self, anyio: bool) -> Value {
        let mut future = ExternalFuture::new_pending(CallId::INTERNAL, None);
        future.task_group = Some(Box::new(TaskGroup {
            anyio,
            cancel_scope: None,
            cancel_suppressed: false,
            owner: None,
            state: TaskGroupState::Created,
            children: Vec::new(),
            body_error: None,
            interrupt: None,
            failure_pending: false,
            externals: Vec::new(),
            errors: Vec::new(),
        }));
        Value::Ref(self.heap.allocate(HeapData::ExternalFuture(Box::new(future))))
    }

    fn task_group(&self, id: HeapId) -> &TaskGroup {
        let HeapData::ExternalFuture(future) = self.heap.get(id) else {
            unreachable!()
        };
        future.task_group.as_ref().expect("group")
    }

    /// Shared preflight before an AnyIO callable or an asyncio coroutine is admitted.
    pub(crate) fn check_group_admission(&self, id: HeapId) -> RunResult<()> {
        let group = self.task_group(id);
        let scope_open = group.cancel_scope.is_none_or(|scope| {
            self.scheduler
                .current_task()
                .is_some_and(|task| task.anyio_scopes.contains(&scope))
        });
        if group.state != TaskGroupState::Active
            || group.failure_pending
            || group.owner != self.scheduler.current_task_id()
            || !scope_open
        {
            return Err(
                SimpleException::new_msg(ExcType::RuntimeError, "TaskGroup admission is closed or foreign").into(),
            );
        }
        Ok(())
    }

    pub(crate) fn group_create_task(&mut self, id: HeapId, coro: &Value) -> RunResult<Value> {
        self.check_group_admission(id)?;
        let scope = self.task_group(id).cancel_scope;
        let name = self.allocate_task_name();
        let (task, child) = self.spawn_task_handle(coro, name, Some(id))?;
        if let Some(scope) = scope {
            // A group child inherits the group's lexical ancestry, not temporary
            // scopes subsequently entered by its owner around start_soon.
            let scopes = &mut self.scheduler.get_task_mut(task).anyio_scopes;
            let end = scopes.iter().position(|id| *id == scope).expect("admitted group scope") + 1;
            let temporary = scopes.split_off(end);
            for id in temporary {
                Value::Ref(id).drop_with(self);
            }
        }
        self.retain_group_child(id, child);
        Ok(Value::Ref(child))
    }

    /// Keep the outcome until group exit, including an outside task joined by a failing body.
    fn retain_group_child(&mut self, id: HeapId, child: HeapId) {
        self.heap.inc_ref(child);
        let HeapReadOutput::ExternalFuture(future) = self.heap.read(id) else {
            unreachable!()
        };
        future
            .get_mut(self.heap)
            .task_group
            .as_mut()
            .expect("group")
            .children
            .push(child);
    }

    pub(super) fn task_group_context(&mut self, id: HeapId, mode: u8, exc: Option<HeapId>) -> RunResult<CallResult> {
        let owner = self.scheduler.current_task_id().expect("current task");
        let group = self.task_group(id);
        let internal = exc.is_some_and(|exc| {
            self.scheduler
                .current_task()
                .expect("owner")
                .groups
                .iter()
                .any(|id| matches!(self.task_group(*id).interrupt, Some(Value::Ref(signal)) if signal == exc))
        });
        let guest_cancel = exc.is_some_and(|exc| self.anyio_exception_cancelled(exc));
        let own_cancel = group
            .cancel_scope
            .is_some_and(|scope| self.anyio_scope_owns_exception(scope, exc));
        if mode == 0 && group.state != TaskGroupState::Created {
            return Err(SimpleException::new_msg(ExcType::RuntimeError, "TaskGroup has already been entered").into());
        }
        let new_scope = if mode == 0 && group.anyio {
            let scope = self.new_anyio_scope(false)?.into_ref_id().expect("scope carrier");
            match self.anyio_scope_context(scope, None, true) {
                Ok(result) => result.drop_with(self),
                Err(error) => {
                    Value::Ref(scope).drop_with(self);
                    return Err(error);
                }
            }
            Some(scope)
        } else {
            None
        };
        let HeapReadOutput::ExternalFuture(future) = self.heap.read(id) else {
            unreachable!()
        };
        let group = future.get_mut(self.heap).task_group.as_mut().expect("group");
        if mode == 0 {
            group.cancel_scope = new_scope;
            group.state = TaskGroupState::Active;
            group.owner = Some(owner);
            self.heap.inc_ref(id);
            self.scheduler.get_task_mut(owner).groups.push(id);
            self.heap.inc_ref(id);
            drop(future);
            let mut entry = ExternalFuture::new_pending(self.allocate_call_id(), None);
            entry.protected_group_entry = true;
            entry.state = ExternalFutureState::Resolved(Value::Ref(id));
            return Ok(CallResult::Value(Value::Ref(
                self.heap.allocate(HeapData::ExternalFuture(Box::new(entry))),
            )));
        }
        if group.owner != Some(owner) || group.state != TaskGroupState::Active {
            return Err(SimpleException::new_msg(ExcType::RuntimeError, "TaskGroup exit is closed or foreign").into());
        }
        group.state = TaskGroupState::Exiting;
        group.cancel_suppressed = own_cancel;
        // Our own interruption wakes the body but is not another user failure.
        let cancelled = matches!((&self.scheduler.get_task_mut(owner).child_cancel_signal, exc),
            (Some(Value::Ref(a)), Some(b)) if *a == b);
        let cancel = (exc.is_some() && !guest_cancel) || group.failure_pending;
        if let Some(exc) = exc.filter(|_| !internal && !cancelled && !guest_cancel) {
            group.body_error = Some(Value::Ref(exc));
            self.heap.inc_ref(exc);
        }
        drop(future);
        if cancel {
            self.cancel_group_children(id);
        }
        self.finish_task_groups(owner);
        self.heap.inc_ref(id);
        Ok(CallResult::Value(Value::Ref(id)))
    }

    fn cancel_group_children(&mut self, id: HeapId) {
        let tasks: Vec<_> = self
            .task_group(id)
            .children
            .iter()
            .filter_map(|child| self.public_task_target(*child))
            .collect();
        for task in tasks {
            self.cancel_public_task(task);
        }
    }

    pub(super) fn task_group_child_completed(&mut self, id: HeapId, failed: bool) {
        let HeapReadOutput::ExternalFuture(future) = self.heap.read(id) else {
            unreachable!()
        };
        let group = future.get_mut(self.heap).task_group.as_mut().expect("group");
        let owner = group.owner.expect("entered");
        let first = failed && !group.failure_pending;
        if failed {
            group.failure_pending = true;
        }
        let exiting = group.state == TaskGroupState::Exiting;
        drop(future);
        if first {
            self.cancel_group_children(id);
            if !exiting {
                self.interrupt_group_owner(id, owner);
            }
        }
        self.finish_task_groups(owner);
    }

    /// Borrow cancellation's proven waiter detachment, but do not install a host
    /// terminal latch or permanently close the parent's task admission.
    fn interrupt_group_owner(&mut self, id: HeapId, owner: TaskId) {
        // Protecting the owner's exit wait does not shield ordinary work in
        // groups entered inside this failing group. Only descendants participate;
        // a caught inner failure must leave unrelated outer children alone.
        let groups = self.scheduler.get_task_mut(owner).groups.clone();
        if let Some(index) = groups.iter().position(|group| *group == id) {
            for nested in &groups[index + 1..] {
                self.cancel_group_children(*nested);
            }
        }
        let task = self.scheduler.get_task_mut(owner);
        if task.native_cancel.is_some() || task.native_protected || task.gather_protected || task.drain.is_some() {
            return;
        }
        let Some(wait) = self.scheduler.blocked_on(owner) else {
            return;
        };
        let mut targets = Vec::new();
        let mut handles = Vec::new();
        // Only operands of this body wait participate, never unrelated outer tasks.
        for item in self.await_operands(wait) {
            if let Some(task) = self.public_task_target(item) {
                handles.push((item, task));
                targets.push(task);
            } else if let Some(task) = self.scheduler.coroutine_task(item) {
                targets.push(task);
            }
        }
        self.cancel_child_task(owner, "TaskGroup child failed");
        let task = self.scheduler.get_task_mut(owner);
        task.native_cancel.take();
        let signal = task.child_cancel_signal.take();
        let HeapReadOutput::ExternalFuture(future) = self.heap.read(id) else {
            unreachable!()
        };
        future.get_mut(self.heap).task_group.as_mut().expect("group").interrupt = signal;
        drop(future);
        for (handle, target) in handles {
            self.scheduler
                .public_gather_waits
                .entry(owner)
                .or_default()
                .push(target);
            if !self.task_group(id).children.contains(&handle) {
                self.retain_group_child(id, handle);
            }
        }
        for target in &targets {
            if !self.is_public_task(*target) {
                self.scheduler.get_task_mut(*target).group_parent = Some(id);
            }
            self.cancel_public_task_reason(*target, "TaskGroup child failed");
        }
        if !targets.is_empty() {
            let task = self.scheduler.get_task_mut(owner);
            task.group_body_waits = Some(targets);
            self.scheduler.hold_gather_error(owner);
            self.finish_child_drain(owner);
        }
    }

    /// Protected cleanup runs to its continuation before the pending group
    /// interruption can enter ordinary body exception routing.
    pub(super) fn pending_group_interrupt(&mut self) -> Option<RunError> {
        if self.in_cleanup_at(Some(self.instruction_ip)) {
            return None;
        }
        let id = self.scheduler.current_task()?.groups.iter().rev().copied().find(|id| {
            let group = self.task_group(*id);
            group.failure_pending && group.state == TaskGroupState::Active && group.interrupt.is_none()
        })?;
        let mut error = ExcType::cancelled_error("TaskGroup child failed");
        error.materialize_object(self.heap);
        if let RunError::Exc(error) = &error {
            let signal = error.object.as_ref().map(|v| v.clone_with_heap(self.heap));
            let HeapReadOutput::ExternalFuture(future) = self.heap.read(id) else {
                unreachable!()
            };
            future.get_mut(self.heap).task_group.as_mut().expect("group").interrupt = signal;
        }
        Some(error)
    }

    /// Complete innermost exits deterministically, retaining every non-cancellation
    /// outcome. ExceptionGroup / except* is not yet in the VM's exception model.
    pub(super) fn finish_task_groups(&mut self, owner: TaskId) {
        let Some(task) = self.scheduler.task(owner) else {
            return;
        };
        let groups = task.groups.clone();
        for id in groups.into_iter().rev() {
            let HeapReadOutput::ExternalFuture(future) = self.heap.read(id) else {
                unreachable!()
            };
            let group = future.get(self.heap).task_group.as_ref().expect("group");
            if group.state != TaskGroupState::Exiting {
                continue;
            }
            if group
                .children
                .iter()
                .any(|child| self.public_task_target(*child).is_some())
            {
                continue;
            }
            if self.scheduler.group_has_tasks(id)
                || group
                    .externals
                    .iter()
                    .any(|call| self.scheduler.gather_externals.contains_key(call))
            {
                continue;
            }
            let group = future.get_mut(self.heap).task_group.as_mut().expect("group");
            let scope = group.cancel_scope;
            let suppressed = group.cancel_suppressed;
            group.state = TaskGroupState::Finished;
            let body = group.body_error.take();
            let interrupt = group.interrupt.take();
            let children = mem::take(&mut group.children);
            let mut errors = mem::take(&mut group.errors);
            interrupt.drop_with(self.heap);
            for child in children {
                let HeapData::ExternalFuture(f) = self.heap.get(child) else {
                    unreachable!()
                };
                if !f.public_task.as_ref().expect("Task").cancelled
                    && let ExternalFutureState::Failed(RunError::Exc(error)) = &f.state
                    && let Some(value) = &error.object
                {
                    errors.push(value.clone_with_heap(self.heap));
                }
                Value::Ref(child).drop_with(self);
            }
            // A real body cancellation is re-raised by async-with when no child
            // fails. With failures it is retained as well; cancellation typing
            // uses the public asyncio.CancelledError type.
            errors.extend(body);
            if let Some(scope) = scope {
                let exc = if suppressed {
                    self.anyio_scope_signal_id(scope)
                } else {
                    None
                };
                if let Err(mut error) = self.exit_anyio_scope(owner, scope, exc) {
                    // Guest dunder misuse must remain a guest error, never a
                    // Rust panic; preserve it alongside actual child/body errors.
                    error.materialize_object(self.heap);
                    let RunError::Exc(mut error) = error else {
                        unreachable!("scope protocol error")
                    };
                    errors.push(error.object.take().expect("materialized scope protocol error"));
                }
            }
            let result = if errors.is_empty() {
                Ok(Value::Bool(suppressed))
            } else {
                // The public exception boundary exports metadata, not guest
                // argument graphs. Preserve every failure there as well as in
                // the exact, inspectable guest tuple; never choose one error.
                let summaries: Vec<_> = errors
                    .iter()
                    .map(|value| {
                        let Value::Ref(id) = value else {
                            unreachable!("exception object")
                        };
                        let HeapData::Exception(error) = self.heap.get(*id) else {
                            unreachable!("exception object")
                        };
                        error.simple.to_string()
                    })
                    .collect();
                let exceptions = Tuple::allocate(errors.into_iter().collect(), self.heap);
                let args = Tuple::allocate(smallvec::smallvec![exceptions], self.heap);
                let simple = SimpleException::new_msg(
                    ExcType::RuntimeError,
                    format!(
                        "unhandled errors in a TaskGroup (ExceptionGroup unsupported): {}",
                        summaries.join("; ")
                    ),
                );
                let mut raised = ExceptionRaise::from(simple.clone());
                raised.object = Some(Value::Ref(self.heap.allocate(HeapData::Exception(Box::new(
                    ExceptionObject {
                        simple,
                        args: Some(args),
                        chain: None,
                    },
                )))));
                Err(RunError::Exc(raised))
            };
            drop(future);
            let awaiter = self.settle_task_future(id, &result);
            let roots = &mut self.scheduler.get_task_mut(owner).groups;
            roots.retain(|root| *root != id);
            Value::Ref(id).drop_with(self);
            self.deliver_awaiter_result(awaiter, result);
        }
    }
}
