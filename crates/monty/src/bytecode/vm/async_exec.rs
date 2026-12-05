//! Async execution support for the VM.
//!
//! This module contains all async-related methods for the VM including:
//! - Awaiting coroutines, external futures, and gather futures
//! - Task scheduling and context switching
//! - Task completion and failure handling
//! - External future resolution

use std::{mem, task::Poll};

use ahash::AHashSet;
use monty_types::{InvalidInputError, MontyException, ResourceError, ResourceTracker};
use smallvec::{SmallVec, smallvec};

use super::{
    AwaitResult, CallFrame, FrameExit, FrameResult, Opcode, VM, frame_code, function_namespace,
    recursion::{frame_recursion_depth, frozen_frame_depth},
    stack_index,
};
use crate::{
    asyncio::{
        AwaitedGather, Awaiter, CallId, Coroutine, CoroutineState, ExternalFuture, ExternalFutureState, GatherFuture,
        GatherState, PendingChildren, TaskFuture, TaskFutureState, TaskId, UnawaitedWait, WaitCondition, WaitFuture,
        WaitFutureState, WaitPending,
    },
    bytecode::vm::scheduler::SerializedTaskFrame,
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    heap::{
        ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapObjectRead, HeapRead, HeapReadMut,
        HeapReadOutput, HeapReader,
    },
    intern::{FunctionId, StaticStrings},
    object_bridge::MontyObjectExt,
    run_progress::{ExtFunctionResult, ExtFunctionResultExt},
    string_builder::StringBuilder,
    types::{List, PyTrait, Set, allocate_tuple, collect_iterable, set::SetEntry},
    value::Value,
};

/// Ready-queue turns a waiting task gives up before reading its `wait` result;
/// see [`VM::take_wait_turn`].
const WAIT_TURNS: u8 = 2;

/// Why loading a queued task failed.
enum LoadTaskError {
    /// The coroutine was consumed before the task started; fail its handle.
    Reused(RunError),
    /// Any other failure belongs to the caller.
    Other(RunError),
}

impl LoadTaskError {
    /// Returns the underlying error regardless of which load failed.
    fn into_inner(self) -> RunError {
        match self {
            Self::Reused(error) | Self::Other(error) => error,
        }
    }
}

impl<'h> VM<'h> {
    /// Allows eager host resolution only for an immediate await with no competing work.
    pub(crate) fn allow_eager_await(&self) -> bool {
        let next = self.current_frame.bytecode.get(self.current_frame.ip);
        next == Some(&(Opcode::Await as u8)) && self.scheduler.can_await_eagerly()
    }

    /// Executes the Await opcode.
    ///
    /// Pops the awaitable from the stack and handles it based on its type:
    /// - `Coroutine`: validates state is New, then pushes a frame to execute it
    /// - `ExternalFuture`: blocks until resolved or yields if not ready
    /// - `GatherFuture`: spawns tasks for coroutines and tracks external futures
    ///
    /// Returns `AwaitResult` indicating what action the VM should take.
    /// `at_await_opcode` is false for `asyncio.run`'s implicit await, which has
    /// no `Await` instruction a wait future could be re-run from.
    pub(super) fn exec_get_awaitable(&mut self, at_await_opcode: bool) -> Result<AwaitResult, RunError> {
        let this = self;
        let awaitable = this.pop();
        defer_drop!(awaitable, this);

        let awaiter = Awaiter::Task(
            this.scheduler
                .current_task_id()
                .expect("exec_get_awaitable called without a current task"),
        );

        match awaitable {
            Value::Ref(heap_id) => {
                let heap_id = *heap_id;

                let poll = match this.heap.read(heap_id) {
                    HeapReadOutput::Coroutine(coro) => {
                        let result = this.await_coroutine(&coro)?;
                        if !at_await_opcode {
                            this.current_frame_mut().result = FrameResult::AsyncioRun;
                        }
                        return Ok(result);
                    }
                    HeapReadOutput::GatherFuture(gather) => this.await_gather_future(gather, awaiter)?,
                    HeapReadOutput::ExternalFuture(fut) => {
                        let is_sleep = fut.get(this.heap).is_sleep;
                        match this.await_external_future(&fut, awaiter)? {
                            Poll::Ready(value) if is_sleep => {
                                this.push(value);
                                return this.yield_to_ready_tasks();
                            }
                            poll => poll,
                        }
                    }
                    HeapReadOutput::Task(task) => this.await_task(&task, awaiter)?,
                    HeapReadOutput::WaitFuture(wait) => {
                        if at_await_opcode && this.scheduler.has_ready_tasks() && this.take_wait_turn(&wait)? {
                            // Re-run this `Await` once the ready tasks have stepped.
                            drop(wait);
                            this.push(awaitable.clone_with_heap(this));
                            this.current_frame.ip -= 1;
                            return this.yield_to_ready_tasks();
                        }
                        this.await_wait_future(&wait, awaiter)?
                    }
                    _ => return Err(ExcType::object_not_awaitable(&awaitable.py_type_name(this))),
                };

                match poll {
                    Poll::Ready(value) => Ok(AwaitResult::ValueReady(value)),
                    Poll::Pending => {
                        this.scheduler.block_current_on(heap_id, this.heap);
                        this.switch_or_yield()
                    }
                }
            }
            _ => Err(ExcType::object_not_awaitable(&awaitable.py_type_name(this))),
        }
    }

    /// Awaits a coroutine by pushing a frame to execute it.
    ///
    /// Validates the coroutine is in `New` state, extracts its captured namespace
    /// and cells, marks it as `Running`, and pushes a frame to execute the coroutine body.
    fn await_coroutine(&mut self, coro: &HeapObjectRead<'h, Coroutine>) -> Result<AwaitResult, RunError> {
        // Check if coroutine can be awaited (must be New)
        if coro.get(self.heap).state != CoroutineState::New {
            return Err(ExcType::cannot_reuse_already_awaited_coroutine());
        }

        // Extract coroutine data before mutating
        let func_id = coro.get(self.heap).func_id;
        let globals = coro.get(self.heap).globals;
        let namespace_values: Vec<Value> = coro
            .get(self.heap)
            .namespace
            .iter()
            .map(|v| v.clone_with_heap(self))
            .collect();

        // Mark coroutine as Running
        coro.get_mut(self.heap).state = CoroutineState::Running;

        // Create namespace and push frame (guard drops awaitable at scope exit)
        self.start_coroutine_frame(func_id, namespace_values, globals)?;

        Ok(AwaitResult::FramePushed)
    }

    /// Awaits a gather future from the user's `await gather` site.
    ///
    /// A settled gather replays its cached result; a `Pending` one is handed to
    /// [`Self::commit_gather_tree`], which commits it along with every gather
    /// nested inside it.
    fn await_gather_future(
        &mut self,
        gather: HeapObjectRead<'h, GatherFuture>,
        awaiter: Awaiter,
    ) -> Result<Poll<Value>, RunError> {
        let mut awaiter_guard = DropGuard::new(awaiter, self);
        let this = awaiter_guard.ctx();
        if let Some(value) = poll_settled_gather(&gather, this.heap)? {
            Ok(Poll::Ready(value))
        } else {
            // The walk re-reads each gather by id, so hand the handle back
            // before it starts.
            let gather_id = gather.id();
            drop(gather);
            let (awaiter, this) = awaiter_guard.into_parts();
            this.commit_gather_tree(gather_id, awaiter)
        }
    }

    /// Commits `root` and every gather nested inside it, reporting whether the
    /// root settled synchronously.
    ///
    /// Nesting a gather costs no Python frames (`g = asyncio.gather(g)` in a
    /// loop), so the recursion limit never saw the commit walk that descends
    /// through it — a recursive walk turned heap-held nesting back into native
    /// frames and aborted the process. The frames it needed now live in
    /// `stack`, one [`GatherCommit`] per level, which makes nesting depth a
    /// matter of memory rather than of native stack, as it is for CPython's
    /// loop-driven futures.
    fn commit_gather_tree(&mut self, root: HeapId, awaiter: Awaiter) -> Result<Poll<Value>, RunError> {
        let mut stack = vec![self.open_gather_commit(root, awaiter, None)];
        let mut steps = 0;
        let outcome = loop {
            // Each level costs a frame on the way down and a result list on the
            // way back up, and the whole walk runs no bytecode, so
            // `dispatch_checkpoint` never sees how far it has grown. Without
            // this check a nest that fits under `max_memory` commits its way
            // past the allocator's hard ceiling, taking the worker down instead
            // of ending the run.
            if let Err(err) = self.heap.tracker.check_memory_time_every(steps) {
                break Err(err.into());
            }
            steps += 1;

            let frame = stack.last_mut().expect("the commit stack is emptied only by returning");
            match self.step_gather_commit(frame) {
                // Descend: the nested gather's own items must be committed
                // before the frame that owns its result slot can continue.
                Ok(Some(nested)) => {
                    if let Err(err) = check_commit_stack_growth(stack.len(), stack.capacity(), &self.heap.tracker) {
                        nested.drop_with(self.heap);
                        break Err(err.into());
                    }
                    stack.push(nested);
                }
                Ok(None) => {
                    let frame = stack.pop().expect("the frame just stepped is still on the stack");
                    let (child_id, slot) = (frame.gather, frame.parent_slot);
                    let poll = self.settle_gather_commit(frame);
                    match stack.last_mut() {
                        // The root settled: `poll` is what the `await` site sees.
                        None => break Ok(poll),
                        Some(parent) => {
                            let slot = slot.expect("only the root commit frame has no parent slot");
                            parent.resume_after_child(child_id, slot, poll);
                        }
                    }
                }
                Err(err) => break Err(err),
            }
        };

        match outcome {
            Ok(poll) => Ok(poll),
            Err(err) => {
                self.unwind_gather_commits(stack, &err);
                Err(err)
            }
        }
    }

    /// Opens a commit frame for the `Pending` gather `gather`, sized to its items.
    fn open_gather_commit(&mut self, gather: HeapId, awaiter: Awaiter, parent_slot: Option<usize>) -> GatherCommit {
        let HeapReadOutput::GatherFuture(item_source) = self.heap.read(gather) else {
            panic!("gather commit frame id is not a GatherFuture")
        };
        let item_count = item_source.get(self.heap).item_count();
        GatherCommit {
            gather,
            awaiter,
            parent_slot,
            next: 0,
            results: (0..item_count).map(|_| None).collect(),
            pending_children: PendingChildren::new(),
        }
    }

