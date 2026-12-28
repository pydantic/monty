# /// monty
# mount-fs = true
# ///
(root / 'events.py').write_text('log = []\n')
(root / 'unused.py').write_text("raise AssertionError('unused import ran')\n")
(root / 'lazy_tree').mkdir()
(root / 'lazy_tree' / '__init__.py').write_text('label = "root"\n')
(root / 'lazy_tree' / 'branch').mkdir()
(root / 'lazy_tree' / 'branch' / '__init__.py').write_text('label = "branch"\n')
(root / 'lazy_tree' / 'branch' / 'leaf.py').write_text('value = 42\n')
(root / 'lazy_tree' / 'other.py').write_text('value = 43\n')
(root / 'lazy_tree' / 'aliased.py').write_text('value = 44\n')
(root / 'lazy_tree' / 'from_child.py').write_text('value = 45\n')
(root / 'lazy_tree' / 'bad_leaf.py').write_text('value = 46\n')
(root / 'lazy_tree' / 'broken_child.py').write_text("raise ModuleNotFoundError('inside child')\n")
(root / 'plain.py').write_text('value = 46\n')
(root / 'late_export.py').write_text('value = 47\n')
(root / 'lazy_pkg').mkdir()
(root / 'lazy_pkg' / '__init__.py').write_text("from events import log\nlog.append('pkg')\nlazy from . import child\n")
(root / 'lazy_pkg' / 'first.py').write_text("from events import log\nlog.append('first')\nvalue = 41\n")
(root / 'lazy_pkg' / 'second.py').write_text("from events import log\nlog.append('second')\nvalue = 42\n")
(root / 'lazy_pkg' / 'relative.py').write_text('lazy from .relative_target import value\nlazy from .missing import x\n')
(root / 'lazy_pkg' / 'relative_target.py').write_text("from events import log\nlog.append('relative')\nvalue = 44\n")
(root / 'lazy_pkg' / 'child.py').write_text("from events import log\nlog.append('child')\nvalue = 43\n")
(root / 'lazy_attrs.py').write_text('lazy from lazy_tools import read, add, combine\nlazy from unused import fail\n')
(root / 'lazy_tools.py').write_text(
    "from events import log\nlog.append('tools')\n"
    'def read():\n    return 42\n'
    'def add(a, b):\n    return a + b\n'
    'def combine(a, *, b):\n    return a * b\n'
)
(root / 'flaky.py').write_text(
    "from events import log\nlog.append('flaky')\nif log.count('flaky') == 1:\n    raise ValueError('first use')\n"
)
(root / 'rebinding.py').write_text('lazy from publisher import value\n')
(root / 'publisher.py').write_text("import rebinding\nrebinding.value = 'replacement'\nvalue = 'imported'\n")

import sys

import events

# === An unaliased dotted import leaves each descendant pending until read ===
lazy import lazy_tree.branch.leaf, lazy_tree.other

assert 'lazy_tree' not in sys.modules
assert 'lazy_tree.branch.leaf' in sys.lazy_modules
assert 'lazy_tree.other' in sys.lazy_modules
assert lazy_tree.label == 'root'
assert sys.modules['lazy_tree'] is lazy_tree
assert 'lazy_tree.branch' not in sys.modules
assert 'lazy_tree.other' not in sys.modules
assert lazy_tree.branch.label == 'branch'
assert 'lazy_tree.branch.leaf' not in sys.modules
assert lazy_tree.branch.leaf.value == 42
assert sys.modules['lazy_tree.branch.leaf'] is lazy_tree.branch.leaf
assert 'lazy_tree.branch.leaf' not in sys.lazy_modules
assert 'lazy_tree.other' in sys.lazy_modules
assert 'lazy_tree.other' not in sys.modules
assert lazy_tree.other.value == 43
assert 'lazy_tree.other' not in sys.lazy_modules

# === Independent aliases can resolve children declared with `as` or `from` ===
lazy import lazy_tree.aliased as aliased
lazy from lazy_tree import broken_child, from_child, missing
import lazy_tree as tree

assert 'lazy_tree.aliased' not in sys.modules
assert 'lazy_tree.from_child' not in sys.modules
assert tree.aliased.value == 44
assert aliased is tree.aliased
assert tree.from_child.value == 45
assert 'lazy_tree.from_child' not in sys.lazy_modules
assert from_child is tree.from_child
assert getattr(tree, 'missing', 17) == 17
try:
    missing
    assert False, 'expected ImportError'
except ImportError as exc:
    assert str(exc) == f"cannot import name 'missing' from 'lazy_tree' ({tree.__file__})"
