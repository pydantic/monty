//! Suspended tasks, context exits and cancellation on the live and restored branches.

use monty::{Dump, MontyRun, RunProgress, Session, SessionRef, dump};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, PrintWriter, ResourceTracker,
};

use super::{drive_to_resolve_futures, resolve_name_lookups, start_external};

/// Return the encoded size and two independent continuations, one live and one restored.
fn checkpoint_branches(progress: RunProgress) -> (usize, [RunProgress; 2]) {
    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected a running session");
    };
    (bytes.len(), [progress, *restored])
}

/// Measure growth between two checkpoints so fixed program and session costs cancel out.
#[test]
fn compact_task_checkpoints_scale_with_live_state() {
    let checkpoint_size = |count: u16| {
        let code = format!(
            r"
import asyncio
async def child():
    return await exchange()
tasks = [asyncio.create_task(child()) for _ in range({count})]
assert await asyncio.gather(*tasks) == list(range({count}))
"
        );
        let (wait, ids) = drive_to_resolve_futures(start_external(&code));
        assert_eq!(ids.len(), usize::from(count));
        let (size, branches) = checkpoint_branches(RunProgress::ResolveFutures(wait));
        for branch in branches {
            let replies = (0..count)
                .zip(&ids)
                .rev()
                .map(|(index, &id)| (id, ExtFunctionResult::Return(MontyObject::int(index.into()))))
                .collect();
            let result = branch
                .into_resolve_futures()
                .unwrap()
                .resume(replies, PrintWriter::Disabled)
                .unwrap();
            assert_eq!(result.into_complete().unwrap(), MontyObject::none());
        }
        size
    };
    // Each child used to add over 1,100 bytes. Allow room for wider IDs.
    let growth = checkpoint_size(40) - checkpoint_size(8);
    assert!(growth < 32 * 800, "32 additional tasks added {growth} bytes");
}

/// A settled sleep still yields to the ready queue after restoring the host checkpoint.
#[test]
fn restored_settled_sleep_yields_to_a_ready_task() {
    let progress = start_external(
        r"
import asyncio
events = []
async def child():
    events.append('child')
async def main():
    ready = asyncio.sleep(0, 42)
    task = asyncio.create_task(child())
    checkpoint()
    assert await ready == 42
    assert events == ['child']
    await task
    return True
asyncio.run(main())
",
    );
    let (_, branches) = checkpoint_branches(progress);
    for branch in branches {
        let call = branch.into_function_call().unwrap();
        assert_eq!(call.function_name, "checkpoint");
        let result = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
        assert_eq!(result.into_complete().unwrap(), MontyObject::bool(true));
    }
}

/// The sibling parks the pattern's descriptor frame in the scheduler during the dump.
#[test]
fn restored_task_keeps_descriptor_match_result() {
    let (wait, ids) = drive_to_resolve_futures(start_external(
        r"
import asyncio
async def read():
    return await exchange()
class Record:
    @property
    def value(self):
        return asyncio.run(read())
async def inspect():
    match Record():
        case Record(value=42):
            return True
        case _:
            return False
assert await asyncio.gather(inspect(), read()) == [True, 7]
",
    ));
    let [first, second] = ids[..] else {
        panic!("expected two pending calls")
    };
    let (_, branches) = checkpoint_branches(RunProgress::ResolveFutures(wait));
    for branch in branches {
        let replies = vec![
            (second, ExtFunctionResult::Return(MontyObject::int(7))),
            (first, ExtFunctionResult::Return(MontyObject::int(42))),
        ];
        let result = branch
            .into_resolve_futures()
            .unwrap()
            .resume(replies, PrintWriter::Disabled)
            .unwrap();
        assert_eq!(result.into_complete().unwrap(), MontyObject::none());
    }
}