    /// Commits `frame`'s items left-to-right into result slots or pending
    /// children, spawning coroutine children and installing awaiters on
    /// external futures as it goes.
    ///
    /// Stops early at a `Pending` nested gather, returning the frame the caller
    /// must commit before this one can continue; `Ok(None)` means every item is
    /// committed. Any error leaves the items handled so far in `frame`, which
    /// [`Self::unwind_gather_commits`] settles.
    fn step_gather_commit(&mut self, frame: &mut GatherCommit) -> Result<Option<GatherCommit>, RunError> {
        let HeapReadOutput::GatherFuture(gather) = self.heap.read(frame.gather) else {
            panic!("gather commit frame id is not a GatherFuture")
        };
        let gather_id = frame.gather;

        while frame.next < frame.results.len() {
            let idx = frame.next;
            let item_id = gather.get(self.heap).items[idx];
            if let Some(slots) = frame.pending_children.get_mut(&item_id) {
                // Dedup: We've already registered this item in this commit pass —
                // this is a duplicate item (e.g. `gather(coro, coro)`). Just
                // append the new slot index to the existing entry.
                slots.push(idx);
                frame.next += 1;
                continue;
            }

            let poll = match self.heap.read(item_id) {
                HeapReadOutput::Coroutine(coro) => {
                    // Reject reuse up-front: either the coroutine is no longer
                    // `New`, or another gather already spawned it (`spawn`
                    // returns `Ok(None)`).
                    if coro.get(self.heap).state != CoroutineState::New
                        || self
                            .scheduler
                            .spawn_gather_child(self.heap, item_id, gather_id)
                            .is_none()
                    {
                        return Err(ExcType::cannot_reuse_already_awaited_coroutine());
                    }
                    Poll::Pending
                }
                HeapReadOutput::ExternalFuture(fut) => {
                    self.heap.inc_ref(gather_id);
                    let sub_awaiter = Awaiter::GatherSlot {
                        gather: gather_id,
                        source: item_id,
                    };
                    self.await_external_future(&fut, sub_awaiter)?
                }
                HeapReadOutput::GatherFuture(child_gather) => {
                    if let Some(value) = poll_settled_gather(&child_gather, self.heap)? {
                        Poll::Ready(value)
                    } else {
                        drop(child_gather);
                        // Both the inc_ref and the awaiter that owns it are
                        // handed to the nested frame, which releases them when
                        // it settles; until then nothing is committed for this
                        // slot, so an error above needs no cleanup here.
                        self.heap.inc_ref(gather_id);
                        let sub_awaiter = Awaiter::GatherSlot {
                            gather: gather_id,
                            source: item_id,
                        };
                        return Ok(Some(self.open_gather_commit(item_id, sub_awaiter, Some(idx))));
                    }
                }
                HeapReadOutput::Task(task) => match &task.get(self.heap).state {
                    TaskFutureState::Completed(value) => Poll::Ready(value.clone_with_heap(self)),
                    TaskFutureState::Failed(error) => return Err(error.clone()),
                    TaskFutureState::Pending => {
                        self.heap.inc_ref(gather_id);
                        let sub_awaiter = Awaiter::GatherSlot {
                            gather: gather_id,
                            source: item_id,
                        };
                        task.get_mut(self.heap).awaiters.push(sub_awaiter);
                        Poll::Pending
                    }
                },
                HeapReadOutput::WaitFuture(wait) => {
                    self.heap.inc_ref(gather_id);
                    let sub_awaiter = Awaiter::GatherSlot {
                        gather: gather_id,
                        source: item_id,
                    };
                    self.await_wait_future(&wait, sub_awaiter)?
                }
                _ => panic!("gather item is not a Coroutine, ExternalFuture, GatherFuture, WaitFuture, or Task"),
            };

            match poll {
                Poll::Ready(value) => frame.results[idx] = Some(value),
                Poll::Pending => {
                    frame.pending_children.insert(item_id, smallvec![idx]);
                }
            }
            frame.next += 1;
        }

        Ok(None)
    }

    /// Settles a fully-committed frame.
    ///
    /// With nothing left in flight the gather goes straight to `Completed` with
    /// its result list (this covers the empty `gather()` too); otherwise it
    /// parks in `Awaited`, taking over the frame's bookkeeping, and later
    /// resolutions drive it from there.
    fn settle_gather_commit(&mut self, frame: GatherCommit) -> Poll<Value> {
        let HeapReadOutput::GatherFuture(gather) = self.heap.read(frame.gather) else {
            panic!("gather commit frame id is not a GatherFuture")
        };

        if frame.pending_children.is_empty() {
            let results: Vec<Value> = frame
                .results
                .into_iter()
                .map(|r| r.expect("all results filled for synchronous gather completion"))
                .collect();
            let list_id = self.heap.allocate(HeapData::List(List::new(results)));
            gather.cache_result(self.heap, list_id);
            frame.awaiter.drop_with(self.heap);
            Poll::Ready(Value::Ref(list_id))
        } else {
            gather.get_mut(self.heap).state = GatherState::Awaited(AwaitedGather {
                awaiter: frame.awaiter,
                pending_children: frame.pending_children,
                results: frame.results,
            });
            Poll::Pending
        }
    }

    /// Fails every frame left on the commit stack with `err`, innermost first.
    ///
    /// This is the unwind the recursive walk got from `?`: each level caches the
    /// error so re-awaits replay it, and drops the result slots and awaiter the
    /// frame was holding. The children it had already committed keep running and
    /// keep pointing at their now-`Failed` gather, as they do for a failure that
    /// arrives after the commit pass (see [`HeapReadMut::fail`]).
    fn unwind_gather_commits(&mut self, stack: Vec<GatherCommit>, err: &RunError) {
        for frame in stack.into_iter().rev() {
            let HeapReadOutput::GatherFuture(gather) = self.heap.read(frame.gather) else {
                panic!("gather commit frame id is not a GatherFuture")
            };
            gather.get_mut(self.heap).state = GatherState::Failed(err.clone());
            drop(gather);

            frame.drop_with(self.heap);
        }
    }

    /// Awaits an external future by inspecting its heap state.
    ///
    /// - `Resolved(v)` returns a clone of `v` immediately.
    /// - `Failed(e)` re-raises a clone of `e`.
    /// - `Pending { awaiter: None }` installs the current task as the awaiter,
    ///   and returns `Poll::Pending`.
    /// - `Pending { awaiter: Some(_) }` is rejected as a double-await — a
    ///   single-awaiter restriction we keep until multi-awaiter wake/raise
    ///   plumbing lands.
    fn await_external_future(
        &mut self,
        fut: &HeapReadMut<'h, ExternalFuture>,
        awaiter: Awaiter,
    ) -> Result<Poll<Value>, RunError> {
        let mut awaiter_guard = DropGuard::new(awaiter, self);
        let this = awaiter_guard.ctx();
        match &fut.get(this.heap).state {
            ExternalFutureState::Resolved(value) => {
                let value = value.clone_with_heap(this);
                Ok(Poll::Ready(value))
            }
            ExternalFutureState::Failed(err) => Err(err.clone()),
            ExternalFutureState::Pending { awaiter: Some(_) } => Err(ExcType::cannot_reuse_already_awaited_future()),
            ExternalFutureState::Pending { awaiter: None } => {
                let awaiter = awaiter_guard.into_inner();
                fut.get_mut(self.heap).state = ExternalFutureState::Pending { awaiter: Some(awaiter) };
                Ok(Poll::Pending)
            }
        }
    }

    /// Allocates the next `Task-N` display name.
    pub(crate) fn allocate_task_name(&mut self) -> String {
        self.scheduler.allocate_task_name()
    }

    /// Spawns the task behind a Python-visible `asyncio.Task` handle.
    pub(crate) fn spawn_python_task(&mut self, coroutine_id: HeapId, handle: HeapId) -> Option<TaskId> {
        self.scheduler.spawn_python_task(self.heap, coroutine_id, handle)
    }

    /// Drives a `create_task(wait(...))` handle.
    ///
    /// A wait future completes a task through `Awaiter::UserTask`, like a host
    /// future. Catchable errors while committing the wait are cached on the task
    /// rather than raised from `create_task`, so awaiting the task reports them
    /// the way a coroutine body would. A terminal error (a resource limit, say)
    /// cannot be cached, so it propagates from `create_task` instead of letting
    /// the program continue past it.
    pub(crate) fn start_wait_task(&mut self, wait_id: HeapId, handle: HeapId) -> RunResult<()> {
        let HeapReadOutput::WaitFuture(wait) = self.heap.read(wait_id) else {
            panic!("create_task's wait future disappeared")
        };

        let result = self.await_wait_future(&wait, Awaiter::user_task(handle, self.heap));
        drop(wait);
        match result {
            Ok(Poll::Ready(value)) => {
                self.settle_task_handle(handle, TaskFutureState::Completed(value));
                Ok(())
            }
            Ok(Poll::Pending) => Ok(()),
            Err(error @ RunError::Exc(_)) => {
                self.settle_task_handle(handle, TaskFutureState::Failed(error));
                Ok(())
            }
            // A terminal error leaves refcounts undefined, so the handle is not released.
            Err(error) => Err(error),
        }
    }

    /// Gives a `create_task` handle its final state without running anything,
    /// for an awaitable that had already settled or could not start.
    pub(crate) fn settle_task_handle(&mut self, handle: HeapId, state: TaskFutureState) {
        let HeapReadOutput::Task(task) = self.heap.read(handle) else {
            unreachable!("create_task allocated a non-task handle")
        };
        task.get_mut(self.heap).state = state;
    }

    /// Awaits an `asyncio.wait()` future.
    ///
    /// The first await materialises `fs` (see [`Self::begin_wait`]). The
    /// awaiter then receives the `(done, pending)` tuple at once if the wait's
    /// condition already holds, or when a child or the timer completes it.
    fn await_wait_future(
        &mut self,
        wait: &HeapObjectRead<'h, WaitFuture>,
        awaiter: Awaiter,
    ) -> Result<Poll<Value>, RunError> {
        let mut awaiter_guard = DropGuard::new(awaiter, self);
        awaiter_guard.ctx().begin_wait(wait)?;
        let (awaiter, this) = awaiter_guard.into_parts();

        let WaitFutureState::Pending(pending) = &mut wait.get_mut(this.heap).state else {
            unreachable!("begin_wait leaves a pending wait future")
        };
        pending.awaiter = Some(awaiter);
        let complete = pending.is_complete();
        if !complete {
            return Ok(Poll::Pending);
        }

        // The awaiter only owns a gather or task reference, which an immediate
        // result never needs.
        let (awaiter, value) = this
            .finish_wait(wait.id())?
            .expect("a complete wait with an awaiter finishes");
        awaiter.drop_with(this);
        Ok(Poll::Ready(value))
    }

    /// Commits the wait if needed and reports whether its awaiting task should
    /// yield to the ready tasks before reading the result.
    ///
    /// CPython's waiting task resumes two loop iterations after its `await`:
    /// one runs the done callbacks or the timeout, the next its wake-up. So a
    /// ready task gets two steps first, and one that finishes in them is
    /// reported as done even with `timeout=0`.
    fn take_wait_turn(&mut self, wait: &HeapObjectRead<'h, WaitFuture>) -> RunResult<bool> {
        self.begin_wait(wait)?;
        let WaitFutureState::Pending(pending) = &mut wait.get_mut(self.heap).state else {
            unreachable!("begin_wait leaves a pending wait future")
        };
        let yields = pending.turns_given < WAIT_TURNS;
        if yields {
            pending.turns_given += 1;
            pending.retry_owner = self.scheduler.current_task_id();
        }
        Ok(yields)
    }