try:
    getattr(tree, 'broken_child', 17)
    assert False, 'expected the child module to raise'
except ModuleNotFoundError as exc:
    assert str(exc) == 'inside child'

# === A pending `from` target stays listed until its binding resolves ===
lazy from late_export import value as late_value

assert 'late_export.value' in sys.lazy_modules
import late_export

assert late_export.value == 47
assert 'late_export.value' in sys.lazy_modules
assert late_value == 47
assert 'late_export.value' not in sys.lazy_modules

# === Invalid dotted imports do not hide attributes on independent aliases ===
lazy import math.pi, plain.value
import math as m
import plain as p

assert m.pi == 3.141592653589793
assert p.value == 46

# The original lazy binding still rejects a non-package root.

try:
    math
    assert False, 'expected ModuleNotFoundError'
except ModuleNotFoundError as exc:
    assert str(exc) == "No module named 'math.pi'; 'math' is not a package"

try:
    plain
    assert False, 'expected ModuleNotFoundError'
except ModuleNotFoundError as exc:
    assert str(exc) == "No module named 'plain.value'; 'plain' is not a package"
del plain
assert p.value == 46

lazy import os.path

path = os.path
assert sys.modules['os.path'] is path

# A deferred intermediate module checks its descendants before publishing itself.
lazy import lazy_tree.bad_leaf.value

for _ in range(2):
    try:
        lazy_tree.bad_leaf.value
        assert False, 'expected ModuleNotFoundError'
    except ModuleNotFoundError as exc:
        assert str(exc) == "No module named 'lazy_tree.bad_leaf.value'; 'lazy_tree.bad_leaf' is not a package"
assert 'lazy_tree.bad_leaf' in sys.modules
from lazy_tree import bad_leaf

assert tree.bad_leaf is bad_leaf
assert bad_leaf.value == 46

# === Unused and overwritten names do not trigger an import ===
lazy import unused, unused as dropped

unused = 42
del dropped
assert unused == 42
lazy = 'still a name'
assert lazy == 'still a name'

# === Each from-import binding resolves separately ===
lazy from lazy_pkg import first, second

assert events.log == []


def read_first():
    return first.value


assert read_first() == 41
assert events.log == ['pkg', 'first']
assert second.value == 42
assert events.log == ['pkg', 'first', 'second']

lazy import lazy_pkg.first as leaf

assert leaf is first
import lazy_pkg as pkg
from lazy_pkg import relative

assert events.log.count('relative') == 0
assert getattr(pkg, 'missing', None) is None
assert pkg.relative_target.value == 44
assert relative.value == 44
assert events.log == ['pkg', 'first', 'second', 'relative']

# === Reads and calls through a file module resolve lazy bindings ===
import lazy_attrs

assert events.log == ['pkg', 'first', 'second', 'relative']
read = getattr(lazy_attrs, 'read', None)
assert read is not None
assert read() == 42
assert events.log == ['pkg', 'first', 'second', 'relative', 'tools']
assert lazy_attrs.add(20, b=22) == 42
assert hasattr(lazy_attrs, 'combine') is True
assert lazy_attrs.combine(*(6,), **{'b': 7}) == 42


def call_argument():
    events.log.append('argument evaluated')
    return 1


try:
    lazy_attrs.fail(call_argument())
    assert False, 'expected the import to fail'
except AssertionError as exc:
    assert str(exc) == 'unused import ran'
assert events.log.count('argument evaluated') == 0

import lazy_tools

lazy_tools.add = None
assert lazy_attrs.add(20, b=22) == 42

# === A failed access does not consume the binding ===
lazy import flaky

try:
    flaky
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'first use'
assert flaky.__name__ == 'flaky'
assert events.log[-2:] == ['flaky', 'flaky']

# === Resolution does not clobber a binding changed during the import ===
import rebinding

assert rebinding.value == 'imported'
assert rebinding.value == 'replacement'

# === A package can lazily re-export its own submodule ===
import lazy_pkg

assert events.log.count('child') == 0
assert lazy_pkg.child.value == 43
assert events.log[-1] == 'child'

# === Builtins, direct calls and module-scope exec ===
lazy from math import isqrt

assert isqrt(25) == 5
scope = {}
exec('lazy from math import gcd', scope)
assert eval('gcd(42, 14)', scope) == 14


def inner_exec():
    exec('lazy import unused')


try:
    inner_exec()
    assert False, 'expected SyntaxError'
except SyntaxError as exc:
    assert exc.args[0] == "'lazy import' is only allowed at module level"
