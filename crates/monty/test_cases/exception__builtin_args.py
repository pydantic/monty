# Multi-argument and no-argument built-in exceptions
e = ValueError('a', 'b')
assert e.args == ('a', 'b')
assert str(e) == "('a', 'b')"
assert repr(e) == "ValueError('a', 'b')"

e0 = ValueError()
assert e0.args == ()
assert str(e0) == ''
assert repr(e0) == 'ValueError()'

e1 = ValueError('hello')
assert e1.args == ('hello',)
assert str(e1) == 'hello'
assert repr(e1) == "ValueError('hello')"

# Tuple identity memoization
assert e.args is e.args
assert e0.args is e0.args
assert e1.args is e1.args

# .args reassignment
e = ValueError('x')
e.args = ('single',)
assert str(e) == 'single'
assert repr(e) == "ValueError('single')"

e.args = ()
assert str(e) == ''
assert repr(e) == 'ValueError()'

e.args = [1, 2]
assert e.args == (1, 2)
assert repr(e) == 'ValueError(1, 2)'

try:
    e.args = 5
    assert False, 'should fail on int'
except TypeError as exc:
    assert str(exc) == "'int' object is not iterable"

# StopIteration .value
assert StopIteration().value is None
assert StopIteration(1).value == 1
assert StopIteration(1, 2).value == 1
s = StopIteration(1)
s.args = (2,)
assert s.value == 1

# SystemExit .code
assert SystemExit().code is None
assert SystemExit(3).code == 3
s_exit = SystemExit(1, 2)
assert s_exit.code == (1, 2)
assert s_exit.code is s_exit.args

# SystemExit .code before and after .args access
se_single = SystemExit(5)
assert se_single.code == 5
assert se_single.args == (5,)
assert se_single.code == 5

se_empty = SystemExit()
assert se_empty.code is None
assert se_empty.args == ()
assert se_empty.code is None

se_multi = SystemExit(1, 2)
assert se_multi.code == (1, 2)
assert se_multi.args == (1, 2)
assert se_multi.code == (1, 2)

se_init = SystemExit.__new__(SystemExit)
se_init.__init__(5)
assert se_init.code == 5
assert se_init.args == (5,)
assert se_init.code == 5

se_init_empty = SystemExit.__new__(SystemExit)
se_init_empty.__init__()
assert se_init_empty.code is None
assert se_init_empty.args == ()
assert se_init_empty.code is None

se_init_multi = SystemExit.__new__(SystemExit)
se_init_multi.__init__(1, 2)
assert se_init_multi.code == (1, 2)
assert se_init_multi.args == (1, 2)
assert se_init_multi.code == (1, 2)

# StopIteration and SystemExit __init__
si = StopIteration()
si.__init__(99)
assert si.args == (99,)
assert si.value == 99

se = SystemExit()
se.__init__(100)
assert se.args == (100,)
assert se.code == 100

# OneValue non-string exception args
e_int = ValueError(42)
assert e_int.args == (42,)
assert str(e_int) == '42'
assert repr(e_int) == 'ValueError(42)'

e_list = ValueError([1, 2])
assert e_list.args == ([1, 2],)
assert str(e_list) == '[1, 2]'
assert repr(e_list) == 'ValueError([1, 2])'

k_int = KeyError(42)
assert k_int.args == (42,)
assert str(k_int) == '42'
assert repr(k_int) == 'KeyError(42)'

# Subclasses with defaults and kwargs
mnf = ModuleNotFoundError('mod not found', name='foo', path='bar')
assert mnf.name == 'foo'
assert mnf.path == 'bar'
assert mnf.args == ('mod not found',)

mnf_default = ModuleNotFoundError()
assert mnf_default.name is None
assert mnf_default.path is None

ule = UnboundLocalError('local not bound', name='var')
assert ule.name == 'var'
assert ule.args == ('local not bound',)

ule_default = UnboundLocalError()
assert ule_default.name is None

# VM-raised NameError / ImportError .name
try:
    _undefined_var_for_test
except NameError as exc:
    assert exc.name == '_undefined_var_for_test'