    /// Commits a wait future on its first await, leaving it `Pending` with no
    /// awaiter yet.
    ///
    /// A pending wait without an awaiter is one whose first `Await` is being
    /// re-run after yielding to ready tasks; only the task that yielded may
    /// pick it up. Any other await of an in-progress wait raises as CPython
    /// does for a coroutine another task is awaiting.
    fn begin_wait(&mut self, wait: &HeapObjectRead<'h, WaitFuture>) -> RunResult<()> {
        let current = self.scheduler.current_task_id();
        match &wait.get(self.heap).state {
            WaitFutureState::Consumed => return Err(ExcType::cannot_reuse_already_awaited_coroutine()),
            WaitFutureState::Pending(pending) => {
                return if pending.awaiter.is_none() && current.is_some() && pending.retry_owner == current {
                    Ok(())
                } else {
                    Err(ExcType::coroutine_being_awaited_already())
                };
            }
            WaitFutureState::Unawaited(_) => {}
        }
        let WaitFutureState::Unawaited(unawaited) =
            mem::replace(&mut wait.get_mut(self.heap).state, WaitFutureState::Consumed)
        else {
            unreachable!("the wait was unawaited a moment ago")
        };
        self.commit_wait_unawaited(wait.id(), unawaited)
    }

    /// Preflights the temporary and result storage for a wait over `inputs` entries.
    ///
    /// The inputs come from a guest iterable, so neither the commit bookkeeping
    /// nor the result sets may reserve guest-counted capacity without a check:
    /// the next checkpoint would otherwise be after the allocator's hard limit.
    fn preflight_wait_storage(&self, inputs: usize) -> Result<(), ResourceError> {
        let per_input = mem::size_of::<SetEntry>()
            .saturating_mul(2)
            .saturating_add(mem::size_of::<HeapId>().saturating_mul(5))
            .saturating_add(mem::size_of::<Awaiter>());
        self.heap.tracker.check_allocation(inputs.saturating_mul(per_input))
    }

    /// Validates and materialises the first await of a wait future.
    ///
    /// Every input still pending gets a [`Awaiter::WaitSlot`], even when the
    /// condition already holds: the awaiting task may yield before reading the
    /// result, and a child settling meanwhile must still be recorded.
    fn commit_wait_unawaited(&mut self, wait_id: HeapId, unawaited: UnawaitedWait) -> RunResult<()> {
        let UnawaitedWait {
            fs,
            return_when,
            timer,
            timed_out,
        } = unawaited;

        // The guard releases whatever has not been handed on yet, on every
        // early return; fields are taken as their ownership moves on.
        let this = self;
        let args = WaitCommitArgs {
            fs: Some(fs),
            return_when,
            timer,
        };
        defer_drop_mut!(args, this);

        // CPython's order: the single-awaitable check, `if not fs`,
        // `return_when`, then the elements.
        let fs = args.fs.as_ref().expect("wait arguments hold the input set");
        if let Some(label) = single_waitable_label(fs, this.heap) {
            return Err(ExcType::type_error(format!("expect a list of futures, not {label}")));
        }
        if !fs.py_bool(this)? {
            return Err(ExcType::wait_empty_input());
        }
        let condition = parse_wait_condition(args.return_when.as_ref(), this)?;

        let entries = collect_iterable(fs, this)?;
        // Release the guest's input set before preflighting; holding it as well
        // as the entries would double-count the same storage.
        args.fs
            .take()
            .expect("wait arguments hold the input set")
            .drop_with(this);
        defer_drop_mut!(entries, this);
        this.preflight_wait_storage(entries.len())?;
        validate_wait_entries(entries, this)?;

        let mut inputs = Vec::with_capacity(entries.len());
        let mut seen = AHashSet::with_capacity(entries.len());
        for value in entries.drain(..) {
            let id = value.into_ref_id().expect("wait inputs are validated tasks or futures");
            if seen.insert(id) {
                inputs.push(id);
            } else {
                Value::Ref(id).drop_with(this);
            }
        }
        if inputs.is_empty() {
            return Err(ExcType::wait_empty_input());
        }

        let mut done = Vec::new();
        let mut pending = AHashSet::new();
        let mut failed_any = false;
        for id in &inputs {
            let (settled, failed) = wait_child_status(this.heap, *id);
            failed_any |= failed;
            if settled {
                done.push(*id);
            } else {
                pending.insert(*id);
            }
        }

        // A timer answer can arrive before the first await, leaving a settled
        // awaitable in the slot; it counts exactly like a post-commit firing.
        let timed_out = timed_out || this.wait_timer_has_fired(args.timer);

        for id in &pending {
            let slot = Awaiter::wait_slot(wait_id, *id, this.heap);
            match this.heap.read(*id) {
                HeapReadOutput::Task(task) => task.get_mut(this.heap).awaiters.push(slot),
                HeapReadOutput::ExternalFuture(future) => {
                    future.get_mut(this.heap).state = ExternalFutureState::Pending { awaiter: Some(slot) };
                }
                _ => unreachable!("wait inputs are validated tasks or futures"),
            }
        }

        let HeapReadOutput::WaitFuture(wait) = this.heap.read(wait_id) else {
            panic!("wait id stopped referring to a WaitFuture")
        };
        wait.get_mut(this.heap).state = WaitFutureState::Pending(WaitPending {
            inputs,
            pending,
            done,
            failed_any,
            return_when: condition,
            awaiter: None,
            timer: args.timer.take(),
            timed_out,
            turns_given: 0,
            retry_owner: None,
        });

        Ok(())
    }

    /// Builds the `(done, pending)` tuple from the inputs a wait future owns.
    fn wait_result(&mut self, inputs: Vec<HeapId>, done: &[HeapId]) -> RunResult<Value> {
        if let Err(err) = self.preflight_wait_storage(inputs.len()) {
            self.drop_wait_inputs(inputs);
            return Err(err.into());
        }

        let done_ids: AHashSet<HeapId> = done.iter().copied().collect();

        let mut done_set = Set::with_capacity(done.len());
        let mut pending_set = Set::with_capacity(inputs.len().saturating_sub(done.len()));

        for id in inputs {
            let value = Value::Ref(id);

            if done_ids.contains(&id) {
                done_set.add(value, self)?;
            } else {
                pending_set.add(value, self)?;
            }
        }

        let done_value = Value::allocate(done_set, self.heap);
        let pending_value = Value::allocate(pending_set, self.heap);

        Ok(allocate_tuple(smallvec![done_value, pending_value], self.heap))
    }

    /// Cancels and releases an owned wait timer.
    fn drop_wait_timer(&mut self, timer: HeapId) {
        if let HeapReadOutput::ExternalFuture(future) = self.heap.read(timer) {
            let call_id = future.get(self.heap).call_id;
            if self.scheduler.take_pending_external(call_id).is_some() {
                self.heap.dec_ref(timer);
            }
        }
        self.heap.dec_ref(timer);
    }

    /// Resolves a child that completed successfully; the wait result ignores
    /// the child's value because it only reports which children finished.
    fn resolve_wait_child_success(
        &mut self,
        wait_id: HeapId,
        source: HeapId,
        value: Value,
    ) -> RunResult<Option<(Awaiter, Value)>> {
        value.drop_with(self);
        self.complete_wait_after_child(wait_id, source, true)
    }

    /// Resolves a failed child: `wait` completes normally with the child in
    /// its done set, and only `FIRST_EXCEPTION` looks at the failure flag.
    fn resolve_wait_child_failure(
        &mut self,
        wait_id: HeapId,
        source: HeapId,
        _error: &RunError,
    ) -> RunResult<Option<(Awaiter, Value)>> {
        self.complete_wait_after_child(wait_id, source, false)
    }

    /// Records a settled child and completes the wait if its condition is met.
    fn complete_wait_after_child(
        &mut self,
        wait_id: HeapId,
        source: HeapId,
        success: bool,
    ) -> RunResult<Option<(Awaiter, Value)>> {
        let HeapReadOutput::WaitFuture(wait) = self.heap.read(wait_id) else {
            return Ok(None);
        };
        let complete = {
            let WaitFutureState::Pending(pending) = &mut wait.get_mut(self.heap).state else {
                return Ok(None);
            };
            if pending.timer == Some(source) {
                pending.timed_out = true;
            } else if !pending.pending.remove(&source) {
                return Ok(None);
            } else {
                pending.done.push(source);
                pending.failed_any |= !success;
            }
            // Without an awaiter the waiting task is yielding before its first
            // result read, which finishes the wait itself.
            pending.awaiter.is_some() && pending.is_complete()
        };
        if complete { self.finish_wait(wait_id) } else { Ok(None) }
    }

    /// Consumes a completed `WaitPending` and returns its awaiter.
    ///
    /// Inputs still pending when an early condition (`FIRST_COMPLETED`,
    /// `FIRST_EXCEPTION`, a timeout) finishes the wait lose their
    /// [`Awaiter::WaitSlot`] links here. Nothing else can reach the consumed
    /// wait, and each leftover slot would keep its `Awaiter` (and the wait
    /// reference it owns) alive until that input settled, so a
    /// "wait until something finishes" loop would retain one slot per input
    /// per round. The delivering slot still owns a reference, so the wait
    /// entry cannot be freed under this call.
    fn finish_wait(&mut self, wait_id: HeapId) -> RunResult<Option<(Awaiter, Value)>> {
        let old = {
            let HeapReadOutput::WaitFuture(wait) = self.heap.read(wait_id) else {
                return Ok(None);
            };

            mem::replace(&mut wait.get_mut(self.heap).state, WaitFutureState::Consumed)
        };

        let WaitFutureState::Pending(WaitPending {
            inputs,
            pending,
            done,
            awaiter,
            timer,
            ..
        }) = old
        else {
            return Ok(None);
        };

        self.detach_wait_slots(wait_id, &pending);
        if let Some(timer) = timer {
            self.drop_wait_timer(timer);
        }

        let Some(awaiter) = awaiter else {
            let value = self.wait_result(inputs, &done)?;
            value.drop_with(self);
            return Ok(None);
        };

        let value = match self.wait_result(inputs, &done) {
            Ok(value) => value,
            Err(error) => {
                awaiter.drop_with(self);
                return Err(error);
            }
        };

        Ok(Some((awaiter, value)))
    }

    /// Removes `wait_id`'s [`Awaiter::WaitSlot`] links from inputs that are
    /// still pending, releasing the wait reference each slot owns.
    ///
    /// A task holds several awaiters (a gather or another wait may also be
    /// watching it), so only this wait's slots are retained away; an external
    /// future holds a single awaiter and returns to the unawaited state.
    fn detach_wait_slots(&mut self, wait_id: HeapId, pending: &AHashSet<HeapId>) {
        for id in pending {
            let removed = match self.heap.read(*id) {
                HeapReadOutput::Task(task) => {
                    let awaiters = &mut task.get_mut(self.heap).awaiters;
                    let before = awaiters.len();

                    awaiters.retain(|awaiter| !matches!(awaiter, Awaiter::WaitSlot { wait, .. } if *wait == wait_id));
                    before - awaiters.len()
                }
                HeapReadOutput::ExternalFuture(future) => {
                    let state = &mut future.get_mut(self.heap).state;

                    if matches!(
                        state,
                        ExternalFutureState::Pending {
                            awaiter: Some(Awaiter::WaitSlot { wait, .. })
                        } if *wait == wait_id
                    ) {
                        *state = ExternalFutureState::Pending { awaiter: None };

                        1
                    } else {
                        0
                    }
                }
                _ => 0,
            };

            for _ in 0..removed {
                self.heap.dec_ref(wait_id);
            }
        }
    }

