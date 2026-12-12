//! Experimental task-owned children. Scheduling stays in Scheduler; futures own outcomes.
use std::mem;

#[cfg(test)]
use super::scheduler::GatherErrorDelivery;
use super::{AwaitResult, VM};
use crate::{
    asyncio::{Awaiter, CallId, ChildIdentity, ExternalFuture, ExternalFutureState, TaskId},
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{DropWithContext, HeapData, HeapId, HeapReadOutput},
    types::List,
    value::Value,
};

impl VM<'_> {
    pub(crate) fn open_child_scope(&mut self) -> RunResult<()> {
        let owner = self.scheduler.current_task_id().expect("current task");
        let host_cancelled = self.native_cancel_reason().is_some();
        let task = self.scheduler.get_task_mut(owner);
        if host_cancelled || task.scope_open || task.drain.is_some() || task.native_cancel.is_some() {
            return Err(ExcType::value_error("nested or cancelled child scope is not supported"));
        }
        task.scope_token.take().drop_with(self.heap);
        task.scope_token = Some(Value::Ref(self.heap.allocate(HeapData::List(List::new(Vec::new())))));
        task.scope_open = true;
        Ok(())
    }

    pub(crate) fn spawn_owned_child(&mut self, value: &Value) -> RunResult<Value> {
        let owner = self.scheduler.current_task_id().expect("current task");
        let host_cancelled = self.native_cancel_reason().is_some();
        let task = self.scheduler.get_task_mut(owner);
        if host_cancelled || !task.scope_open || task.drain.is_some() || task.native_cancel.is_some() {
            return Err(ExcType::value_error("child admission is closed"));
        }
        let Some(Value::Ref(scope)) = task.scope_token.as_ref() else {
            unreachable!()
        };
        let scope = *scope;
        let Value::Ref(coroutine) = value else {
            return Err(ExcType::type_error("_spawn requires an ordinary coroutine binding"));
        };
        let task = self.spawn_child_task(*coroutine, "_spawn requires a new ordinary coroutine binding")?;
        self.heap.inc_ref(scope);
        let mut future = ExternalFuture::new_pending(CallId::INTERNAL, Some(Value::Ref(scope)));
        future.child = Some(ChildIdentity {
            owner,
            scope,
            task: Some(task),
            consumed: false,
            cancelled: false,
        });
        let id = self.heap.allocate(HeapData::ExternalFuture(Box::new(future)));
        // Three owners: caller's Value, parent's scope root, live child's result root.
        self.heap.inc_ref(id);
        self.heap.inc_ref(id);
        self.scheduler.get_task_mut(owner).children.push(id);
        self.scheduler.get_task_mut(task).child_result = Some(id);
        self.scheduler.get_task_mut(task).lifetime_parent = Some(owner);
        Ok(Value::Ref(id))
    }

    /// Both join and cancellation require the original owner and the same scope generation.
    fn check_child_owner(&self, child: &ChildIdentity) -> RunResult<()> {
        if self.scheduler.current_task_id() == Some(child.owner)
            && matches!(self.scheduler.current_task().and_then(|t| t.scope_token.as_ref()),
                Some(Value::Ref(scope)) if *scope == child.scope)
        {
            Ok(())
        } else {
            Err(ExcType::value_error("foreign child handle"))
        }
    }

    /// Cancelling a completed owned handle is a no-op.
    pub(crate) fn cancel_owned_child(&mut self, value: &Value, reason: &str) -> RunResult<()> {
        let child = match value {
            Value::Ref(id) => match self.heap.get(*id) {
                HeapData::ExternalFuture(future) => future.child.as_ref(),
                _ => None,
            },
            _ => None,
        }
        .ok_or_else(|| ExcType::value_error("unknown child handle"))?;
        self.check_child_owner(child)?;
        if let Some(task) = child.task {
            self.cancel_owned_subtree(task, reason);
        }
        Ok(())
    }

    /// Logical cancellation follows lifetime links even after gather first-error
    /// delivery. Detach parent routes before signalling descendants.
    fn cancel_owned_subtree(&mut self, root: TaskId, reason: &str) {
        for id in self.scheduler.owned_subtree(root, self.heap) {
            self.cancel_child_task(id, reason);
        }
    }

    /// Register a join; consumption happens only when execution receives its outcome.
    pub(super) fn prepare_child_join(&mut self, id: HeapId, awaiter: &Awaiter) -> RunResult<()> {
        let HeapData::ExternalFuture(future) = self.heap.get(id) else {
            unreachable!()
        };
        let Some(child) = &future.child else { return Ok(()) };
        self.check_child_owner(child)?;
        let owner = child.owner;
        if !matches!(awaiter, Awaiter::Task(task) if *task == owner) {
            return Err(ExcType::value_error("foreign child handle"));
        }
        if matches!(future.state, ExternalFutureState::Pending { .. }) {
            if self.scheduler.get_task_mut(owner).pending_join.is_some() {
                return Err(ExcType::value_error("join already pending"));
            }
            self.heap.inc_ref(id);
            self.scheduler.get_task_mut(owner).pending_join = Some(id);
        } else {
            self.consume_child(id, owner);
        }
        Ok(())
    }

    pub(super) fn consume_child_delivery(&mut self, task: TaskId) {
        if let Some(id) = self.scheduler.get_task_mut(task).pending_join.take() {
            self.consume_child(id, task);
            Value::Ref(id).drop_with(self);
        }
    }

    fn consume_child(&mut self, id: HeapId, owner: TaskId) {
        let HeapReadOutput::ExternalFuture(future) = self.heap.read(id) else {
            unreachable!()
        };
        future.get_mut(self.heap).child.as_mut().expect("child").consumed = true;
        drop(future);
        self.release_child_scope_root(id, owner);
    }

    fn release_child_scope_root(&mut self, id: HeapId, owner: TaskId) {
        let children = &mut self.scheduler.get_task_mut(owner).children;
        if let Some(index) = children.iter().position(|child| *child == id) {
            children.remove(index);
            Value::Ref(id).drop_with(self);
        }
    }

    /// Close admission, cancel children in spawn order, then await all cleanup.
    /// The result contains unconsumed ordinary exception objects, in spawn order.
    pub(crate) fn drain_owned_children(&mut self) -> RunResult<Value> {
        let owner = self.scheduler.current_task_id().expect("current task");
        let task = self.scheduler.get_task_mut(owner);
        if !task.scope_open || task.drain.is_some() {
            return Err(ExcType::value_error("scope drain already pending"));
        }
        let id = self.new_task_barrier(None);
        let task = self.scheduler.get_task_mut(owner);
        task.drain = Some(id);
        task.scope_open = false;
        let children: Vec<_> = task.live_children(self.heap).collect();
        for child in children {
            self.cancel_owned_subtree(child, "scope-exit");
        }
        let gathered = self.scheduler.get_task_mut(owner).gather_children.clone();
        for task in gathered {
            self.cancel_owned_subtree(task, "scope-exit");
        }
        self.cancel_gather_externals(owner, "scope-exit");
        self.heap.inc_ref(id);
        self.finish_child_drain(owner);
        Ok(Value::Ref(id))
    }

    pub(super) fn complete_owned_child(&mut self, mut result: RunResult<Value>) -> RunResult<AwaitResult> {
        let task = self.scheduler.current_task_id().expect("child task");
        let record = self.scheduler.get_task_mut(task);
        let id = record.child_result.take().expect("owned child result");
        // Terminal cancelled even if guest caught the one delivery and returned.
        let cancelled = record.native_cancel.is_some()
            && match &result {
                Ok(_) => true,
                Err(RunError::Exc(error)) => {
                    matches!((&record.child_cancel_signal, &error.object), (Some(Value::Ref(a)), Some(Value::Ref(b))) if a == b)
                }
                Err(_) => false,
            };
        if let Some(cancel) = &record.native_cancel
            && let Ok(value) = result
        {
            value.drop_with(self.heap);
            result = Err(ExcType::cancelled_error(&cancel.reason));
        }
        let HeapReadOutput::ExternalFuture(future) = self.heap.read(id) else {
            unreachable!()
        };
        let child = future.get_mut(self.heap).child.as_mut().expect("child");
        child.task = None;
        child.cancelled = cancelled;
        let owner = child.owner;
        // Older direct-owned snapshots predate the general lifetime backlink.
        self.scheduler.get_task_mut(task).lifetime_parent = Some(owner);
        if let Err(error) = &mut result {
            error.materialize_object(self.heap);
        }
        drop(future);
        let awaiter = self.settle_task_future(id, &result);
        // Successful/cancelled completions carry no unconsumed error obligation.
        // Their handles retain outcomes; the scope needs no completed history.
        if result.is_ok() || cancelled {
            self.release_child_scope_root(id, owner);
        }
        Value::Ref(id).drop_with(self);
        self.scheduler.transfer_gather_lifetime(task);
        self.cleanup_current_task();
        self.scheduler.cancel_task(task, self.heap);
        let delivery = self.deliver_awaiter_result(awaiter, result);
        self.finish_child_drain(owner);
        if self.resume_after_task_exit(delivery)? {
            Ok(AwaitResult::FramePushed)
        } else {
            Ok(AwaitResult::Yield(self.scheduler.pending_call_ids()))
        }
    }

    pub(super) fn finish_child_drain(&mut self, owner: TaskId) {
        self.finish_root_shutdown(owner);
        self.finish_ordinary_cleanup(owner);
        self.finish_task_groups(owner);
        self.scheduler.finish_gather_barrier(owner);
        let task = self.scheduler.task(owner).expect("drain owner");
        if task.drain.is_none()
            || !task.gather_children.is_empty()
            || self.scheduler.has_gather_waiters(owner)
            || task.live_children(self.heap).next().is_some()
        {
            return;
        }
        let task = self.scheduler.get_task_mut(owner);
        let id = task.drain.take().expect("drain");
        let children = mem::take(&mut task.children);
        let mut errors = mem::take(&mut task.gather_errors);
        for child in children {
            let HeapData::ExternalFuture(future) = self.heap.get(child) else {
                unreachable!()
            };
            if let ExternalFutureState::Failed(RunError::Exc(error)) = &future.state {
                // Scope-exit cancellation is expected; ordinary failures remain visible.
                if !future.child.as_ref().expect("child").cancelled
                    && let Some(object) = &error.object
                {
                    errors.push(object.clone_with_heap(self.heap));
                }
            }
            Value::Ref(child).drop_with(self);
        }
        let result = Ok(Value::Ref(self.heap.allocate(HeapData::List(List::new(errors)))));
        let awaiter = self.settle_task_future(id, &result);
        Value::Ref(id).drop_with(self);
        self.deliver_awaiter_result(awaiter, result);
    }
}