/// Native async context exits suspend through all non-local paths, including restored frames.
#[test]
fn native_async_context_exit_paths_restore() {
    let source = r"
import asyncio
trace = []
class C:
    async def __aenter__(self):
        await pulse()
        return [1, 2]
    async def __aexit__(self, kind, value, tb):
        assert tb is None
        trace.append('normal' if value is None else str(value))
        await pulse()
        return True
async def work():
    for i in [0]:
        async with C() as (x, y), C():
            assert x + y == 3
            break
    async with C():
        raise ValueError('suppressed')
    async with C():
        return 7
assert asyncio.run(work()) == 7
assert trace == ['normal', 'normal', 'suppressed', 'normal']
True
";
    let mut progress = start_external(source);
    let mut cuts = 0;
    loop {
        match progress {
            RunProgress::FunctionCall(call) => {
                let id = call.call_id;
                let waiting = call.resume_pending(PrintWriter::Stdout).unwrap();
                let bytes = dump("context.py", None, &[], SessionRef::Running(&waiting)).unwrap();
                // Dispose the original independently; continue only from a fresh restoration.
                waiting
                    .into_resolve_futures()
                    .unwrap()
                    .abort(
                        MontyException::new(ExcType::RuntimeError, Some("abandoned".to_owned())),
                        PrintWriter::Stdout,
                    )
                    .unwrap_err();
                let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
                    panic!("running context snapshot")
                };
                progress = resolve_name_lookups(
                    restored
                        .into_resolve_futures()
                        .unwrap()
                        .resume(
                            vec![(id, ExtFunctionResult::Return(MontyObject::none()))],
                            PrintWriter::Stdout,
                        )
                        .unwrap(),
                )
                .unwrap();
                cuts += 1;
            }
            RunProgress::Complete(value) => {
                assert_eq!(value, MontyObject::bool(true));
                assert_eq!(cuts, 8);
                break;
            }
            other => panic!("unexpected progress: {other:?}"),
        }
    }
}

/// Async context protocol results retain ordinary await validation.
#[test]
fn native_async_context_rejects_sync_generator() {
    let source = r"
import asyncio
class C:
    def __aenter__(self):
        yield 1
    async def __aexit__(self, kind, value, tb):
        return False
async def work():
    async with C():
        pass
asyncio.run(work())
";
    let runner = MontyRun::new(source.to_owned(), "context.py", vec![], CompileOptions::default()).unwrap();
    let error = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::TypeError);
}

/// The cancellation message survives a host checkpoint before the child runs.
#[test]
fn public_task_keyword_cancellation_snapshot() {
    let progress = start_external(
        r"
import asyncio
async def child():
    assert False, 'cancelled before first activation'
async def main():
    task = asyncio.create_task(child())
    assert task.cancel(msg='stop now')
    checkpoint()
    try:
        await task
    except asyncio.CancelledError as exc:
        return exc.args
    assert False, 'cancelled task returned normally'
asyncio.run(main())
",
    );
    let (_, branches) = checkpoint_branches(progress);
    for progress in branches {
        let call = progress.into_function_call().unwrap();
        assert_eq!(call.function_name, "checkpoint");
        let result = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
        assert_eq!(
            result.into_complete().unwrap(),
            MontyObject::tuple([MontyObject::string("stop now".to_owned())])
        );
    }
}

/// Cancelling a restored private waiter must leave the next consumer and its queue intact.
/// A handle from the drained scope cannot be reused after the same owner reopens it.
#[test]
fn restored_scope_cancellation_preserves_queue_order_and_scope_identity() {
    let progress = start_external(
        r"
import asyncio

async def consumer(q, name):
    try:
        return await asyncio._queue_get(q)
    finally:
        log.append(name)

async def main():
    asyncio._scope()
    q = asyncio._queue(1)
    a = asyncio._spawn(consumer(q, 'a'))
    b = asyncio._spawn(consumer(q, 'b'))
    await exchange('waiters')
    asyncio._cancel(a)
    try:
        await a
    except asyncio.CancelledError:
        pass
    else:
        assert False
    await asyncio._queue_put(q, 'one')
    assert await b == 'one'
    assert await asyncio._drain() == []
    assert log == ['a', 'b']
    asyncio._scope()
    try:
        await b
    except ValueError as exc:
        assert str(exc) == 'foreign child handle'
    else:
        assert False
    assert await asyncio._drain() == []
    return True

log = []
asyncio.run(main())
",
    );
    check_scope_checkpoints(progress, 1);
}

/// A queued cycle keeps the same queue, group and scope identities across a checkpoint.
#[test]
fn restored_queue_preserves_active_group_and_scope_aliases() {
    let progress = start_external(
        r"
import asyncio
import anyio

async def main():
    queue = asyncio.Queue(1)
    async with asyncio.TaskGroup() as group:
        with anyio.CancelScope(shield=True) as scope:
            await queue.put((queue, group, scope))
            await exchange('queued')
            q, g, s = await queue.get()
            assert q is queue and g is group and s is scope
            assert s.shield
            q.task_done()
            await queue.join()
    return True

asyncio.run(main())
",
    );
    check_scope_checkpoints(progress, 1);
}