    /// Releases raw owned heap ids that are not yet inside a `Value`.
    fn drop_wait_inputs(&mut self, inputs: Vec<HeapId>) {
        for id in inputs {
            self.heap.dec_ref(id);
        }
    }

    /// Awaits a Python-visible task.
    ///
    /// Completed tasks clone their cached result and failed tasks replay their
    /// exception. A pending task accumulates an awaiter, so several coroutines
    /// may await it; a task awaiting itself is rejected before it can deadlock.
    fn await_task(&mut self, task: &HeapObjectRead<'h, TaskFuture>, awaiter: Awaiter) -> Result<Poll<Value>, RunError> {
        let current = self
            .scheduler
            .current_task_id()
            .expect("exec_get_awaitable called without a current task");

        let mut awaiter_guard = DropGuard::new(awaiter, self);
        let this = awaiter_guard.ctx();

        match &task.get(this.heap).state {
            TaskFutureState::Completed(value) => Ok(Poll::Ready(value.clone_with_heap(this))),
            TaskFutureState::Failed(error) => Err(error.clone()),
            TaskFutureState::Pending => {
                if task.get(this.heap).task_id == Some(current) {
                    let name = &task.get(this.heap).name;

                    let error = SimpleException::new_msg(
                        ExcType::RuntimeError,
                        format!("Task cannot await on itself: <Task pending name='{name}'>"),
                    );

                    return Err(error.into());
                }

                let awaiter = awaiter_guard.into_inner();
                task.get_mut(self.heap).awaiters.push(awaiter);

                Ok(Poll::Pending)
            }
        }
    }

    /// Starts execution of a coroutine by pushing its locals onto the stack.
    ///
    /// Extends the VM stack with the coroutine's pre-bound namespace values
    /// and pushes a new frame to execute the coroutine's function body.
    fn start_coroutine_frame(
        &mut self,
        func_id: FunctionId,
        namespace_values: Vec<Value>,
        globals: Option<HeapId>,
    ) -> Result<(), RunError> {
        let call_offset = self.current_offset();
        let code = &self.interns.get_function(func_id).code;
        let locals_count = u16::try_from(namespace_values.len()).expect("coroutine namespace size exceeds u16");

        // Extend the stack with the coroutine's pre-bound locals.
        let stack_base = self.stack.len();
        self.stack.extend(namespace_values);

        // Push frame to execute the coroutine
        let exc_stack_base = self.exception_stack.len();
        let namespace = function_namespace(globals, &*self.heap);
        self.push_frame(CallFrame::new_function(
            code,
            stack_base,
            locals_count,
            exc_stack_base,
            func_id,
            call_offset,
            namespace,
        ))?;

        Ok(())
    }

    /// Selects another task after blocking, or yields to the host with the current context intact.
    fn switch_or_yield(&mut self) -> Result<AwaitResult, RunError> {
        let activated = match self.scheduler.next_ready_task() {
            Some(next_task_id) => self.activate_task(next_task_id)?,
            None => false,
        };
        if activated {
            Ok(AwaitResult::FramePushed)
        } else {
            Ok(AwaitResult::Yield(self.scheduler.pending_call_ids()))
        }
    }

    /// Requeues the current task behind every task that is already ready,
    /// then switches to the first of them.
    ///
    /// The current task resumes with whatever is on its stack now. CPython's
    /// `sleep` and `wait` always give up the event loop once, even when their
    /// result is already known, and tasks created earlier rely on that turn.
    fn yield_to_ready_tasks(&mut self) -> Result<AwaitResult, RunError> {
        let Some(next_task_id) = self.scheduler.next_ready_task() else {
            return Ok(AwaitResult::FramePushed);
        };
        self.scheduler.requeue_current();
        if self.activate_task(next_task_id)? {
            Ok(AwaitResult::FramePushed)
        } else {
            Ok(AwaitResult::Yield(self.scheduler.pending_call_ids()))
        }
    }

    /// Removes a completed child and delivers its result, discarding it if its gather already settled.
    /// Resumes the gather's waiter when available, otherwise the next queued task.
    pub(super) fn handle_task_completion(&mut self, result: Value) -> Result<AwaitResult, RunError> {
        let task_id = self
            .scheduler
            .current_task_id()
            .expect("handle_task_completion called without current task");
        // The awaiter keeps the gather alive across task teardown.
        let task = self.scheduler.get_task_mut(task_id);
        let awaiter = task.awaiter.take();
        // Transfer the scheduler's handle reference out before `cancel_task`
        // drops the task. Otherwise a task the sandbox stopped referencing has
        // already been freed when the delivery below takes its own reference.
        let python_handle = task.python_handle.take();
        let coroutine_id = task
            .coroutine_id
            .expect("handle_task_completion: spawned task without a coroutine");

        // Re-awaiting the coroutine must see that its execution has ended.
        let HeapReadOutput::Coroutine(coro) = self.heap.read(coroutine_id) else {
            panic!("task coroutine_id doesn't point to a Coroutine")
        };
        coro.get_mut(self.heap).state = CoroutineState::Completed;
        drop(coro);

        self.scheduler.cancel_task(task_id, self.heap);

        let delivery = if let Some(handle) = python_handle {
            self.deliver_awaiter_success(Awaiter::UserTask { task: handle }, result)
        } else if let Some(awaiter) = awaiter {
            self.deliver_awaiter_success(awaiter, result)
        } else {
            result.drop_with(self);
            Ok(None)
        };

        self.cleanup_current_task();
        let delivery = delivery?;

        if self.resume_after_task_exit(delivery)? {
            Ok(AwaitResult::FramePushed)
        } else {
            Ok(AwaitResult::Yield(self.scheduler.pending_call_ids()))
        }
    }

    /// Returns true if the current task is a spawned task (not main).
    ///
    /// Used by exception handling to determine if an unhandled exception
    /// should fail the task rather than propagate out.
    #[inline]
    pub(super) fn is_spawned_task(&self) -> bool {
        self.scheduler.current_task_id().is_some_and(|id| !id.is_main())
    }

    /// Removes a child whose exception escaped its frames and notifies its gather.
    /// A settled gather discards the error. Any returned error belongs to the newly active task
    /// and must go through exception handling before that task executes bytecode.
    pub(super) fn handle_task_failure(&mut self, error: RunError) -> Result<(), RunError> {
        let delivery = self.fail_current_task(error)?;
        self.resume_after_task_exit(delivery)?;
        Ok(())
    }

    /// Deliver cancellation at the main task's await, then raise the child's exit at asyncio.run.
    pub(super) fn exit_event_loop(&mut self, error: RunError, value: Value) -> RunResult<(RunError, Option<Value>)> {
        let mut guard = DropGuard::new(value, self);
        let vm = guard.ctx();
        vm.fail_current_task(error.checked_clone(&vm.heap.tracker)?)?;
        let main = TaskId::default();
        vm.scheduler.set_current_task(Some(main));
        vm.load_or_init_task(main).map_err(LoadTaskError::into_inner)?;
        vm.scheduler.finish_event_loop(vm.heap);

        let (value, vm) = guard.into_parts();
        if let Some(boundary) = vm
            .suspended_frames
            .iter_mut()
            .chain([&mut vm.current_frame])
            .find(|f| matches!(f.result, FrameResult::AsyncioRun | FrameResult::AsyncioRunCleanup))
        {
            boundary.result = FrameResult::AsyncioRunCleanup;
            if let Some(previous) = vm.scheduler.pending_exit.replace(Box::new((error, value))) {
                previous.1.drop_with(vm.heap);
            }
            Ok((SimpleException::new_none(ExcType::CancelledError).into(), None))
        } else {
            // A top-level await has no asyncio.run caller.
            Ok((vm.add_exit_caller(error), Some(value)))
        }
    }

    /// Leave the main coroutine and resume exception handling at the asyncio.run call.
    pub(super) fn finish_exit_cleanup(&mut self, replacement: Option<(RunError, Value)>) -> (RunError, Value) {
        let (error, raised) = *self.scheduler.pending_exit.take().expect("cleanup owns a child exit");
        let (error, raised) = if let Some(replacement) = replacement {
            raised.drop_with(self.heap);
            replacement
        } else {
            (error, raised)
        };
        let call_offset = self.current_frame.call_offset;
        self.pop_frame();
        if let Some(offset) = call_offset {
            self.instruction_ip = offset as usize;
        }
        self.scheduler.finish_event_loop(self.heap);
        (self.add_exit_caller(error), raised)
    }

    /// Fails the current spawned task and returns the waiter awakened by its error.
    ///
    /// The caller owns task selection: `handle_task_failure` switches to the returned waiter,
    /// while `activate_task` keeps this state to retry a queued task without recursing.
    fn fail_current_task(&mut self, error: RunError) -> RunResult<Option<TaskId>> {
        let task_id = self
            .scheduler
            .current_task_id()
            .expect("handle_task_failure called without current task");
        debug_assert!(!task_id.is_main(), "handle_task_failure called for main task");

        let awaiter = self.scheduler.get_task_mut(task_id).awaiter.take();
        // Take the handle reference before cancellation drops the task; see
        // `handle_task_completion`.
        let python_handle = self.scheduler.get_task_mut(task_id).python_handle.take();
        self.cleanup_current_task();
        self.scheduler.cancel_task(task_id, self.heap);
        if let Some(handle) = python_handle {
            self.deliver_awaiter_failure(Awaiter::UserTask { task: handle }, error)
        } else if let Some(awaiter) = awaiter {
            self.deliver_awaiter_failure(awaiter, error)
        } else {
            Ok(None)
        }
    }

    /// Selects the task awakened by a child's exit, or the next queued task if none was awakened.
    /// The exiting task and its VM context must already be discarded. Returns false if all tasks block.
    fn resume_after_task_exit(&mut self, waiter: Option<TaskId>) -> RunResult<bool> {
        let next = if let Some(waiter) = waiter {
            self.scheduler.remove_from_ready_queue(waiter);
            Some(waiter)
        } else {
            self.scheduler.next_ready_task()
        };
        if let Some(task_id) = next {
            self.activate_task(task_id)
        } else {
            Ok(false)
        }
    }