def _unbound_test():
    try:
        return _local_x
    except UnboundLocalError as exc:
        assert exc.name is None
    _local_x = 1


_unbound_test()

try:
    import _nonexistent_mod_for_test
except ModuleNotFoundError as exc:
    assert exc.name == '_nonexistent_mod_for_test'
    assert exc.path is None

try:
    from sys import _nonexistent_attr_for_test
except ImportError as exc:
    assert exc.name == 'sys'
    assert exc.path is None

# Calling instance.__init__
e_reinit = ValueError('first')
e_reinit.__init__('second', 'third')
assert e_reinit.args == ('second', 'third')
assert str(e_reinit) == "('second', 'third')"

# KeyError str formatting
assert str(KeyError()) == ''
assert str(KeyError('k')) == "'k'"
assert str(KeyError('a', 'b')) == "('a', 'b')"

# AttributeError
ea = AttributeError('msg', name='x', obj=1)
assert ea.name == 'x'
assert ea.obj == 1
assert ea.args == ('msg',)
assert AttributeError().name is None
assert AttributeError().obj is None

# NameError
en = NameError('msg', name='x')
assert en.name == 'x'
assert en.args == ('msg',)
assert NameError().name is None

# ImportError
ei = ImportError('msg', name='n', path='p')
assert ei.name == 'n'
assert ei.path == 'p'
assert ei.args == ('msg',)
assert ImportError().name is None
assert ImportError().path is None

# Keyword argument validation
try:
    ImportError('m', bogus=1)
    assert False, 'should fail on unexpected kwarg'
except TypeError as exc:
    assert str(exc) == "ImportError() got an unexpected keyword argument 'bogus'"

try:
    ValueError(a=1)
    assert False, 'should fail on kwarg'
except TypeError as exc:
    assert str(exc) == 'ValueError() takes no keyword arguments'

try:
    BaseException.__init__(ValueError(), a=1)
    assert False, 'should fail on kwarg'
except TypeError as exc:
    assert str(exc) == 'ValueError() takes no keyword arguments'

# BaseException.__new__ error paths
try:
    BaseException.__new__()
    assert False, 'should fail without args'
except TypeError as exc:
    assert str(exc) == 'BaseException.__new__(): not enough arguments'

try:
    BaseException.__new__(123)
    assert False, 'should fail on non-type'
except TypeError as exc:
    assert str(exc) == 'BaseException.__new__(X): X is not a type object (int)'

try:
    BaseException.__new__(int)
    assert False, 'should fail on non-exception type'
except TypeError as exc:
    assert str(exc) == 'BaseException.__new__(int): int is not a subtype of BaseException'

# BaseException.__init__ error paths
try:
    BaseException.__init__()
    assert False, 'should fail without args'
except TypeError as exc:
    assert str(exc) == "descriptor '__init__' of 'BaseException' object needs an argument"

try:
    BaseException.__init__(123)
    assert False, 'should fail when self is not an exception'
except TypeError as exc:
    assert str(exc) == "descriptor '__init__' requires a 'BaseException' object but received a 'int'"

# BaseException.__new__ ignores kwargs and returns new instance
v = BaseException.__new__(ValueError, 'test', a=1)
assert isinstance(v, ValueError)
assert v.args == ('test',)

# BaseException.__init__ reinitializes args
BaseException.__init__(v, 'reinit1', 'reinit2')
assert v.args == ('reinit1', 'reinit2')

# Custom attribute assignment on exception
e_custom = ValueError('custom_test')
e_custom.extra = 42
assert e_custom.extra == 42

# Reinitialization resets specialized fields to None when omitted
s_re = StopIteration('val')
assert s_re.value == 'val'
s_re.__init__()
assert s_re.value is None

se_re = SystemExit(1)
assert se_re.code == 1
se_re.__init__(2)
assert se_re.code == 2
se_re.__init__()
assert se_re.code == 2

ea_re = AttributeError('msg', name='attr_name', obj=123)
assert ea_re.name == 'attr_name'
assert ea_re.obj == 123
ea_re.__init__('new_msg')
assert ea_re.name is None
assert ea_re.obj is None

