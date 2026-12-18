# /// monty
# cpython-main-module = true
# ///
# === __name__ and __qualname__ ===
def top():
    pass


def outer():
    def inner():
        pass

    class Local:
        def method(self):
            pass

    return inner, Local


inner, Local = outer()
assert top.__name__ == 'top'
assert top.__qualname__ == 'top'
assert inner.__name__ == 'inner'
assert inner.__qualname__ == 'outer.<locals>.inner'
assert Local.method.__qualname__ == 'outer.<locals>.Local.method'
assert repr(inner).startswith('<function outer.<locals>.inner at 0x')


class C:
    def method(self):
        """Method doc."""

    f = lambda self: 0

    class Inner:
        def deep(self):
            pass

    @staticmethod
    def static():
        """Static doc."""

    @classmethod
    def klass(cls):
        pass

    @property
    def prop(self):
        """Property doc."""
        return 1

    def gen(self):
        yield 1


assert C.method.__qualname__ == 'C.method'
assert C.f.__qualname__ == 'C.<lambda>'
assert C.Inner.deep.__qualname__ == 'C.Inner.deep'
assert C.static.__qualname__ == 'C.static'
assert C.klass.__qualname__ == 'C.klass'
assert repr(C().gen()).startswith('<generator object C.gen at 0x')


# === a def declared global is qualified by its name ===
def declares_global():
    global made_global

    def made_global():
        pass


declares_global()
assert made_global.__qualname__ == 'made_global'

# === lambdas and generator expressions ===
assert (lambda: 0).__name__ == '<lambda>'
assert (lambda: 0).__qualname__ == '<lambda>'
assert (lambda: lambda: 0)().__qualname__ == '<lambda>.<locals>.<lambda>'
assert [lambda: 0 for _ in [1]][0].__qualname__ == '<lambda>'
assert next(lambda: 0 for _ in [1]).__qualname__ == '<genexpr>.<lambda>'


def make_genexpr():
    return (x for x in [1])


class GenexprInClass:
    gen = (x for x in [1])


assert repr(make_genexpr()).startswith('<generator object make_genexpr.<locals>.<genexpr> at 0x')
assert repr(GenexprInClass.gen).startswith('<generator object GenexprInClass.<genexpr> at 0x')
assert repr(x for x in [1]).startswith('<generator object <genexpr> at 0x')


def annotated(x: int):
    pass


assert annotated.__annotate__.__name__ == '__annotate__'
assert annotated.__annotate__.__qualname__ == 'annotated.__annotate__'


# === __doc__ ===
def no_doc():
    pass


def one_line():
    """One line."""


def tabbed():
    """\tTabbed\n\tsecond"""


def not_first():
    x = 1
    """Not a docstring."""


def fstring_doc():
    f"""Not a docstring."""


def bytes_doc():
    b"""Not a docstring."""


# Built with exec so the formatter keeps the leading spaces and the implicit concatenation.
docstrings = {}
exec('def indented():\n    """   First line.\n\n    indented\n      more\n    """', docstrings)
exec("def concatenated():\n    'a' 'b'", docstrings)
indented = docstrings['indented']
concatenated = docstrings['concatenated']
assert no_doc.__doc__ is None
assert one_line.__doc__ == 'One line.'
assert indented.__doc__ == 'First line.\n\nindented\n  more\n'
assert tabbed.__doc__ == 'Tabbed\nsecond'
assert not_first.__doc__ is None
assert fstring_doc.__doc__ is None
assert bytes_doc.__doc__ is None
assert concatenated.__doc__ == 'ab'
assert (lambda: 0).__doc__ is None


class Documented:
    """Class doc.
    indented
    """


assert Documented.__doc__ == 'Class doc.\nindented\n'


# === __module__ ===
assert top.__module__ == '__main__'
assert inner.__module__ == '__main__'
named = {'__name__': 'named_module'}
exec('def f(): pass', named)
assert named['f'].__module__ == 'named_module'
unnamed = {}
exec('def f(): pass', unnamed)
assert unnamed['f'].__module__ is None
import heapq

assert heapq.nlargest.__module__ == 'heapq'
assert heapq.nlargest.__qualname__ == 'nlargest'


# === functions with defaults and closures ===
def with_defaults(a=1):
    """Defaults doc."""


def make_closure():
    x = 1

    def closure():
        """Closure doc."""
        return x

    return closure


assert with_defaults.__name__ == 'with_defaults'
assert with_defaults.__doc__ == 'Defaults doc.'
assert make_closure().__qualname__ == 'make_closure.<locals>.closure'
assert make_closure().__doc__ == 'Closure doc.'

# === bound methods forward to the function ===
bound = C().method
assert bound.__name__ == 'method'
assert bound.__qualname__ == 'C.method'
assert bound.__doc__ == 'Method doc.'
assert bound.__module__ == '__main__'

# === staticmethod, classmethod and property ===
static = staticmethod(C.method)
assert static.__name__ == 'method'
assert static.__qualname__ == 'C.method'
assert static.__doc__ == 'Method doc.'
assert static.__module__ == '__main__'
assert classmethod(C.method).__qualname__ == 'C.method'
assert property(C.method).__doc__ == 'Method doc.'
assert property(C.method, doc='Given.').__doc__ == 'Given.'
assert property(C.method, doc=None).__doc__ == 'Method doc.'


# A property copy from `getter()` takes the new getter's name and docstring unless one was given.
def getter_a(self):
    """A doc."""


def getter_b(self):
    """B doc."""


copied = property(getter_a).getter(getter_b)
assert copied.__name__ == 'getter_b'
assert copied.__doc__ == 'B doc.'
assert property(getter_a, doc='Given.').getter(getter_b).__doc__ == 'Given.'


# === coroutine reprs use the __qualname__ ===
class Coro:
    async def method(self):
        return 1


coro = Coro().method()
assert repr(coro).startswith('<coroutine object Coro.method at 0x')
import asyncio

assert asyncio.run(coro) == 1

# === argument errors name the __qualname__ ===
try:
    C().method(1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'C.method() takes 1 positional argument but 2 were given'
try:
    inner(x=1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "outer.<locals>.inner() got an unexpected keyword argument 'x'"
