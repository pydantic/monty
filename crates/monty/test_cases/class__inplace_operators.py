import operator

calls = []


def add_in_place(self, other):
    calls.append((self, other))
    return self


class Base:
    __iadd__ = add_in_place

    def __add__(self, other):
        return 'binary'


class Child(Base):
    pass


x = alias = Child()
x.__iadd__ = None
x += 1
assert x is alias
assert operator.iadd(x, 2) is alias
assert calls == [(alias, 1), (alias, 2)]


def slot(name):
    def inplace(self, other):
        calls.append((name, self, other))
        return other

    return inplace


class AllSlots:
    __iadd__ = slot('+=')
    __isub__ = slot('-=')
    __imul__ = slot('*=')
    __imatmul__ = slot('@=')
    __itruediv__ = slot('/=')
    __ifloordiv__ = slot('//=')
    __imod__ = slot('%=')
    __ipow__ = slot('**=')
    __ilshift__ = slot('<<=')
    __irshift__ = slot('>>=')
    __iand__ = slot('&=')
    __ior__ = slot('|=')
    __ixor__ = slot('^=')

    def __getitem__(self, key):
        return key


def syntax(symbol, left, right):
    if symbol == '+=':
        left += right
    elif symbol == '-=':
        left -= right
    elif symbol == '*=':
        left *= right
    elif symbol == '@=':
        left @= right
    elif symbol == '/=':
        left /= right
    elif symbol == '//=':
        left //= right
    elif symbol == '%=':
        left %= right
    elif symbol == '**=':
        left **= right
    elif symbol == '<<=':
        left <<= right
    elif symbol == '>>=':
        left >>= right
    elif symbol == '&=':
        left &= right
    elif symbol == '|=':
        left |= right
    elif symbol == '^=':
        left ^= right
    else:
        raise AssertionError(symbol)
    return left


for symbol, function in [
    ('+=', operator.iadd),
    ('-=', operator.isub),
    ('*=', operator.imul),
    ('@=', operator.imatmul),
    ('/=', operator.itruediv),
    ('//=', operator.ifloordiv),
    ('%=', operator.imod),
    ('**=', operator.ipow),
    ('<<=', operator.ilshift),
    ('>>=', operator.irshift),
    ('&=', operator.iand),
    ('|=', operator.ior),
    ('^=', operator.ixor),
]:
    left, right = AllSlots(), AllSlots()
    calls.clear()
    assert syntax(symbol, left, right) is right
    assert calls == [(symbol, left, right)]
    calls.clear()
    assert function(left, right) is right
    assert calls == [(symbol, left, right)]
    for invoke in (function, lambda a, b: syntax(symbol, a, b)):
        try:
            invoke(None, None)
        except TypeError as exc:
            assert str(exc) == f"unsupported operand type(s) for {symbol}: 'NoneType' and 'NoneType'"
        else:
            assert False

calls.clear()
assert operator.iconcat(left, right) is right
assert calls == [('+=', left, right)]


class Direct:
    def __add__(self, other):
        calls.append('add')
        return NotImplemented

    def __radd__(self, other):
        calls.append('radd')
        return self


class Declines(Direct):
    def __iadd__(self, other):
        calls.append('iadd')
        return NotImplemented


class Reflected(Declines):
    def __radd__(self, other):
        calls.append('subclass')
        return self


for cls, prefix in [(Direct, []), (Declines, ['iadd'])]:
    calls.clear()
    try:
        operator.iadd(cls(), cls())
    except TypeError as exc:
        assert str(exc) == f"unsupported operand type(s) for +=: '{cls.__name__}' and '{cls.__name__}'"
    else:
        assert False
    assert calls == prefix + ['add']
    calls.clear()
    rhs_obj = Reflected()
    assert operator.iadd(cls(), rhs_obj) is rhs_obj
    assert calls == prefix + ['subclass']

calls.clear()
other = Direct()
assert operator.iadd(Declines(), other) is other
assert calls == ['iadd', 'add', 'radd']


class ReturnsNone(Direct):
    def __iadd__(self, other):
        calls.append('handled')


class Sub(ReturnsNone):
    def __radd__(self, other):
        raise AssertionError


calls.clear()
x = ReturnsNone()
x += Sub()
assert x is None and calls == ['handled']


class Invalid(Direct):
    __iadd__ = None


class Raises(Declines):
    def __add__(self, other):
        calls.append('error')
        raise TypeError('inside add')


for obj, message, expected in [
    (Invalid(), "'NoneType' object is not callable", []),
    (Raises(), 'inside add', ['iadd', 'error']),
]:
    calls.clear()
    try:
        obj += Direct()
    except TypeError as exc:
        assert str(exc) == message
    else:
        assert False
    assert calls == expected


class Container:
    def __getitem__(self, key):
        calls.append(('get', key))
        return self.item

    def __setitem__(self, key, value):
        calls.append(('set', key, value))
        if self.fail:
            raise ValueError('setter')
        self.item = value


container = Container()
container.fail = False


def get_container():
    calls.append('container')
    return container


def get_key():
    calls.append('key')
    return 3


def rhs():
    calls.append('rhs')
    return 5


calls.clear()
container.item = alias = Child()
get_container()[get_key()] += rhs()
assert calls == ['container', 'key', ('get', 3), 'rhs', (alias, 5), ('set', 3, alias)]
calls.clear()
alias += alias
assert calls == [(alias, alias)]
container.item = AllSlots()
replacement = []
container.item += replacement
assert container.item is replacement


class Mutating(Direct):
    def __init__(self):
        self.items = []

    def __iadd__(self, value):
        self.items.append(value)
        if value == 1:
            raise ValueError('operation')
        return self


container.item = alias = Mutating()
container.fail = True
for value, message in [(1, 'operation'), (2, 'setter')]:
    calls.clear()
    try:
        container[0] += value
    except ValueError as exc:
        assert str(exc) == message
    else:
        assert False
    assert calls == ([('get', 0)] if value == 1 else [('get', 0), ('set', 0, alias)])
assert alias.items == [1, 2]


# Piko assigns closures to class slots and shares storage with sliced views.
def update(operation):
    def apply(self, other):
        for i in self.indices:
            self.data[i] = operation(self.data[i], other)
        return self

    return apply


class Array:
    __ipow__ = update(operator.pow)
    __ifloordiv__ = update(operator.floordiv)
    __imod__ = update(operator.mod)

    def __init__(self, data, indices):
        self.data = data
        self.indices = indices

    def __getitem__(self, key):
        return Array(self.data, self.indices[key])


parent = Array([1, 2, 3, 4], [0, 1, 2, 3])
view = alias = parent[1:]
view **= 2
view //= 2
view %= 5
assert view is alias
assert parent.data == [1, 2, 4, 3]