    /// Saves the current VM context into the given task in the scheduler.
    ///
    /// Serializes frames, moves stack/exception_stack, stores instruction_ip,
    /// and adjusts the global recursion depth counter.
    fn save_task_context(&mut self, task_id: TaskId) {
        let mut frames: Vec<SerializedTaskFrame> = self
            .suspended_frames
            .drain(..)
            .map(|f| SerializedTaskFrame {
                function_id: f.function_id,
                ip: f.ip,
                stack_base: f.stack_base(),
                locals_count: f.locals_count,
                exception_stack_base: f.exception_stack_base(),
                call_offset: f.call_offset,
                is_initializer: f.is_initializer,
                result: f.result,
                namespace: f.namespace,
                import_from_module: f.import_from_module,
                generator: f.generator,
            })
            .collect();
        // The namespace moves across so the frame left behind releases nothing.
        let current = &mut self.current_frame;
        frames.push(SerializedTaskFrame {
            function_id: current.function_id,
            ip: current.ip,
            stack_base: current.stack_base(),
            locals_count: current.locals_count,
            exception_stack_base: current.exception_stack_base(),
            call_offset: current.call_offset,
            is_initializer: current.is_initializer,
            result: current.result,
            namespace: mem::take(&mut current.namespace),
            import_from_module: current.import_from_module,
            generator: mem::take(&mut current.generator),
        });

        // Count this task's recursion depth contribution and subtract it from
        // the global counter so the next task gets a clean budget.
        let task_depth = frame_recursion_depth(frames.iter().map(|f| f.function_id), self.interns);
        self.recursion_depth -= task_depth;
        self.frozen_frame_depth -= frozen_frame_depth(frames.iter().map(|f| f.function_id), self.interns);

        // Save VM state into the task
        let task = self.scheduler.get_task_mut(task_id);
        task.frames = frames;
        task.stack = mem::take(&mut self.stack);
        task.exception_stack = mem::take(&mut self.exception_stack);
        task.instruction_ip = self.instruction_ip;
    }

    /// Activates a task whose queue entry was removed, taking its resume result exactly once.
    /// Any returned error must be raised in the loaded context before executing bytecode.
    /// Returns `false` when every queued task was discarded while loading and no task is
    /// current, so the caller must yield to the host instead of dispatching a parked frame.
    fn activate_task(&mut self, task_id: TaskId) -> RunResult<bool> {
        let mut next = Some(task_id);
        while let Some(task_id) = next {
            let result = self.scheduler.take_resume_result(task_id);
            if self.scheduler.current_task_id() == Some(task_id) {
                return result.map(|()| true);
            }
            if let Some(current) = self.scheduler.current_task_id() {
                self.save_task_context(current);
            }
            self.scheduler.set_current_task(Some(task_id));
            match self.load_or_init_task(task_id) {
                Ok(()) => return result.map(|()| true),
                Err(LoadTaskError::Reused(error)) => {
                    // Draining a queue of consumed coroutines does work per
                    // failure; check the limits so it cannot run off-clock.
                    if let Err(err) = self.heap.tracker.check_memory_time() {
                        return Err(err.into());
                    }
                    // A coroutine can be consumed after it was queued, e.g.
                    // `t = create_task(c); await c`. Fail this task and select its
                    // successor here instead of through `resume_after_task_exit`,
                    // which would recurse once per queued task and can exhaust the
                    // native stack.
                    let waiter = self.fail_current_task(error)?;
                    next = if let Some(waiter) = waiter {
                        self.scheduler.remove_from_ready_queue(waiter);
                        Some(waiter)
                    } else {
                        self.scheduler.next_ready_task()
                    };
                }
                Err(LoadTaskError::Other(error)) => return Err(error),
            }
        }
        Ok(false)
    }

    /// Restores a task's saved context and recursion depth, or starts its coroutine on first use.
    /// Resolved values are already on the saved stack. Pending exceptions are handled by `activate_task`.
    fn load_or_init_task(&mut self, task_id: TaskId) -> Result<(), LoadTaskError> {
        let task = self.scheduler.get_task_mut(task_id);
        let frames = mem::take(&mut task.frames);
        let stack = mem::take(&mut task.stack);
        let exception_stack = mem::take(&mut task.exception_stack);
        let instruction_ip = task.instruction_ip;
        let coroutine_id = task.coroutine_id;

        // Restore this task's recursion depth contribution to the global counter
        let task_depth = frame_recursion_depth(frames.iter().map(|f| f.function_id), self.interns);
        self.recursion_depth += task_depth;
        self.frozen_frame_depth += frozen_frame_depth(frames.iter().map(|f| f.function_id), self.interns);

        if !frames.is_empty() {
            // Task has existing context - restore it
            self.stack = stack;
            self.exception_stack = exception_stack;
            self.instruction_ip = instruction_ip;

            // Reconstruct the suspended callers and current frame.
            let mut frames: Vec<_> = frames
                .into_iter()
                .map(|sf| {
                    let code = frame_code(self.interns, self.module_code, sf.function_id);
                    CallFrame {
                        code,
                        bytecode: code.bytecode(),
                        ip: sf.ip,
                        stack_base: stack_index(sf.stack_base),
                        locals_count: sf.locals_count,
                        exception_stack_base: stack_index(sf.exception_stack_base),
                        function_id: sf.function_id,
                        call_offset: sf.call_offset,
                        should_return: false,
                        is_parked: false,
                        namespace: sf.namespace,
                        is_initializer: sf.is_initializer,
                        result: sf.result,
                        import_from_module: sf.import_from_module,
                        generator: sf.generator,
                    }
                })
                .collect();
            self.current_frame = frames.pop().expect("task context contains no active frame");
            self.suspended_frames = frames;
        } else if let Some(coro_id) = coroutine_id {
            // The previous task's frames are already saved. A reused coroutine
            // must fail this new task and select its successor before the
            // exception can propagate.
            let HeapReadOutput::Coroutine(coro) = self.heap.read(coro_id) else {
                panic!("task coroutine_id doesn't point to a Coroutine")
            };
            let is_new = coro.get(self.heap).state == CoroutineState::New;
            // Release the handle before either branch: both go on to drop
            // references to this coroutine, and freeing it under a live
            // reader panics.
            drop(coro);
            if is_new {
                self.init_task_from_coroutine(coro_id).map_err(LoadTaskError::Other)?;
            } else {
                return Err(LoadTaskError::Reused(ExcType::cannot_reuse_already_awaited_coroutine()));
            }
        } else {
            // This shouldn't happen - task with no frames and no coroutine
            panic!("task has no frames and no coroutine_id");
        }

        Ok(())
    }

    /// Initializes the VM state to run a coroutine for a spawned task.
    ///
    /// Similar to exec_get_awaitable's coroutine handling, but for task initialization.
    fn init_task_from_coroutine(&mut self, coroutine_id: HeapId) -> Result<(), RunError> {
        debug_assert_eq!(self.frozen_frame_depth, 0, "previous task's frames must be saved");
        let HeapReadOutput::Coroutine(coro) = self.heap.read(coroutine_id) else {
            panic!("task coroutine_id doesn't point to a Coroutine")
        };

        // Check state
        if coro.get(self.heap).state != CoroutineState::New {
            return Err(ExcType::cannot_reuse_already_awaited_coroutine());
        }

        // Extract coroutine data
        let func_id = coro.get(self.heap).func_id;
        let globals = coro.get(self.heap).globals;
        let namespace_values: Vec<Value> = coro
            .get(self.heap)
            .namespace
            .iter()
            .map(|v| v.clone_with_heap(self))
            .collect();

        // Mark coroutine as Running
        coro.get_mut(self.heap).state = CoroutineState::Running;

        // Push locals onto stack and push frame directly (can't use start_coroutine_frame
        // because that needs a current frame for call_offset, but spawned tasks
        // don't have a parent frame — the coroutine is the root)
        let code = &self.interns.get_function(func_id).code;
        let locals_count = u16::try_from(namespace_values.len()).expect("coroutine namespace size exceeds u16");

        let stack_base = self.stack.len();
        self.stack.extend(namespace_values);

        let exc_stack_base = self.exception_stack.len();
        let namespace = function_namespace(globals, &*self.heap);
        self.current_frame = CallFrame::new_function(
            code,
            stack_base,
            locals_count,
            exc_stack_base,
            func_id,
            None, // No call position — this is the root frame for a spawned task
            namespace,
        );
        self.suspended_frames.clear();

        Ok(())
    }

    /// Resolves an external future with a value.
    ///
    /// Called by the host when an async external call completes. Looks up
    /// the `ExternalFuture` heap entry for `call_id`, transitions it to
    /// `Resolved(value)`, and delivers `value` to the awaiter (if any).
    pub fn resolve_future(&mut self, call_id: u32, value: Value) -> RunResult<()> {
        let call_id = CallId::new(call_id);

        let Some(future_id) = self.scheduler.take_pending_external(call_id) else {
            value.drop_with(self);
            return Ok(());
        };

        // Ensure future cleaned up on all paths
        let fut_val = Value::Ref(future_id);
        let this = self;
        defer_drop!(fut_val, this);

        let HeapReadOutput::ExternalFuture(fut) = this.heap.read(future_id) else {
            panic!("pending_externals entry doesn't point to an ExternalFuture")
        };

        // `asyncio.sleep(delay, result)`: the host's value was only the
        // wake-up signal, `result` is what the await produces.
        let value = match fut.get_mut(this.heap).sleep_result.take() {
            Some(result) => {
                value.drop_with(this);
                result
            }
            None => value,
        };
        let mut value_guard = DropGuard::new(value, this);
        let (value, this) = value_guard.as_parts_mut();

        let awaiter_and_value = match &mut fut.get_mut(this.heap).state {
            ExternalFutureState::Pending { awaiter } => awaiter.take().map(|a| (a, value.clone_with_heap(this.heap))),
            ExternalFutureState::Resolved(_) | ExternalFutureState::Failed(_) => {
                panic!("resolve_future: future was already resolved")
            }
        };

        let (value, this) = value_guard.into_parts();
        fut.get_mut(this.heap).state = ExternalFutureState::Resolved(value);

        if let Some((awaiter, value)) = awaiter_and_value {
            this.deliver_awaiter_success(awaiter, value)?;
        }
        Ok(())
    }

    /// Returns whether the wait's timeout awaitable has already settled.
    ///
    /// An inline host answer produces a settled timer, and a pending one can
    /// resolve before the wait is first awaited. Both mean the timeout elapsed.
    fn wait_timer_has_fired(&self, timer: Option<HeapId>) -> bool {
        let Some(timer) = timer else {
            return false;
        };

        match self.heap.read(timer) {
            HeapReadOutput::ExternalFuture(future) => matches!(
                future.get(self.heap).state,
                ExternalFutureState::Resolved(_) | ExternalFutureState::Failed(_)
            ),
            _ => false,
        }
    }