/// The child's shielded host call must finish before the parent's scope suppresses cancellation.
#[test]
fn restored_scope_drain_waits_for_shielded_cleanup() {
    let progress = start_external(
        r"
import asyncio
import anyio

events = []

async def child(q, scope):
    try:
        await q.get()
    finally:
        with anyio.CancelScope(shield=True):
            scope.cancel()
            await exchange('cleanup')
            events.append('released')

async def main():
    with anyio.CancelScope() as scope:
        asyncio._scope()
        asyncio._spawn(child(asyncio.Queue(), scope))
        await exchange('ready')
        await asyncio._drain()
        assert False
    assert scope.cancelled_caught
    assert events == ['released']
    return True

asyncio.run(main())
",
    );
    check_scope_checkpoints(progress, 2);
}

/// Repeated operands and a shared inner gather must forward cancellation only once.
/// Joining the cancelled parent waits for the leaf's suspended cleanup.
#[test]
fn restored_nested_gather_cancels_shared_task_once() {
    let progress = start_external(
        r"
import asyncio

events = []

async def child():
    try:
        await asyncio.Queue().get()
    finally:
        events.append('closing')
        await exchange('release')
        events.append('closed')

async def waiter(task):
    inner = asyncio.gather(task, task)
    for _ in range(14):
        inner = asyncio.gather(inner, inner)
    await inner

async def main():
    leaf = asyncio.create_task(child())
    parent = asyncio.create_task(waiter(leaf))
    await exchange('ready')
    assert parent.cancel()
    try:
        await parent
    except asyncio.CancelledError:
        pass
    else:
        assert False
    assert leaf.cancelled()
    assert events == ['closing', 'closed']
    return True

asyncio.run(main())
",
    );
    let (initial, branches) = resume_scope_checkpoint(progress);
    let sizes = branches.map(|branch| {
        let (cleanup, outcomes) = resume_scope_checkpoint(branch);
        for outcome in outcomes {
            assert_eq!(outcome.into_complete().unwrap(), MontyObject::bool(true));
        }
        cleanup
    });
    // Check after consuming both branches. One join per path through this
    // shared gather would add 32,768 entries for a single dependency.
    for cleanup in sizes {
        assert!(cleanup < 2 * initial, "checkpoint grew from {initial} to {cleanup}");
    }
}

/// Follow the original and restored branches at each host checkpoint.
fn check_scope_checkpoints(progress: RunProgress, remaining: usize) {
    if remaining == 0 {
        assert_eq!(progress.into_complete().unwrap(), MontyObject::bool(true));
        return;
    }
    let (_, branches) = resume_scope_checkpoint(progress);
    for branch in branches {
        check_scope_checkpoints(branch, remaining - 1);
    }
}

fn resume_scope_checkpoint(progress: RunProgress) -> (usize, [RunProgress; 2]) {
    let call = progress.into_function_call().unwrap();
    let id = call.call_id;
    let progress = call.resume_pending(PrintWriter::Disabled).unwrap();
    let (size, branches) = checkpoint_branches(progress);
    let branches = branches.map(|branch| {
        let wait = branch.into_resolve_futures().unwrap();
        assert_eq!(wait.pending_call_ids(), &[id]);
        wait.resume(
            vec![(id, ExtFunctionResult::Return(MontyObject::none()))],
            PrintWriter::Disabled,
        )
        .unwrap()
    });
    (size, branches)
}

/// A bound method saved before a checkpoint must accept the same keywords as a direct call.
#[test]
fn restored_async_methods_share_direct_call_semantics() {
    let progress = start_external(
        r"
import asyncio
import anyio

async def child():
    return 42

async def main():
    queue = asyncio.Queue(maxsize=2)
    put, get, done, join = queue.put, queue.get, queue.task_done, queue.join
    async with asyncio.TaskGroup() as group:
        spawn = group.create_task
        task = spawn(child())
        observer = asyncio.create_task(asyncio.wait([task]))
        detach = observer.cancel
        cancel = task.cancel
        with anyio.CancelScope(shield=True) as scope:
            checkpoint()
            assert scope.shield
            assert detach(msg='stop observing')
            try:
                await observer
            except asyncio.CancelledError as exc:
                assert exc.args == ('stop observing',)
            else:
                assert False
            assert not task.done()
            assert cancel(msg='stop now')
            try:
                await task
            except asyncio.CancelledError as exc:
                await put(exc.args)
            else:
                assert False
    assert queue.maxsize == 2 and queue.qsize() == 1
    value = await get()
    done()
    await join()
    assert queue.empty()
    return value

asyncio.run(main())
",
    );
    let (_, branches) = checkpoint_branches(progress);
    for progress in branches {
        let call = progress.into_function_call().unwrap();
        assert_eq!(call.function_name, "checkpoint");
        let result = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
        assert_eq!(
            result.into_complete().unwrap(),
            MontyObject::tuple([MontyObject::string("stop now".to_owned())])
        );
    }
}
