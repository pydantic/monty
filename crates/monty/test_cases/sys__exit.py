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