    /// Installs `timer` as `wait`'s timeout and returns the wait future so the
    /// caller can make it the pending call's value.
    ///
    /// Takes ownership of both values: the wait keeps the timer entry alive,
    /// and a pending timer keeps the wait alive through its [`Awaiter::WaitSlot`].
    /// An already-settled timer needs no awakener; the first await sees it as
    /// fired, which also makes a rejected host call count as a timeout.
    pub(crate) fn install_wait_timer(&mut self, wait: Value, timer: Value) -> Value {
        let Some(wait_id) = wait.into_ref_id() else {
            panic!("wait timer effect does not own a WaitFuture")
        };

        let Some(timer_id) = timer.into_ref_id() else {
            panic!("wait timer is not a heap reference")
        };

        let HeapReadOutput::WaitFuture(wait_future) = self.heap.read(wait_id) else {
            panic!("wait timer effect does not point to a WaitFuture")
        };

        match &mut wait_future.get_mut(self.heap).state {
            WaitFutureState::Unawaited(unawaited) => unawaited.timer = Some(timer_id),
            WaitFutureState::Pending(_) | WaitFutureState::Consumed => {
                unreachable!("wait() returns only after its timer is installed")
            }
        }

        drop(wait_future);

        let HeapReadOutput::ExternalFuture(timer_future) = self.heap.read(timer_id) else {
            panic!("wait timer is not an ExternalFuture")
        };

        let pending = matches!(
            timer_future.get(self.heap).state,
            ExternalFutureState::Pending { awaiter: None }
        );

        drop(timer_future);

        if pending {
            let slot = Awaiter::wait_slot(wait_id, timer_id, self.heap);
            let HeapReadOutput::ExternalFuture(timer_future) = self.heap.read(timer_id) else {
                panic!("wait timer is not an ExternalFuture")
            };

            let ExternalFutureState::Pending { awaiter } = &mut timer_future.get_mut(self.heap).state else {
                unreachable!("the timer was pending a moment ago")
            };

            *awaiter = Some(slot);
        }

        Value::Ref(wait_id)
    }

    /// Pushes `value` onto a blocked task's stack and queues it, returning the awakened task.
    /// Drops the value if the task is gone or its awaitable has already settled.
    fn deliver_value_to_task(&mut self, task_id: TaskId, value: Value) -> Option<TaskId> {
        if !self.scheduler.is_blocked(task_id) {
            value.drop_with(self);
            return None;
        }

        let task_is_current = self.scheduler.current_task_id() == Some(task_id) && !self.current_frame.is_parked;
        if task_is_current {
            self.stack.push(value);
        } else {
            self.scheduler.get_task_mut(task_id).stack.push(value);
        }
        self.scheduler.make_ready(task_id, Ok(()), self.heap);
        Some(task_id)
    }

    /// Stores `value` on the heap task `handle` and returns its waiters, or an
    /// empty list when the task already settled. The task keeps its own clone;
    /// the caller still owns `value`.
    fn record_task_success(&mut self, handle: HeapId, value: &Value) -> Vec<Awaiter> {
        let HeapReadOutput::Task(task) = self.heap.read(handle) else {
            panic!("record_task_success: handle is not a Task")
        };
        if !matches!(task.get(self.heap).state, TaskFutureState::Pending) {
            return Vec::new();
        }
        let value = value.clone_with_heap(self.heap);
        let task = task.get_mut(self.heap);
        task.state = TaskFutureState::Completed(value);
        mem::take(&mut task.awaiters)
    }

    /// Stores `error` on the heap task `handle` and returns its waiters, or an
    /// empty list when the task already settled.
    fn record_task_failure(&mut self, handle: HeapId, error: &RunError) -> RunResult<Vec<Awaiter>> {
        let HeapReadOutput::Task(task) = self.heap.read(handle) else {
            panic!("record_task_failure: handle is not a Task")
        };
        if !matches!(task.get(self.heap).state, TaskFutureState::Pending) {
            return Ok(Vec::new());
        }
        let error = error.checked_clone(&self.heap.tracker)?;
        let task = task.get_mut(self.heap);
        task.state = TaskFutureState::Failed(error);
        Ok(mem::take(&mut task.awaiters))
    }

    /// Delivers a value through nested gathers and tasks, queueing every
    /// terminal task that becomes ready. Returns the first awakened task, or
    /// `None` when every downstream already settled.
    fn deliver_awaiter_success(&mut self, awaiter: Awaiter, value: Value) -> RunResult<Option<TaskId>> {
        let this = self;
        let stack = vec![(awaiter, value)];
        defer_drop_mut!(stack, this);
        let mut first = None;
        while let Some((mut awaiter, mut value)) = stack.pop() {
            loop {
                match awaiter {
                    Awaiter::Task(task_id) => {
                        if let Some(awakened) = this.deliver_value_to_task(task_id, value) {
                            first.get_or_insert(awakened);
                        }
                        break;
                    }
                    Awaiter::GatherSlot { gather, source } => {
                        let gather_val = Value::Ref(gather);
                        defer_drop!(gather_val, this);
                        let HeapReadOutput::GatherFuture(outer) = this.heap.read(gather) else {
                            panic!("Awaiter::GatherSlot gather id is not a GatherFuture")
                        };
                        let Some(success) = outer.resolve_child(this, source, value) else {
                            break;
                        };
                        awaiter = success.awaiter;
                        value = Value::Ref(success.list_id);
                    }
                    Awaiter::WaitSlot { wait, source } => {
                        let wait_val = Value::Ref(wait);
                        defer_drop!(wait_val, this);
                        let Some((next, result)) = this.resolve_wait_child_success(wait, source, value)? else {
                            break;
                        };
                        awaiter = next;
                        value = result;
                    }
                    Awaiter::UserTask { task } => {
                        let task_val = Value::Ref(task);
                        defer_drop!(task_val, this);
                        let mut waiters = this.record_task_success(task, &value);
                        if waiters.is_empty() {
                            value.drop_with(this);
                            break;
                        }
                        let last = waiters.pop().expect("waiters is not empty");
                        for waiter in waiters {
                            stack.push((waiter, value.clone_with_heap(this)));
                        }
                        stack.push((last, value));
                        break;
                    }
                }
            }
        }
        Ok(first)
    }

    /// Fails each downstream in the awaiter chain and queues its terminal task
    /// to raise `error`. A failing child of `wait` does not propagate: it marks
    /// the wait failed and the wait completes with its result tuple instead.
    /// Returns the first awakened task, or `None` if everything already
    /// settled.
    fn deliver_awaiter_failure(&mut self, awaiter: Awaiter, error: RunError) -> RunResult<Option<TaskId>> {
        let mut stack = vec![(awaiter, error)];
        let mut first = None;
        while let Some((mut awaiter, error)) = stack.pop() {
            loop {
                match awaiter {
                    Awaiter::Task(target) => {
                        if !self.scheduler.is_blocked(target) {
                            break;
                        }
                        self.scheduler.make_ready(target, Err(error), self.heap);
                        first.get_or_insert(target);
                        break;
                    }
                    Awaiter::GatherSlot { gather, .. } => {
                        let HeapReadOutput::GatherFuture(outer) = self.heap.read(gather) else {
                            panic!("Awaiter::GatherSlot gather id is not a GatherFuture")
                        };
                        let next = outer.fail(self.heap, &error);
                        drop(outer);
                        // The slot owned an inc_ref on the gather; `fail` hands
                        // back only the gather's own waiter.
                        self.heap.dec_ref(gather);
                        let Some(next) = next? else {
                            break;
                        };
                        awaiter = next;
                    }
                    Awaiter::WaitSlot { wait, source } => {
                        let wait_val = Value::Ref(wait);
                        let this = &mut *self;
                        defer_drop!(wait_val, this);
                        let Some((next, result)) = this.resolve_wait_child_failure(wait, source, &error)? else {
                            break;
                        };
                        if let Some(awakened) = this.deliver_awaiter_success(next, result)? {
                            first.get_or_insert(awakened);
                        }
                        break;
                    }
                    Awaiter::UserTask { task } => {
                        let task_val = Value::Ref(task);
                        let this = &mut *self;
                        defer_drop!(task_val, this);
                        let mut waiters = this.record_task_failure(task, &error)?;
                        if waiters.is_empty() {
                            break;
                        }
                        let last = waiters.pop().expect("waiters is not empty");
                        let additional = waiters.len().saturating_add(1);
                        let required = error
                            .clone_allocation_size()
                            .saturating_mul(waiters.len())
                            .saturating_add(
                                stack
                                    .capacity()
                                    .saturating_add(additional)
                                    .saturating_mul(mem::size_of::<(Awaiter, RunError)>()),
                            );
                        // Refcounts are undefined after a resource error, so the
                        // awaiters left unreleased here need no cleanup.
                        this.heap.tracker.check_allocation(required)?;
                        stack.reserve_exact(additional);
                        for waiter in waiters {
                            stack.push((waiter, error.clone()));
                        }
                        stack.push((last, error));
                        break;
                    }
                }
            }
        }
        Ok(first)
    }

    /// Records a host rejection and queues the task that must raise it.
    /// Task selection waits until the whole batch has been ingested.
    pub fn fail_future(&mut self, call_id: u32, error: RunError) -> RunResult<()> {
        let Some(future_id) = self.scheduler.take_pending_external(CallId::new(call_id)) else {
            return Ok(());
        };
        let fut_val = Value::Ref(future_id);
        let this = self;
        defer_drop!(fut_val, this);

        let HeapReadOutput::ExternalFuture(fut) = this.heap.read(future_id) else {
            panic!("pending_externals entry doesn't point to an ExternalFuture")
        };
        let awaiter = match mem::replace(
            &mut fut.get_mut(this.heap).state,
            ExternalFutureState::Failed(error.clone()),
        ) {
            ExternalFutureState::Pending { awaiter } => awaiter,
            ExternalFutureState::Resolved(_) | ExternalFutureState::Failed(_) => {
                panic!("fail_future: future was already resolved")
            }
        };
        // A failed sleep never produces its result.
        let sleep_result = fut.get_mut(this.heap).sleep_result.take();
        drop(fut);
        sleep_result.drop_with(this);
        if let Some(awaiter) = awaiter {
            this.deliver_awaiter_failure(awaiter, error)?;
        }
        Ok(())
    }

    /// Allocates an `ExternalFuture` for `call_id` and pushes a `Value::Ref`
    /// to it on the VM stack.
    ///
    /// The scheduler indexes `call_id -> future_id` (with its own inc_ref) so
    /// host resolutions can find the heap entry; the `Value::Ref` pushed onto
    /// the stack is the user's reference, which travels with the value until
    /// it's awaited or dropped.
    pub fn add_pending_call(&mut self, call_id: CallId) {
        self.push_pending_future(call_id, None);
    }

    /// Like [`Self::add_pending_call`], for a host answering `asyncio.sleep`
    /// with a future: the awaitable resolves with `result`, the value the
    /// call was given, rather than with whatever the host resolves it with.
    pub(crate) fn add_pending_sleep(&mut self, call_id: CallId, result: Value) {
        self.push_pending_future(call_id, Some(result));
    }

    /// Allocates the pending `ExternalFuture`, indexes it for the host's
    /// resolution and pushes it as the call's value.
    fn push_pending_future(&mut self, call_id: CallId, sleep_result: Option<Value>) {
        let value = self.allocate_pending_future(call_id, sleep_result);
        self.push(value);
    }

    /// Allocates an `ExternalFuture` for `call_id`, registers it with the
    /// scheduler, and returns the owned `Value::Ref` without pushing it.
    pub(crate) fn allocate_pending_future(&mut self, call_id: CallId, sleep_result: Option<Value>) -> Value {
        let future_id = self
            .heap
            .allocate(HeapData::ExternalFuture(Box::new(ExternalFuture::new_pending(
                call_id,
                sleep_result,
            ))));
        self.scheduler.add_pending_external(call_id, future_id, self.heap);
        Value::Ref(future_id)
    }

