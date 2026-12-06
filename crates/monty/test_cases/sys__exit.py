import asyncio
import sys
from sys import exit as leave

status = []
for code in (False, 7, 2**100, 'failure', status):
    try:
        try:
            leave(code)
        finally:
            status.append('cleaned up')
    except SystemExit as exc:
        assert exc.code is code
        assert exc.args == (code,)
    else:
        raise AssertionError('sys.exit returned')

assert len(status) == 5

for code in ((), (None,)):
    try:
        sys.exit(*code)
    except SystemExit as exc:
        assert exc.code is None
        assert exc.args == ()
        assert str(exc) == ''

try:
    sys.exit(1, 2)
except TypeError:
    pass
else:
    raise AssertionError('sys.exit accepted two arguments')

try:
    sys.exit(status=1)
except TypeError:
    pass
else:
    raise AssertionError('sys.exit accepted a keyword')

exc = SystemExit(7)
assert exc.code == 7
assert str(exc) == '7'
assert repr(exc) == 'SystemExit(7)'

for args in ((), (3,), (None,), (3, 'message'), ((7,),)):
    try:
        sys.exit(args)
    except SystemExit as exc:
        expected = SystemExit(*args)
        assert exc.args == args
        assert exc.code == expected.code
        assert str(exc) == str(expected)
        assert repr(exc) == repr(expected)

original = SystemExit('old')
try:
    sys.exit(original)
except SystemExit as exc:
    assert exc is original
    exc.code = status
    assert exc.code is status
    assert exc.args == ('old',)
    assert str(exc) == 'old'
    assert repr(exc) == "SystemExit('old')"

del original.code
assert original.code is None
assert original.args == ('old',)
original.code = original
assert original.code is original
original.code = None


async def stop():
    try:
        raise original
    finally:
        status.append('stopped')


async def run_task():
    try:
        await asyncio.gather(stop())
    except asyncio.CancelledError:
        status.append('cancelled')
        return
    finally:
        await asyncio.sleep(0)
        status.append('cleaned up')
    raise AssertionError('continued after exit')


try:
    asyncio.run(run_task())
except SystemExit as exc:
    assert exc is original
    assert exc.args == ('old',)
    assert status[-3:] == ['stopped', 'cancelled', 'cleaned up']
else:
    raise AssertionError('asyncio.run lost SystemExit')


async def stop_during_cleanup():
    try:
        await asyncio.gather(stop())
    finally:
        raise SystemExit('cleanup')


try:
    asyncio.run(stop_during_cleanup())
except SystemExit as exc:
    assert exc.code == 'cleanup'
else:
    raise AssertionError('asyncio.run swallowed the cleanup exit')


async def leftover():
    status.append('leftover')


async def stop_main():
    asyncio.create_task(leftover())
    raise SystemExit(4)


async def later():
    await asyncio.sleep(0)


try:
    asyncio.run(stop_main())
except SystemExit as exc:
    assert exc.code == 4

asyncio.run(later())
assert 'leftover' not in status
