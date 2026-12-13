//! Task and task group lifetimes, cancellation and propagation of child failures.

use monty::MontyRun;
use monty_types::{CompileOptions, ExcType, MontyObject, PrintWriter, ResourceTracker};

use super::start_external;

/// Public handles retain aliased results/errors, support repeated inspection,
/// multiple pending waiters, discarded handles and scope-free child creation.
#[test]
fn public_task_results_errors_and_lifetime() {
    let code = r"
import asyncio
async def value():
    return token
async def failure():
    raise ValueError(token)
async def join(task):
    return await task
async def creator():
    return asyncio.create_task(value())
async def main():
    task = asyncio.create_task(value())
    alias = task
    assert not task.done() and not task.cancelled()
    for method in [task.result, task.exception]:
        try:
            method()
            assert False
        except asyncio.InvalidStateError:
            pass
    results = await asyncio.gather(join(task), join(alias), task, task)
    assert all(item is token for item in results)
    assert await task is token and await alias is token
    assert task.done() and not task.cancelled() and not task.cancel()
    assert task.result() is token and task.exception() is None
    method = task.result
    task = alias = None
    assert method() is token
    task = await asyncio.create_task(creator())
    assert await task is token
    bad = asyncio.create_task(failure())
    first = None
    for i in range(2):
        try:
            await bad
            assert False
        except ValueError as error:
            assert error.args[0] is token
            if first is None:
                first = error
            else:
                assert error is first
    assert bad.exception() is first
    for i in range(2):
        try:
            bad.result()
            assert False
        except ValueError as error:
            assert error is first
    asyncio.create_task(failure())
    asyncio.create_task(value())
    await asyncio.create_task(value())
    coro = value()
    scheduled = asyncio.create_task(coro)
    try:
        await coro
        assert False
    except RuntimeError:
        pass
    assert await scheduled is token
    return True
token = []
asyncio.run(main())
";
    let mut runner = MontyRun::new(code.to_owned(), "tasks.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(
        runner
            .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap(),
        MontyObject::bool(true)
    );
}

/// Cancellation before first execution, caught cancellation, self-join and
/// cancellation of a pending Task join all use the ordinary public entry.
#[test]
fn public_task_cancellation_and_join_detachment() {
    let code = r"
import asyncio
async def never():
    assert False, 'cancelled before first activation'
async def self_join():
    try:
        await target
        assert False
    except RuntimeError:
        return 42
async def main():
    task = asyncio.create_task(never())
    assert task.cancel() and task.cancel()
    try:
        await task
        assert False
    except asyncio.CancelledError:
        pass
    assert task.done() and task.cancelled() and not task.cancel()
    for method in [task.result, task.exception]:
        try:
            method()
            assert False
        except asyncio.CancelledError:
            pass
    global target
    target = asyncio.create_task(self_join())
    assert await target == 42
    return True
asyncio.run(main())
";
    let mut runner = MontyRun::new(code.to_owned(), "cancel-task.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(
        runner
            .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap(),
        MontyObject::bool(true)
    );
}

/// Sharing a heap representation must not expose another async object's methods.
#[test]
fn async_methods_are_specific_to_the_receiver() {
    let result = start_external(
        r"
import asyncio
import anyio

private = asyncio._queue(1)
assert not hasattr(private, 'get')
assert not hasattr(private, 'maxsize')
try:
    private.put(['unreachable'])
except AttributeError:
    pass
else:
    assert False

group = asyncio.TaskGroup()
assert not hasattr(group, 'start_soon')
assert not hasattr(group, 'cancel_scope')
other = anyio.create_task_group()
assert not hasattr(other, 'create_task')
try:
    other.create_task(None)
except AttributeError:
    pass
else:
    assert False
True
",
    );
    assert_eq!(result.into_complete().unwrap(), MontyObject::bool(true));
}

/// Groups wait on normal exit, return persistent Tasks, preserve every failure,
/// and reject reuse/foreign admission independently of private child scopes.
#[test]
fn public_task_groups_nested_outcomes_and_failures() {
    let code = r"
import asyncio
async def value():
    return token
async def failure(label):
    raise ValueError(label)
async def nested():
    async with asyncio.TaskGroup() as inner:
        handle = inner.create_task(value())
    return handle.result()
async def foreign(group):
    try:
        group.create_task(value())
        assert False
    except RuntimeError:
        return True
async def main():
    unopened = asyncio.TaskGroup()
    try:
        unopened.create_task(value())
        assert False
    except RuntimeError:
        pass
    async with asyncio.TaskGroup() as group:
        method = group.create_task
        first = method(value())
        second = group.create_task(nested())
        assert await group.create_task(foreign(group))
        try:
            group.create_task(42)
            assert False
        except TypeError:
            pass
    try:
        group.create_task(value())
        assert False
    except RuntimeError:
        pass
    assert first.result() is token and second.result() is token
    assert await first is token
    try:
        async with group:
            assert False
    except RuntimeError:
        pass
    try:
        async with asyncio.TaskGroup() as broken:
            broken.create_task(failure('first'))
            broken.create_task(failure('second'))
    except RuntimeError as error:
        assert len(error.args[0]) == 1
        assert str(error.args[0][0]) == 'first'
    else:
        assert False
    try:
        async with asyncio.TaskGroup():
            raise ValueError('body')
    except RuntimeError as error:
        assert str(error.args[0][0]) == 'body'
    else:
        assert False
    async with asyncio.TaskGroup() as later:
        later.create_task(value())
    return True
token = []
asyncio.run(main())
";
    let mut runner = MontyRun::new(code.to_owned(), "groups.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(
        runner
            .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap(),
        MontyObject::bool(true)
    );
}

/// Public terminal metadata must report every group failure even though the host
/// exception API cannot export the guest exception tuple itself.
#[test]
fn public_task_group_terminal_metadata_preserves_all_failures() {
    let code = r"
import asyncio
async def tick():
    return None
async def first():
    await asyncio.gather(tick())
    raise ValueError('first-error')
async def second():
    try:
        await asyncio.gather(tick())
    finally:
        raise TypeError('second-error')
async def main():
    async with asyncio.TaskGroup() as group:
        group.create_task(first())
        group.create_task(second())
asyncio.run(main())
";
    let mut runner = MontyRun::new(code.to_owned(), "aggregate.py", vec![], CompileOptions::default()).unwrap();
    let error = runner
        .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::RuntimeError);
    let message = error.message().unwrap();
    assert!(message.contains("first-error"), "{message}");
    assert!(message.contains("second-error"), "{message}");
}
