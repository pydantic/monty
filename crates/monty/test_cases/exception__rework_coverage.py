import asyncio
import copy
import json

# === BaseException.__new__ / __init__ error paths ===
for fn, args in [
    (BaseException.__new__, ()),
    (BaseException.__new__, (42,)),
    (BaseException.__new__, (int,)),
    (BaseException.__init__, ()),
    (BaseException.__init__, (42,)),
]:
    try:
        fn(*args)
        assert False, f'expected TypeError for {fn}{args}'
    except TypeError:
        pass

try:
    ValueError(**{1: 'a'})
    assert False
except TypeError:
    pass

for cls, kw in [
    (ValueError, {'unexpected': 1}),
    (AttributeError, {'name': 'x', 'bad': 1}),
    (AttributeError, {'obj': 1, 'bad': 1}),
    (ImportError, {'name': 'm', 'path': 'p', 'bad': 1}),
    (NameError, {'name': 'x', 'bad': 1}),
]:
    try:
        cls(**kw)
        assert False
    except TypeError:
        pass

# Re-initializing an exception with __init__
e_re = ValueError('first')
e_re.extra = 10
getattr(e_re, '__init__')('second', 'third')
assert e_re.args == ('second', 'third')
assert e_re.extra == 10

# === str() / repr() across Empty / OneStr / OneValue / Tuple and KeyError ===
assert str(KeyError()) == ''
assert repr(KeyError()) == 'KeyError()'
assert str(KeyError('abc')) == "'abc'"
assert repr(KeyError('abc')) == "KeyError('abc')"
ke_new = KeyError.__new__(KeyError, 'abc')
assert str(ke_new) == "'abc'"
assert str(KeyError(123)) == '123'
assert str(KeyError('a', 'b')) == "('a', 'b')"

e_one = ValueError(42)
assert str(e_one) == '42'
assert e_one.args == (42,)
assert str(e_one) == '42'

e_str = ValueError('hello')
assert e_str.args == ('hello',)
assert str(e_str) == 'hello'

e_empty = ValueError()
assert e_empty.args == ()
assert str(e_empty) == ''

e_multi = ValueError(1, 2)
assert str(e_multi) == '(1, 2)'

# === .args assignment ===
e_set_args = ValueError(1)
e_set_args.args = [2, 3]
assert e_set_args.args == (2, 3)
e_set_args.args = (x for x in range(2))
assert e_set_args.args == (0, 1)
try:
    e_set_args.args = 123
    assert False
except TypeError:
    pass

# === __cause__ / __context__ / __suppress_context__ validation ===
e_chain = ValueError('chain')
e_chain.__cause__ = KeyError('c')
assert isinstance(e_chain.__cause__, KeyError)
assert e_chain.__suppress_context__ is True
e_chain.__cause__ = None
assert e_chain.__cause__ is None
e_chain.__context__ = RuntimeError('ctx')
assert isinstance(e_chain.__context__, RuntimeError)
e_chain.__context__ = None
assert e_chain.__context__ is None
e_chain.__suppress_context__ = False
assert e_chain.__suppress_context__ is False

for attr, bad_val in [('__cause__', 1), ('__context__', 'no'), ('__suppress_context__', 1)]:
    try:
        setattr(e_chain, attr, bad_val)
        assert False
    except TypeError:
        pass

# === Instance attribute calls & missing method ===
e_attr = ValueError('attr')
e_attr.fn = lambda x: x + 1
assert e_attr.fn(2) == 3
try:
    e_attr.missing_method()
    assert False
except AttributeError:
    pass

# === Equality & len ===
assert (ValueError('a') == ValueError('a')) is False
try:
    len(ValueError('a'))
    assert False
except TypeError:
    pass

# === Self-referential repr() / str() ===
cycle_list = []
cycle_list.append(cycle_list)
e_cycle = ValueError(cycle_list)
assert '...' in repr(e_cycle)

# === copy.copy & copy.deepcopy ===
missing = BaseException.__new__(ModuleNotFoundError, 'missing')
for exc in (missing, copy.copy(missing), copy.deepcopy(missing)):
    assert type(exc) is ModuleNotFoundError
    assert isinstance(exc, ImportError)
    assert repr(exc) == "ModuleNotFoundError('missing')"

e_src = ValueError([1, 2], {'k': 3})
e_src.custom = [4, 5]
e_src.__cause__ = RuntimeError('cause')
e_shallow = copy.copy(e_src)
assert e_shallow is not e_src
assert e_shallow.args == e_src.args
assert e_shallow.args[0] is e_src.args[0]
assert e_shallow.custom == [4, 5]
assert e_shallow.custom is e_src.custom
assert e_shallow.__cause__ is None

e_deep = copy.deepcopy(e_src)
assert e_deep is not e_src
assert e_deep.args == e_src.args
assert e_deep.args[0] is not e_src.args[0]
assert e_deep.custom == [4, 5]
assert e_deep.custom is not e_src.custom

e_one_val = ValueError([9, 10])
e_one_deep = copy.deepcopy(e_one_val)
assert e_one_deep.args == ([9, 10],)
assert e_one_deep.args[0] is not e_one_val.args[0]

try:
    json.loads('{bad')
except json.JSONDecodeError as je:
    je_copy = copy.copy(je)
    je_deep = copy.deepcopy(je)
    assert je_copy.args == je.args
    assert je_deep.args == je.args

try:
    b'\xff'.decode('utf-8')
except UnicodeDecodeError as unicode_err:
    unicode_copy = copy.copy(unicode_err)
    unicode_deep = copy.deepcopy(unicode_err)
    assert unicode_copy.args == unicode_err.args
    assert unicode_deep.args == unicode_err.args


# === Exception swallowing sites with carried exception instances ===
class BadStr:
    def __str__(self):
        raise RuntimeError('str failed')


class BadAttr:
    def __getattr__(self, name):
        raise AttributeError(BadStr())


assert hasattr(BadAttr(), 'x') is False
assert getattr(BadAttr(), 'x', 'fallback') == 'fallback'

match BadAttr():
    case BadAttr(x=1):
        assert False
    case _:
        pass


class SuperBase:
    @property
    def prop(self):
        raise AttributeError(BadStr())


class SuperChild(SuperBase):
    def read_prop(self):
        return super().prop


try:
    SuperChild().read_prop()
    assert False
except AttributeError:
    pass


# === Instance non-method callables & __new__ on instance ===
class CallableObj:
    def __call__(self, x):
        return x * 2


class WithCallable:
    fn = CallableObj()


assert WithCallable().fn(21) == 42
inst_new = WithCallable().__new__(WithCallable)
assert isinstance(inst_new, WithCallable)


# === Assert detail/message failure fallbacks ===
class BadRepr:
    def __repr__(self):
        raise ValueError(BadStr())


try:
    assert BadRepr() == 1, BadStr()
except AssertionError:
    pass


# === asyncio.Task exception() ===
async def failing_task():
    raise ValueError('task boom')


async def check_task_exc():
    t = asyncio.create_task(failing_task())
    try:
        await t
        assert False
    except ValueError as e:
        assert str(e) == 'task boom'
    task_exc = t.exception()
    assert isinstance(task_exc, ValueError)
    assert str(task_exc) == 'task boom'


asyncio.run(check_task_exc())
