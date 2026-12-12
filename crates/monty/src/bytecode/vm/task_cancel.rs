//! Cancellation delivery shared by public tasks, owned children and AnyIO scopes.

use super::{
    VM,
    scheduler::{InterruptedError, NativeCancellation},
};
use crate::{
    asyncio::{Awaiter, ExternalFutureState, TaskId},
    exception_private::{ExcType, ExcTypeExt, RunError},
    heap::{DropWithContext, HeapData, HeapId, HeapReadOutput},
    value::Value,
};

impl VM<'_> {
    /// Latch the first request. Protected cleanup and child drains keep their replies.
    pub(super) fn cancel_child_task(&mut self, id: TaskId, reason: &str) {
        let task = self.scheduler.get_task_mut(id);
        let cancel = task.native_cancel.get_or_insert_with(|| NativeCancellation {
            reason: reason.to_owned(),
            delivered: false,
            revoked: None,
            interrupted_error: None,
        });
        if task.native_protected || task.gather_protected || task.drain.is_some() {
            return;
        }
        if !cancel.delivered
            && let Some(wait) = self.scheduler.blocked_on(id)
        {
            // A forwarded public join stays attached until the target finishes cleanup.
            let forwarded = matches!(self.heap.get(wait), HeapData::ExternalFuture(f)
                if f.public_task.as_ref().and_then(|public| public.task).is_some_and(|target|
                    self.scheduler.public_gather_waits.get(&id).is_some_and(|waits| waits.contains(&target))));
            if !forwarded {
                let signal = self.task_cancel_signal(id, self.task_cancel_diagnostic(id));
                if let Some(call) = self.interrupt_wait(id, wait, signal) {
                    self.scheduler
                        .get_task_mut(id)
                        .native_cancel
                        .as_mut()
                        .expect("cancel latch")
                        .revoked = Some(call);
                }
            }
        }
        self.cancel_gather_externals(id, reason);
    }

    /// Direct external gather slots have no child task to signal.
    pub(super) fn cancel_gather_externals(&mut self, owner: TaskId, reason: &str) {
        let calls: Vec<_> = self
            .scheduler
            .gather_externals
            .iter()
            .filter_map(|(call, task)| (*task == owner).then_some(*call))
            .collect();
        for call in calls {
            self.scheduler.gather_externals.remove(&call);
            self.fail_future(call.raw(), ExcType::cancelled_error(reason));
        }
    }

    /// A parked VM can deliver to the main task without an active frame.
    pub(super) fn native_delivery(&mut self, diagnostic: Option<InterruptedError>) -> RunError {
        self.task_cancel_signal(self.scheduler.current_task_id().unwrap_or_default(), diagnostic)
    }

    /// Keep the exact signal so group exits can distinguish cancellation from a cleanup error.
    fn task_cancel_signal(&mut self, id: TaskId, diagnostic: Option<InterruptedError>) -> RunError {
        let task = self.scheduler.get_task_mut(id);
        let cancel = task.native_cancel.as_mut().expect("cancel latch");
        debug_assert!(!cancel.delivered);
        cancel.delivered = true;
        cancel.interrupted_error = diagnostic;
        let mut signal = ExcType::cancelled_error(&cancel.reason);
        signal.materialize_object(self.heap);
        if let RunError::Exc(error) = &signal {
            task.child_cancel_signal = error.object.as_ref().map(|value| value.clone_with_heap(self.heap));
        }
        signal
    }

    /// Revoke a reservation or pending join without consuming the child's outcome.
    pub(super) fn revoke_task_delivery(&mut self, task: TaskId) {
        self.cancel_queue_operation(task);
        self.scheduler
            .get_task_mut(task)
            .pending_join
            .take()
            .map(Value::Ref)
            .drop_with(self.heap);
    }

    /// Detach only this task's route. Return the revoked call ID for native late-reply handling.
    /// The caller decides whether the signal belongs to a task latch or a lexical scope.
    pub(super) fn interrupt_wait(&mut self, task: TaskId, wait: HeapId, signal: RunError) -> Option<u32> {
        self.revoke_task_delivery(task);
        if !self.detach_observer(wait, task) {
            match self.heap.read(wait) {
                HeapReadOutput::ExternalFuture(future) => {
                    let call = future.get(self.heap).call_id;
                    if self.scheduler.pending_external(call) == Some(wait) {
                        drop(future);
                        self.fail_future(call.raw(), signal);
                        return Some(call.raw());
                    }
                    let future = future.get_mut(self.heap);
                    if let Some(public) = &mut future.public_task {
                        public
                            .waiters
                            .retain(|a| !matches!(a, Awaiter::Task(id) if *id == task));
                    } else if let ExternalFutureState::Pending { awaiter } = &mut future.state {
                        awaiter.take().drop_with(self.heap);
                    }
                }
                HeapReadOutput::GatherFuture(gather) => {
                    let waiter = gather.fail(self.heap, &signal);
                    drop(gather);
                    waiter.drop_with(self.heap);
                }
                _ => unreachable!("blocked task must own a wait route"),
            }
        }
        self.deliver_awaiter_failure(Awaiter::Task(task), signal);
        None
    }
}