en_re = NameError('msg', name='var_name')
assert en_re.name == 'var_name'
en_re.__init__('new_msg')
assert en_re.name is None

ei_re = ImportError('msg', name='mod', path='pkg')
assert ei_re.name == 'mod'
assert ei_re.path == 'pkg'
ei_re.__init__('new_msg')
assert ei_re.name is None
assert ei_re.path is None


# Caught exception does not format argument with __str__
class TrapStr:
    def __init__(self):
        self.called = False

    def __str__(self):
        self.called = True
        return 'trap'


trap = TrapStr()
saved_caught = None
try:
    raise ValueError(trap)
except ValueError as caught:
    assert not trap.called
    assert caught.args[0] is trap
    saved_caught = caught

assert str(saved_caught) == 'trap'
assert trap.called

# KeyError str with non-string and bytes
assert str(KeyError(123)) == '123'
assert str(KeyError(b'abc')) == "b'abc'"

# Static allocators validate the defining class, including when saved or inherited.
for new in (ValueError.__new__, ValueError().__new__, KeyError.__new__):
    try:
        new(TypeError)
    except TypeError:
        pass
    else:
        assert False, 'unrelated exception accepted'
assert type(KeyError.__new__(IndexError)) is IndexError

# Explicit base calls only replace args. Bound calls select the concrete initializer.
stop = StopIteration(1)
init = stop.__init__
BaseException.__init__(stop, 2)
assert stop.args == (2,) and stop.value == 1
init(3)
assert stop.args == (3,) and stop.value == 3

err = AttributeError('old', name='n', obj=42)
BaseException.__init__(err, 'new')
assert err.args == ('new',) and err.name == 'n' and err.obj == 42
try:
    BaseException.__init__(err, name='other')
except TypeError:
    pass
else:
    assert False, 'base initializer accepted subclass keywords'

# A method stored on the instance shadows the native descriptor.
stop.__init__ = lambda value: value + 1
assert stop.__init__(4) == 5
assert stop.value == 3

# These classes inherit __new__ but initialize their own fields.
for cls, owner, field in (
    (StopIteration, Exception, 'value'),
    (SystemExit, BaseException, 'code'),
    (AttributeError, Exception, 'name'),
    (NameError, Exception, 'name'),
    (ImportError, Exception, 'name'),
):
    assert cls.__new__ is owner.__new__
    assert cls.__init__ is not BaseException.__init__
    instance = cls.__new__(cls, 'original')
    assert instance.args == ('original',)
    assert getattr(instance, field) is None
    if field == 'name':
        cls.__init__(instance, 'updated', name='missing')
        assert instance.name == 'missing'
    else:
        cls.__init__(instance, 'updated')
        assert getattr(instance, field) == 'updated'
    assert instance.args == ('updated',)

# BufferError owns its descriptor but shares the ordinary exception allocator.
assert BufferError.__new__ is not Exception.__new__
assert Exception.__new__(BufferError, 'x').args == ('x',)
assert BufferError.__new__(BufferError, 'x').args == ('x',)
try:
    BufferError.__new__(TypeError)
except TypeError as exc:
    assert str(exc) == 'BufferError.__new__(TypeError): TypeError is not a subtype of BufferError'
else:
    assert False, 'BufferError allocator accepted an unrelated exception'

# An ancestor cannot bypass a specialized allocator, even through a second base.
from io import UnsupportedOperation

for owner, target in (
    (BaseException, MemoryError),
    (Exception, OSError),
    (BaseException, FileNotFoundError),
    (ValueError, UnsupportedOperation),
):
    new = owner.__new__
    try:
        new(target, [], extra={})
    except TypeError as exc:
        assert str(exc) == f'{owner.__name__}.__new__({target.__name__}) is not safe, use {target.__name__}.__new__()'
    else:
        assert False, 'bypassed a specialized allocator'

assert type(OSError.__new__(FileNotFoundError)) is FileNotFoundError
assert type(OSError.__new__(UnsupportedOperation)) is UnsupportedOperation
assert MemoryError.__new__(MemoryError, 'ignored').args == ()
assert MemoryError('message').args == ('message',)
