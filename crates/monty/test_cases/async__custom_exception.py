# /// monty
# run-async = true
# ///
import asyncio


class Failed(Exception):
    pass


async def fail(code):
    e = Failed(code)
    e.tag = f'tag:{code}'
    raise e


async def main():
    task = asyncio.create_task(fail(17))
    group = asyncio.gather(fail(23))
    try:
        await task
    except Failed as exc:
        assert exc.args == (17,)
        assert exc.tag == 'tag:17'
        assert exc is task.exception()
        exc.task = task
    else:
        assert False
    try:
        await group
    except Failed as exc:
        assert exc.tag == 'tag:23'
        exc.group = group
        first_id = id(exc)
    else:
        assert False

    try:
        task.result()
    except Failed as exc:
        assert exc is task.exception()
        assert exc.task is task
    else:
        assert False
    try:
        await group
    except Failed as exc:
        assert id(exc) == first_id
        assert exc.group is group
        assert exc.args == (23,)
    else:
        assert False

    # Gathering an already-failed task also preserves the custom exception.
    try:
        await asyncio.gather(task)
    except Failed as exc:
        assert exc is task.exception()
        assert exc.task is task
    else:
        assert False


await main()  # pyright: ignore