#[cfg(test)]
impl VM<'_> {
    /// Exercise cancellation after a gather wakes its owner but before delivery.
    pub(crate) fn ownership_probe_gather_delivery(&mut self, cancel: bool) {
        let (task, gather) = self
            .scheduler
            .owned_task_tree(self.heap)
            .into_iter()
            .find_map(|task| {
                let wait = self.scheduler.blocked_on(task)?;
                matches!(self.heap.get(wait), HeapData::GatherFuture(_)).then_some((task, wait))
            })
            .expect("parked gather");
        self.heap.inc_ref(gather);
        let route = Awaiter::GatherSlot { gather, source: gather };
        assert_eq!(
            self.deliver_awaiter_result(Some(route), Err(ExcType::value_error("undelivered-gather"))),
            Some(task)
        );
        assert_eq!(
            self.scheduler.get_task_mut(task).pending_gather_error,
            GatherErrorDelivery::Pending
        );
        assert!(self.scheduler.get_task_mut(task).gather_errors.is_empty());
        if cancel {
            self.cancel_child_task(task, "guest");
        }
        self.scheduler.remove_from_ready_queue(task);
        let error = self.activate_task(task).expect_err("queued error or cancellation");
        error.drop_with(self);
        assert_eq!(
            self.scheduler.get_task_mut(task).pending_gather_error,
            GatherErrorDelivery::None
        );
        assert_eq!(
            self.scheduler.get_task_mut(task).gather_errors.len(),
            usize::from(cancel)
        );
        eprintln!(
            "gather wake consumed=false; cancelled-before-delivery={cancel}; retained={}",
            usize::from(cancel)
        );
    }

    /// Probe the wake/delivery gap with a real suspended join, then abandon it.
    pub(crate) fn ownership_probe_join_delivery(&mut self) {
        let owner = TaskId::default();
        let id = self.scheduler.get_task_mut(owner).pending_join.expect("pending join");
        let delivered = self.deliver_awaiter_result(Some(Awaiter::Task(owner)), Err(ExcType::value_error("probe")));
        assert_eq!(delivered, Some(owner));
        let HeapData::ExternalFuture(future) = self.heap.get(id) else {
            unreachable!()
        };
        assert!(!future.child.as_ref().unwrap().consumed, "wake is not delivery");
        self.scheduler.remove_from_ready_queue(owner);
        let error = self.activate_task(owner).expect_err("join must deliver the error");
        error.drop_with(self);
        let HeapData::ExternalFuture(future) = self.heap.get(id) else {
            unreachable!()
        };
        assert!(future.child.as_ref().unwrap().consumed, "selected join receives error");
        assert!(!self.scheduler.get_task_mut(owner).children.contains(&id));
        eprintln!("owned-child wake consumed=false; delivered consumed=true; scope root removed");
    }
}
