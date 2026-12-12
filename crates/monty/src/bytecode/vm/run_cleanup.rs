//! Admission-scoped barriers before authored cleanup; public Tasks remain run-owned.
use super::{AwaitResult, VM, scheduler::CleanupLifetime};
use crate::{
    asyncio::TaskId,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    value::Value,
};

impl VM<'_> {
    /// A first-error gather may leave live continuations while its caller recovers.
    /// Recovery remains ordinary code. Entering that frame's cleanup closes these
    /// directly admitted obligations: cancel, then drain, before its first instruction.
    /// Transferred descendants retain their established normal-wait contract.
    /// Recovery before entry can satisfy dependencies on ordinary parent body code.
    pub(super) fn ordinary_cleanup_barrier(&mut self) -> Option<RunResult<AwaitResult>> {
        let owner = self.scheduler.current_task_id()?;
        let depth = self.suspended_frames.len();
        let task = self.scheduler.get_task_mut(owner);
        if task.cleanup_shutdown_frame == Some(depth) {
            let id = task.cleanup_shutdown.take().expect("cleanup barrier");
            task.cleanup_shutdown_frame = None;
            self.pop().drop_with(self);
            Value::Ref(id).drop_with(self);
            return None;
        }
        if !self
            .current_frame
            .code
            .native_cleanup_entries
            .contains(&u32::try_from(self.instruction_ip).expect("instruction offset"))
        {
            return None;
        }
        let children: Vec<_> = self.cleanup_children(owner, Some(depth)).collect();
        let calls: Vec<_> = self
            .scheduler
            .cleanup_calls(owner)
            .filter_map(|(call, frame)| (frame == depth).then_some(call))
            .collect();
        if children.is_empty() && calls.is_empty() {
            return None;
        }
        let id = self.new_task_barrier(Some(owner));
        let task = self.scheduler.get_task_mut(owner);
        task.cleanup_shutdown = Some(id);
        task.cleanup_shutdown_frame = Some(depth);
        task.native_protected = true;
        self.scheduler.block_current_on(id, self.heap);
        for child in children {
            if self.scheduler.task(child).expect("live child").cleanup_transferred == CleanupLifetime::Admitted {
                self.cancel_public_task_reason(child, "cleanup-exit");
            }
        }
        for call in calls {
            self.fail_future(call.raw(), ExcType::value_error("cleanup-exit"));
        }
        self.finish_ordinary_cleanup(owner);
        Some(self.switch_or_yield())
    }

    /// Move unfinished obligations with their synchronous/awaited caller when a
    /// helper returns. A deeper helper's cleanup does not own its caller's work.
    pub(super) fn leave_cleanup_frame(&mut self) {
        let Some(owner) = self.scheduler.current_task_id() else {
            return;
        };
        let depth = self.suspended_frames.len();
        let children = self.scheduler.get_task_mut(owner).gather_children.clone();
        for child in children {
            let task = self.scheduler.get_task_mut(child);
            if task.cleanup_parent_frame == Some(depth) {
                task.cleanup_parent_frame = depth.checked_sub(1);
            }
        }
        for (_, frame) in &mut self.scheduler.get_task_mut(owner).cleanup_externals {
            if *frame == depth {
                *frame = depth.saturating_sub(1);
            }
        }
    }

    fn cleanup_children(&self, owner: TaskId, depth: Option<usize>) -> impl Iterator<Item = TaskId> + '_ {
        self.scheduler
            .task(owner)
            .expect("owner")
            .gather_children
            .iter()
            .copied()
            .filter(move |id| {
                self.scheduler
                    .task(*id)
                    .is_some_and(|task| task.cleanup_parent_frame == depth)
            })
    }

    pub(super) fn finish_ordinary_cleanup(&mut self, owner: TaskId) {
        let Some(task) = self.scheduler.task(owner) else { return };
        let Some(id) = task.cleanup_shutdown else { return };
        let depth = task.cleanup_shutdown_frame;
        if self.cleanup_children(owner, depth).next().is_some()
            || self
                .scheduler
                .cleanup_calls(owner)
                .any(|(_, frame)| Some(frame) == depth)
        {
            return;
        }
        let awaiter = self.finish_task_barrier(id);
        self.deliver_awaiter_result(awaiter, Ok(Value::None));
    }
}