    /// Allocates an `ExternalFuture` already resolved with `value`, for an OS
    /// call the host answered immediately (a `wait` timer).
    ///
    /// Nothing is registered with the scheduler — awaiting the future hands the
    /// value straight back, and dropping it unawaited releases the value like
    /// any other awaitable. The call id is allocated rather than reused so it
    /// stays unique if the future is ever inspected.
    pub(crate) fn settled_awaitable(&mut self, value: Value) -> Value {
        self.allocate_settled_future(value, false)
    }

    /// Like [`Self::settled_awaitable`], for an `asyncio.sleep` that finished
    /// before its await; awaiting it still lets the other ready tasks run.
    pub(crate) fn settled_sleep(&mut self, value: Value) -> Value {
        self.allocate_settled_future(value, true)
    }

    /// Allocates a resolved `ExternalFuture` under a fresh call id.
    fn allocate_settled_future(&mut self, value: Value, is_sleep: bool) -> Value {
        let call_id = self.allocate_call_id();
        let future = ExternalFuture {
            call_id,
            state: ExternalFutureState::Resolved(value),
            sleep_result: None,
            is_sleep,
        };
        Value::allocate(future, self.heap)
    }

    /// Raises `exc` uncatchably at the suspension point, for hosts enforcing
    /// a limit while execution is suspended.
    ///
    /// A `ResolveFutures` snapshot is parked when the last runnable task
    /// finished with the rest still blocked, so the VM holds a placeholder
    /// frame and every real frame lives in the scheduler. Raising there would
    /// point the traceback at line 1, so the main task is reloaded first: it
    /// is always alive while futures are pending, and its `await` is the
    /// suspension the user sees.
    pub fn abort(&mut self, exc: MontyException) -> RunResult<FrameExit> {
        let main = TaskId::default();
        if self.current_frame.is_parked && self.scheduler.main_task().is_some_and(|task| !task.frames.is_empty()) {
            self.scheduler.set_current_task(Some(main));
            self.load_or_init_task(main).map_err(LoadTaskError::into_inner)?;
        }
        self.resume_with_exception(RunError::uncatchable(exc))
    }

    /// Returns whether a host answer for `call_id` has no consumer.
    ///
    /// Unknown and already-settled calls are dropped, as is the wait timer,
    /// whose value only signals that the timer fired. Other wait inputs keep
    /// their value for a later `await future`, so they are still converted.
    fn future_result_is_ignored(&self, call_id: u32) -> bool {
        let Some(future_id) = self.scheduler.pending_external(CallId::new(call_id)) else {
            return true;
        };
        let HeapReadOutput::ExternalFuture(future) = self.heap.read(future_id) else {
            return false;
        };
        let wait_id = match &future.get(self.heap).state {
            ExternalFutureState::Pending {
                awaiter: Some(Awaiter::WaitSlot { wait, .. }),
            } => Some(*wait),
            ExternalFutureState::Pending { .. } => None,
            ExternalFutureState::Resolved(_) | ExternalFutureState::Failed(_) => return true,
        };
        drop(future);
        wait_id.is_some_and(|wait_id| self.is_wait_timer(wait_id, future_id))
    }

    /// Returns whether `future_id` is the timer of the wait future at `wait_id`.
    fn is_wait_timer(&self, wait_id: HeapId, future_id: HeapId) -> bool {
        let HeapReadOutput::WaitFuture(wait) = self.heap.read(wait_id) else {
            return false;
        };
        match &wait.get(self.heap).state {
            WaitFutureState::Unawaited(unawaited) => unawaited.timer == Some(future_id),
            WaitFutureState::Pending(pending) => pending.timer == Some(future_id),
            WaitFutureState::Consumed => false,
        }
    }

    /// Caches host results and wakes their awaiters without executing bytecode.
    /// Eager results have no awaiter yet; their following `await` reads the cached result.
    ///
    /// Delivery is charged to the execution clock: resolving a large batch builds
    /// Python objects and wakes tasks, so it must not escape the time budget.
    /// The memory limit is re-checked too, since the batch may have allocated heavily.
    pub fn apply_future_results(&mut self, results: Vec<(u32, ExtFunctionResult)>) -> RunResult<()> {
        self.heap.tracker.on_execution_start();
        let result = self.apply_future_results_inner(results);
        self.heap.tracker.on_execution_stop();
        result?;
        self.heap.tracker.check_memory_time().map_err(RunError::from)
    }

    /// Applies a host result batch; `apply_future_results` owns clock accounting.
    fn apply_future_results_inner(&mut self, results: Vec<(u32, ExtFunctionResult)>) -> RunResult<()> {
        for (call_id, ext_result) in results {
            match ext_result {
                ExtFunctionResult::Return(obj) => {
                    // A resource error is a `MemoryError` here as in `resume`,
                    // so a large host value is not misreported as a bad type.
                    let value = if self.future_result_is_ignored(call_id) {
                        Value::None
                    } else {
                        obj.to_value(self).map_err(|e| match e {
                            InvalidInputError::Resource(err) => RunError::from(err),
                            other @ InvalidInputError::InvalidType(_) => RunError::from(MontyException::runtime_error(
                                format!("Invalid return value for call {call_id}: {other}"),
                            )),
                        })?
                    };
                    self.resolve_future(call_id, value)?;
                }
                ExtFunctionResult::Error(exc) => self.fail_future(call_id, RunError::from(exc))?,
                ExtFunctionResult::Future(_) => {}
                ExtFunctionResult::NotFound(function_name) => {
                    self.fail_future(call_id, ExtFunctionResult::not_found_exc(&function_name))?;
                }
                ExtFunctionResult::ModuleFile(_) => {
                    self.fail_future(call_id, ExcType::module_file_for_non_import())?;
                }
            }
        }
        Ok(())
    }

    /// Ingests a host batch, then resumes tasks in resolution order for both values and errors.
    /// With no runnable task, yields the remaining pending call IDs to the host.
    /// Returns an internal error if neither runnable tasks nor pending calls remain.
    pub fn resume_with_resolved_futures(&mut self, results: Vec<(u32, ExtFunctionResult)>) -> RunResult<FrameExit> {
        self.apply_future_results(results)?;
        if let Some(next_task_id) = self.scheduler.next_ready_task() {
            match self.activate_task(next_task_id) {
                Ok(true) => return self.run_external(),
                Ok(false) => {}
                Err(error) => return self.resume_with_exception(error),
            }
        }

        let pending_call_ids = self.scheduler.pending_call_ids();

        if pending_call_ids.is_empty() {
            // A stalled turn loses one `feed_run`, aborting loses the session.
            Err(RunError::internal(
                "asyncio scheduler stalled: no ready tasks and no pending external calls",
            ))
        } else {
            Ok(FrameExit::ResolveFutures(pending_call_ids))
        }
    }
}

/// One gather part-way through being committed — a frame of the walk in
/// [`VM::commit_gather_tree`], and the reason that walk needs no native stack.
///
/// Everything the recursive commit held in local variables lives here instead:
/// the items handled so far, and where in `items` to resume once the nested
/// gather this frame descended into has settled.
struct GatherCommit {
    /// The gather being committed. Borrowed — the reference is owned by the
    /// parent gather's `items`, or for the root by the awaited value itself.
    gather: HeapId,
    /// Owned awaiter, installed on the gather when it parks in `Awaited` and
    /// dropped when it settles synchronously. `Awaiter::GatherSlot` carries an
    /// inc_ref on the parent gather (see [`Awaiter`]).
    awaiter: Awaiter,
    /// Slot in the parent frame's `results` that this gather fills; `None` for
    /// the root, whose result goes to the `await` site instead.
    parent_slot: Option<usize>,
    /// Next index into the gather's `items` to commit.
    next: usize,
    /// Result slots, one per item, in `items` order. Owned values.
    results: Vec<Option<Value>>,
    /// Children committed but not yet settled → the slots they fill.
    pending_children: PendingChildren,
}

impl GatherCommit {
    /// Records the outcome of the nested gather this frame descended into and
    /// resumes at the following item.
    ///
    /// A nested gather that settled synchronously fills its slot like any other
    /// ready item; one that parked joins `pending_children`, so a later
    /// resolution reaches this gather through [`HeapReadMut::resolve_child`].
    fn resume_after_child(&mut self, child: HeapId, slot: usize, poll: Poll<Value>) {
        match poll {
            Poll::Ready(value) => self.results[slot] = Some(value),
            Poll::Pending => {
                self.pending_children.insert(child, smallvec![slot]);
            }
        }
        self.next = slot + 1;
    }
}

impl<C: ContainsHeap> DropWithContext<C> for GatherCommit {
    fn drop_with(self, heap: &mut C) {
        self.results.drop_with(heap);
        self.awaiter.drop_with(heap);
    }
}

/// Preflights the commit stack's next reallocation against `max_memory`.
///
/// A `Vec` grows by allocating the new buffer while the old one is still live,
/// so one growth part-way through a deep walk can add several MiB at once —
/// enough to clear the allocator's hard ceiling between two periodic checks,
/// which kills the worker rather than ending the run.
fn check_commit_stack_growth(len: usize, capacity: usize, tracker: &ResourceTracker) -> Result<(), ResourceError> {
    if len == capacity {
        tracker.check_allocation(2 * capacity * size_of::<GatherCommit>())
    } else {
        Ok(())
    }
}

/// Polls a gather that may already have settled, returning `None` when it is
/// still `Pending` and so needs committing.
///
/// Shared by the `await` site and the commit walk, which face the same four
/// states: a cached result to replay, a cached error to re-raise, an in-flight
/// gather someone else owns, or work to do.
fn poll_settled_gather<'h>(
    gather: &HeapRead<'h, GatherFuture>,
    heap: &HeapReader<'h>,
) -> Result<Option<Value>, RunError> {
    match &gather.get(heap).state {
        GatherState::Pending => Ok(None),
        GatherState::Completed(value) => Ok(Some(value.clone_with_heap(heap))),
        GatherState::Failed(err) => Err(err.clone()),
        // TODO: support concurrent re-await (CPython does).
        GatherState::Awaited(_) => Err(SimpleException::new_msg(
            ExcType::RuntimeError,
            "cannot reuse gather that is currently being awaited",
        )
        .into()),
    }
}

/// Outcome of [`HeapReadMut::resolve_child`] when a gather has finished driving
/// its children successfully.
///
/// `list_id` is the cached result list to hand back; `waiter` is the
/// downstream that should receive it.
pub(crate) struct GatherSuccess {
    pub list_id: HeapId,
    pub awaiter: Awaiter,
}

impl<'h> HeapReadMut<'h, GatherFuture> {
    /// Caches `list_id` as the gather's successful result.
    ///
    /// Inc_refs `list_id` so the cached state and the caller both own a ref
    /// to the resulting list, then overwrites the state with
    /// `GatherState::Completed(list_id)`. Used directly by
    /// [`VM::await_gather_future`] for the synchronous-completion paths
    /// (empty gather, all externals already resolved); on the async path the
    /// transition happens inside [`Self::resolve_child`].
    pub(crate) fn cache_result(&self, heap: &mut HeapReader<'h>, list_id: HeapId) {
        heap.inc_ref(list_id);
        self.get_mut(heap).state = GatherState::Completed(Value::Ref(list_id));
    }

