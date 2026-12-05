empty = SystemExit()
assert empty.args == () and empty.code is None
assert str(empty) == '' and repr(empty) == 'SystemExit()'

one = SystemExit(None)
assert one.args == (None,) and one.code is None
assert str(one) == 'None' and repr(one) == 'SystemExit(None)'

payload: list[int] = []
many = SystemExit(payload, 'reason', 7)
assert many.code is many.args
assert many.args[0] is payload
payload.append(42)
assert str(many) == "([42], 'reason', 7)"
assert repr(many) == "SystemExit([42], 'reason', 7)"


cycle: list[SystemExit] = []
recursive = SystemExit(cycle)
cycle.append(recursive)
assert repr(recursive) == 'SystemExit([SystemExit([...])])'
cycle.clear()


def key(value: int) -> int:
    raise SystemExit(payload)


class BrokenAssertionMessage:
    def __str__(self):
        raise SystemExit('discarded')


# Monty tries to format the assertion message. A discarded formatting error
# must not supply the argument for the next exception raised by a callback.
try:
    assert False, BrokenAssertionMessage()
except AssertionError:
    pass


try:
    sorted([1, 2], key=key)
except SystemExit as exc:
    assert exc.args[0] is payload and exc.code is payload
    assert repr(exc) == 'SystemExit([42])'
else:
    raise AssertionError('callback did not raise')


class Message:
    def __str__(self):
        raise ValueError('formatted')


try:
    try:
        raise SystemExit(Message())
    except SystemExit as caught:
        original = caught.code
        raise
except SystemExit as reraised:
    assert reraised.code is original

try:
    SystemExit(code=1)  # ty: ignore[unknown-argument]
except TypeError as err:
    assert str(err) == 'SystemExit() takes no keyword arguments'
else:
    raise AssertionError('accepted a keyword')
