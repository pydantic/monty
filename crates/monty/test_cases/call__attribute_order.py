events = []


class C:
    def method(self, *args, **kwargs):
        events.append('original')
        return args, kwargs


x = C()
original = C.method


def receiver():
    events.append('receiver')
    return x


def replace():
    events.append('argument')
    C.method = lambda self, *args, **kwargs: 'replacement'
    return 7


assert receiver().method(replace()) == ((7,), {})
assert events == ['receiver', 'argument', 'original']
assert x.method(7) == 'replacement'

# Every call form saves the member before arguments can replace it.
C.method = original
assert x.method(value=replace()) == ((), {'value': 7})
C.method = original
assert x.method(1, value=replace()) == ((1,), {'value': 7})
C.method = original
assert x.method(*[replace()]) == ((7,), {})
C.method = original
assert x.method(**{'value': replace()}) == ((), {'value': 7})
C.method = original
assert x.method(*[replace()], *[2], **{'a': 3}, **{'b': 4}) == ((7, 2), {'a': 3, 'b': 4})
C.method = original
assert C.method(x, replace()) == ((7,), {})

# Instance attributes remain unbound and are also saved before arguments.
x.method = lambda value: ('instance', value)


def replace_instance():
    x.method = lambda value: 'replacement'
    return 9


assert x.method(replace_instance()) == ('instance', 9)
assert x.method(9) == 'replacement'

# Missing attributes fail before evaluating arguments.
events.clear()
try:
    x.missing(replace())
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'C' object has no attribute 'missing'"
assert events == []

# A non-callable attribute is retrieved first but rejected after arguments run.
x.method = 42
events.clear()
try:
    x.method(replace())
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'int' object is not callable"
assert events == ['argument']

# Native calls retain positional, keyword and unpacked argument dispatch.
xs = []
xs.append(1)
xs.extend(*[[2, 3]])
xs.sort(reverse=True)
xs.sort(**{'reverse': True})
assert xs == [3, 2, 1]
try:
    xs.sort(**{'reverse': True}, **{'reverse': False})
except TypeError as exc:
    assert str(exc) == "list.sort() got multiple values for keyword argument 'reverse'"
else:
    assert False, 'expected duplicate keyword error'


# Nested calls can select a different method or the same name on a different type.
assert xs.count((1, 2).count(2)) == 1
xs.append(xs.index(1))
assert xs == [3, 2, 1, 2]

# A descriptor stored on the instance is an ordinary value, even after a call to that method.
xs.append(4)
x.method = list.append
x.method(xs, 5)
assert xs == [3, 2, 1, 2, 4, 5]


# A property selects the callable before its argument runs.
class PropertyCall:
    @property
    def callback(self):
        events.append('getter')
        return lambda value: value


events.clear()
assert PropertyCall().callback(replace()) == 7
assert events == ['getter', 'argument']


class Failing:
    @property
    def callback(self):
        events.append('getter')
        raise AttributeError('from getter')


events.clear()
try:
    Failing().callback(replace())
except AttributeError as exc:
    assert str(exc) == 'from getter'
else:
    assert False, 'expected AttributeError from getter'
assert events == ['getter']


# Read the descriptor once, before the argument runs.
class Descriptor:
    def __get__(self, instance, owner):
        events.append('descriptor')
        return lambda value: value


class WithDescriptor:
    callback = Descriptor()


events.clear()
assert WithDescriptor().callback(replace()) == 7
assert events == ['descriptor', 'argument']

for receiver in ([], list, list[int], 1):
    events.clear()
    try:
        receiver.missing(replace())
    except AttributeError:
        pass
    else:
        assert False, 'expected AttributeError'
    assert events == []