    /// Records a child's value in its result slots, completing the gather when no children remain.
    /// Returns the completed result and awaiter, or `None` while other children are pending.
    /// A gather that already failed discards later values while its siblings continue running.
    fn resolve_child(&self, vm: &mut VM<'h>, child_id: HeapId, value: Value) -> Option<GatherSuccess> {
        // A sibling failed (or the commit pass rolled back) while this child
        // was still running: it has a result, and nowhere for it to go.
        // `Pending` is not reachable — a child only exists once awaited.
        match &self.get(vm.heap).state {
            GatherState::Awaited(_) => {}
            GatherState::Completed(_) | GatherState::Failed(_) => {
                value.drop_with(vm.heap);
                return None;
            }
            GatherState::Pending => panic!("resolve_child called on a gather that was never awaited"),
        }

        // Remove this child's slot-index mapping.
        let indices: SmallVec<[usize; 1]> = self
            .get_mut(vm.heap)
            .as_awaited_mut()
            .expect("resolve_child called on non-Awaited gather")
            .pending_children
            .remove(&child_id)
            .expect("resolve_child: child not registered with this gather");

        // Take `results` out so the writes can do their clones (which need
        // `&Heap` access) without fighting the `&mut`-chain that
        // `as_awaited_mut` requires. We put it back into the gather right
        // after, before the completion scan.
        let mut results = mem::take(
            &mut self
                .get_mut(vm.heap)
                .as_awaited_mut()
                .expect("resolve_child called on non-Awaited gather")
                .results,
        );
        if let Some((last, init)) = indices.split_last() {
            for &idx in init {
                results[idx] = Some(value.clone_with_heap(vm.heap));
            }
            results[*last] = Some(value);
        } else {
            value.drop_with(vm.heap);
        }

        // Restore results and check completion.
        let awaited = self
            .get_mut(vm.heap)
            .as_awaited_mut()
            .expect("gather still Awaited after recording child resolution");
        awaited.results = results;

        if !awaited.pending_children.is_empty() {
            return None;
        }

        // All children resolved successfully — build the result list.
        // Extract this gather's awaiter (transferred into the returned
        // `GatherSuccess`); the `Awaited` state remains in place until
        // `cache_result` overwrites it, but its `awaiter` field is now the
        // placeholder so dropping the `Awaited` payload won't double-drop
        // the owned `Awaiter`.
        let results = mem::take(&mut awaited.results);
        let awaiter = mem::replace(&mut awaited.awaiter, Awaiter::Task(TaskId::default()));
        let results: Vec<Value> = results
            .into_iter()
            .map(|r| r.expect("all results filled when gather is complete"))
            .collect();
        let list_id = vm.heap.allocate(HeapData::List(List::new(results)));
        self.cache_result(vm.heap, list_id);
        Some(GatherSuccess { list_id, awaiter })
    }

    /// Caches the first failure and transfers the gather's waiter to the caller.
    /// Returns `None` if already settled. Children keep running and retain their references
    /// to this gather, so none can free it while the caller holds this heap reader.
    fn fail(&self, heap: &mut HeapReader<'h>, error: &RunError) -> RunResult<Option<Awaiter>> {
        if self.get(heap).as_awaited().is_none() {
            return Ok(None);
        }
        let error = error.checked_clone(&heap.tracker)?;
        let GatherState::Awaited(awaited) = mem::replace(&mut self.get_mut(heap).state, GatherState::Failed(error))
        else {
            unreachable!("checked above")
        };
        awaited.results.drop_with(heap);
        Ok(Some(awaited.awaiter))
    }
}

/// Arguments of a wait's first await while [`VM::commit_wait_unawaited`] validates them.
///
/// Every early return must release the input set, the `return_when` value and
/// the timer exactly once; the guard keeps that cleanup out of each branch.
struct WaitCommitArgs {
    fs: Option<Value>,
    return_when: Option<Value>,
    timer: Option<HeapId>,
}

impl<'h> DropWithContext<VM<'h>> for WaitCommitArgs {
    fn drop_with(self, vm: &mut VM<'h>) {
        if let Some(fs) = self.fs {
            fs.drop_with(vm);
        }

        if let Some(return_when) = self.return_when {
            return_when.drop_with(vm);
        }

        if let Some(timer) = self.timer {
            vm.drop_wait_timer(timer);
        }
    }
}

/// Names a single awaitable passed where `asyncio.wait` expects an iterable.
fn single_waitable_label(value: &Value, heap: &HeapReader<'_>) -> Option<&'static str> {
    let Value::Ref(id) = value else {
        return None;
    };
    Some(match heap.read(*id) {
        HeapReadOutput::Task(_) => "Task",
        HeapReadOutput::ExternalFuture(_) => "Future",
        HeapReadOutput::Coroutine(_) | HeapReadOutput::WaitFuture(_) => "coroutine",
        HeapReadOutput::GatherFuture(_) => "GatheringFuture",
        _ => return None,
    })
}

/// Rejects `asyncio.wait` elements that cannot be waited on, in CPython's order.
///
/// A coroutine anywhere in the set is reported before any other bad element,
/// because CPython scans for coroutines before attaching callbacks. A host
/// future another task already awaits has no free awaiter slot.
fn validate_wait_entries(entries: &[Value], vm: &VM<'_>) -> RunResult<()> {
    let kind = |value: &Value| match value {
        Value::Ref(id) => match vm.heap.read(*id) {
            HeapReadOutput::Coroutine(_) | HeapReadOutput::WaitFuture(_) => WaitEntry::Coroutine,
            HeapReadOutput::Task(_) => WaitEntry::Input,
            HeapReadOutput::ExternalFuture(future) => {
                if matches!(
                    future.get(vm.heap).state,
                    ExternalFutureState::Pending { awaiter: Some(_) }
                ) {
                    WaitEntry::Busy
                } else {
                    WaitEntry::Input
                }
            }
            _ => WaitEntry::Other,
        },
        _ => WaitEntry::Other,
    };

    if entries.iter().any(|value| kind(value) == WaitEntry::Coroutine) {
        let message = "Passing coroutines is forbidden, use tasks explicitly.";
        return Err(SimpleException::new_msg(ExcType::TypeError, message).into());
    }
    if let Some(value) = entries.iter().find(|value| kind(value) == WaitEntry::Other) {
        return Err(ExcType::wait_input_not_future(&value.py_type_name(vm)));
    }
    if entries.iter().any(|value| kind(value) == WaitEntry::Busy) {
        return Err(ExcType::cannot_reuse_already_awaited_future());
    }
    Ok(())
}

/// How `asyncio.wait` classifies one element of `fs`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitEntry {
    /// A coroutine or another wait, which CPython refuses outright.
    Coroutine,
    /// A task or a host future with a free awaiter slot.
    Input,
    /// A pending host future that something else already awaits.
    Busy,
    /// Anything else; CPython fails attaching its done callback.
    Other,
}

/// Parses `asyncio.wait`'s `return_when` argument.
///
/// CPython tests membership in the three constants with `==`, so an object that
/// compares equal is accepted and an object that merely stringifies to one is
/// not. Use Python equality here rather than `str()` to preserve that.
fn parse_wait_condition(value: Option<&Value>, vm: &mut VM<'_>) -> RunResult<WaitCondition> {
    let Some(value) = value else {
        return Ok(WaitCondition::AllCompleted);
    };
    for (name, condition) in [
        (StaticStrings::FirstCompleted, WaitCondition::FirstCompleted),
        (StaticStrings::FirstException, WaitCondition::FirstException),
        (StaticStrings::AllCompleted, WaitCondition::AllCompleted),
    ] {
        let constant = Value::InternString(vm.interns.intern_static(name));
        if value.py_eq_operator(&constant, vm)? {
            return Ok(condition);
        }
    }
    let rendered = value.py_str(vm)?;
    defer_drop!(rendered, vm);
    let text = rendered.as_str(vm).expect("str() always returns a string");
    let prefix = "Invalid return_when value: ";
    let mut message = StringBuilder::with_capacity(prefix.len().saturating_add(text.len()), &vm.heap.tracker)?;
    message.push_str(prefix)?;
    message.push_str(text)?;
    let message = message.finish_raw()?;
    Err(SimpleException::new(ExcType::ValueError, Some(message)).into())
}

/// Returns whether a wait input has settled and whether it failed.
fn wait_child_status(heap: &HeapReader<'_>, id: HeapId) -> (bool, bool) {
    match heap.read(id) {
        HeapReadOutput::Task(task) => match &task.get(heap).state {
            TaskFutureState::Completed(_) => (true, false),
            TaskFutureState::Failed(_) => (true, true),
            TaskFutureState::Pending => (false, false),
        },
        HeapReadOutput::ExternalFuture(future) => match &future.get(heap).state {
            ExternalFutureState::Resolved(_) => (true, false),
            ExternalFutureState::Failed(_) => (true, true),
            ExternalFutureState::Pending { .. } => (false, false),
        },
        _ => unreachable!("wait inputs are validated tasks or futures"),
    }
}

#[cfg(test)]
mod tests {
    use monty_types::ResourceLimits;

    use super::*;
    use crate::{
        heap::Heap,
        run::{Program, SessionTables},
    };

    #[test]
    fn over_budget_failure_leaves_task_and_gather_pending() {
        let mut heap = Heap::new(16, ResourceTracker::default());
        Program::for_tests().with_test_vm(&mut heap, &mut SessionTables::default(), |vm| {
            let future = vm
                .heap
                .allocate(HeapData::ExternalFuture(Box::new(ExternalFuture::new_pending(
                    CallId::new(1),
                    None,
                ))));
            let task = vm
                .heap
                .allocate(HeapData::Task(Box::new(TaskFuture::new(None, future, String::new()))));
            let gather = vm.heap.allocate(HeapData::GatherFuture(Box::new(GatherFuture {
                items: vec![task],
                state: GatherState::Awaited(AwaitedGather {
                    awaiter: Awaiter::Task(TaskId::default()),
                    pending_children: PendingChildren::from_iter([(task, smallvec![0])]),
                    results: vec![None],
                }),
            })));
            let error = SimpleException::new_msg(ExcType::SystemExit, "bye").into();
            vm.heap.tracker.tighten_limits(&ResourceLimits::default().max_memory(1));
            let task_error = vm.record_task_failure(task, &error).unwrap_err();
            assert!(matches!(task_error, RunError::UncatchableExc(e) if e.exc.exc_type() == ExcType::MemoryError));
            assert!(!vm.heap.read_as::<TaskFuture>(task).unwrap().get(vm.heap).is_done());
            let outer = vm.heap.read_as::<GatherFuture>(gather).unwrap();
            let gather_error = outer.fail(vm.heap, &error).unwrap_err();
            assert!(matches!(gather_error, RunError::UncatchableExc(e) if e.exc.exc_type() == ExcType::MemoryError));
            assert!(outer.get(vm.heap).as_awaited().is_some());
            drop(outer);
            vm.heap.dec_ref(gather);
        });
    }
}
