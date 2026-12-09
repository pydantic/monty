import builtins
import builtins as bltns
from builtins import ValueError as VE, len as blen

# === attributes are the builtins themselves ===
assert builtins.len([1, 2]) == 2
assert blen('abc') == 3
assert bltns.repr('x') == "'x'"
assert builtins.int is int
assert builtins.list is list
assert builtins.ValueError is ValueError
assert VE is ValueError
assert builtins.KeyError is KeyError
assert builtins.print is print
assert builtins.sorted([3, 1, 2]) == [1, 2, 3]
assert builtins.Ellipsis is ...
assert builtins.NotImplemented is NotImplemented

# === keyword constants are reachable through getattr ===
assert getattr(builtins, 'True') is True
assert getattr(builtins, 'False') is False
assert getattr(builtins, 'None') is None
assert getattr(builtins, '__debug__') is True

# === hasattr and getattr with a default ===
assert hasattr(builtins, 'isinstance')
assert not hasattr(builtins, 'not_a_builtin'), 'unknown names are missing'
assert getattr(builtins, 'not_a_builtin', 42) == 42

# === dotted names are not attributes ===
assert not hasattr(builtins, 'object.__setattr__'), 'dotted names are missing'
assert not hasattr(builtins, 'type.mro'), 'dotted names are missing'

# === a builtin read as a value can be stored and called later ===
sort = builtins.sorted
assert sort('cba') == ['a', 'b', 'c']


# === the module reaches a builtin the current module shadows ===
def repr(value):
    return 'shadowed'


assert repr(1) == 'shadowed'
assert builtins.repr(1) == '1'

# === unknown names raise CPython's errors ===
try:
    builtins.not_a_builtin
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "module 'builtins' has no attribute 'not_a_builtin'"

try:
    from builtins import not_a_builtin

    assert False, 'expected ImportError'
except ImportError as exc:
    assert str(exc) == "cannot import name 'not_a_builtin' from 'builtins' (unknown location)"

# === listed as a built-in module ===
import sys

assert 'builtins' in sys.builtin_module_names

# === `from builtins import *` rebinds shadowed builtins ===
# `repr` is still the module-level `def` above until the star-import runs
from builtins import *

assert repr(1) == '1'

namespace = {}
exec('from builtins import *', namespace)
assert namespace['len'] is len
assert namespace['ValueError'] is ValueError
assert namespace['True'] is True
assert namespace['None'] is None
assert '__debug__' not in namespace, 'private names are not star-imported'
