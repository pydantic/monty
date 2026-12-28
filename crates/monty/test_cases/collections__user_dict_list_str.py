import copy
from collections import UserDict, UserList, UserString

# === UserDict ===
d0 = UserDict()
assert len(d0) == 0
assert not d0
assert d0 == {}
assert repr(d0) == '{}'

d1 = UserDict({'a': 1, 'b': 2}, c=3)
assert len(d1) == 3
assert bool(d1) is True
assert d1['a'] == 1
assert d1['b'] == 2
assert d1['c'] == 3
assert 'a' in d1
assert 'z' not in d1
assert d1.get('a') == 1
assert d1.get('z') is None
assert d1.get('z', 99) == 99

# Positional-only `dict` parameter allows `dict` as a keyword key.
dk = UserDict(dict=1, other=2)
assert dk['dict'] == 1
assert dk['other'] == 2
assert dk == {'dict': 1, 'other': 2}

# Mutations and dict-like methods.
d1['d'] = 4
assert d1['d'] == 4
del d1['b']
assert 'b' not in d1
assert d1.pop('c') == 3
assert d1.pop('c', 'fallback') == 'fallback'
assert d1.setdefault('a', 100) == 1
assert d1.setdefault('e', 5) == 5
assert d1.popitem() == ('e', 5)
d1.update({'f': 6}, g=7)
assert d1 == {'a': 1, 'd': 4, 'f': 6, 'g': 7}
d1.update([('h', 8)])
assert d1['h'] == 8
assert list(d1.keys()) == ['a', 'd', 'f', 'g', 'h']
assert list(d1.values()) == [1, 4, 6, 7, 8]
assert list(d1.items()) == [('a', 1), ('d', 4), ('f', 6), ('g', 7), ('h', 8)]
assert 'a' in d1.keys()
assert 4 in d1.values()
assert ('f', 6) in d1.items()
assert len(d1.keys()) == 5
assert d1.keys() == {'a', 'd', 'f', 'g', 'h'}
assert d1.items() == {('a', 1), ('d', 4), ('f', 6), ('g', 7), ('h', 8)}

# Or / ror / ior.
u1 = UserDict({'a': 1})
u2 = UserDict({'b': 2})
assert (u1 | u2) == {'a': 1, 'b': 2}
assert type(u1 | u2) is UserDict
assert (u1 | {'c': 3}) == {'a': 1, 'c': 3}
assert ({'z': 0} | u1) == {'z': 0, 'a': 1}
assert type({'z': 0} | u1) is UserDict
u1 |= u2
assert u1 == {'a': 1, 'b': 2}
u1 |= {'c': 3}
assert u1 == {'a': 1, 'b': 2, 'c': 3}

# Copy and fromkeys.
c1 = u1.copy()
assert type(c1) is UserDict
assert c1 == u1
assert c1.data is not u1.data
fk = UserDict.fromkeys(['x', 'y'], 0)
assert type(fk) is UserDict
assert fk == {'x': 0, 'y': 0}
fk.clear()
assert len(fk) == 0

# Unhashable.
try:
    hash(UserDict())
    assert False, 'UserDict should be unhashable'
except TypeError:
    pass


# Subclassing UserDict: __missing__, __setitem__ interception, copy, super().
class MissingDict(UserDict):
    def __missing__(self, key):
        return f'missing:{key}'


md = MissingDict(a=1)
assert md['a'] == 1
assert md['nope'] == 'missing:nope'
assert md.get('nope', 'fallback') == 'fallback'
assert 'nope' not in md
assert type(md.copy()) is MissingDict
assert type(md | {'b': 2}) is MissingDict


class TrackingDict(UserDict):
    def __init__(self, initial=None, /, **kwargs):
        self.writes = []
        super().__init__(initial, **kwargs)

    def __setitem__(self, key, value):
        self.writes.append(key)
        super().__setitem__(key, value)


td = TrackingDict({'x': 1}, y=2)
assert td.writes == ['x', 'y']
td.update({'z': 3})
assert td.writes == ['x', 'y', 'z']
assert td == {'x': 1, 'y': 2, 'z': 3}


# UserDict.copy() on subclass preserves subclass type and attributes.
td_copy = td.copy()
assert type(td_copy) is TrackingDict
assert td_copy == td
assert td_copy.data is not td.data


# === UserList ===
l0 = UserList()
assert len(l0) == 0
assert not l0
assert l0 == []
assert repr(l0) == '[]'

l1 = UserList([1, 2, 3])
assert len(l1) == 3
assert l1[0] == 1
assert l1[-1] == 3
assert 2 in l1
assert 9 not in l1
assert type(l1[1:]) is UserList
assert l1[1:] == [2, 3]
assert list(iter(l1)) == [1, 2, 3]
assert list(l1.__reversed__()) == [3, 2, 1]

# Comparisons with UserList and list.
assert l1 == UserList([1, 2, 3])
assert l1 == [1, 2, 3]
assert l1 != [1, 2]
assert l1 < UserList([1, 2, 4])
assert l1 <= [1, 2, 3]
assert l1 > [1, 2, 2]
assert l1 >= UserList([1, 2, 3])

# Operators preserve UserList type.
assert type(l1 + [4]) is UserList
assert (l1 + [4]) == [1, 2, 3, 4]
assert type([0] + l1) is UserList
assert ([0] + l1) == [0, 1, 2, 3]
assert type(l1 * 2) is UserList
assert (l1 * 2) == [1, 2, 3, 1, 2, 3]
assert type(2 * l1) is UserList
assert (2 * l1) == [1, 2, 3, 1, 2, 3]

# In-place and mutating methods.
l1 += [4]
assert l1 == [1, 2, 3, 4]
l1 *= 2
assert l1 == [1, 2, 3, 4, 1, 2, 3, 4]
l1.append(5)
l1.insert(0, 0)
assert l1[0] == 0 and l1[-1] == 5
assert l1.pop() == 5
l1.remove(0)
assert l1.count(1) == 2
assert l1.index(3) == 2
l1.reverse()
assert l1[:4] == [4, 3, 2, 1]
l1.sort()
assert l1 == [1, 1, 2, 2, 3, 3, 4, 4]
l1.extend(UserList([5, 6]))
assert l1[-2:] == [5, 6]
l1[0] = 10
assert l1[0] == 10
del l1[0]
assert len(l1) == 9
lc = l1.copy()
assert type(lc) is UserList
assert lc == l1
assert lc.data is not l1.data
l1.clear()
assert len(l1) == 0

# Unhashable.
try:
    hash(UserList())
    assert False, 'UserList should be unhashable'
except TypeError:
    pass


# Subclassing UserList preserves subclass type.
class MyList(UserList):
    pass


ml = MyList([1, 2, 3])
assert type(ml[:2]) is MyList
assert type(ml + [4]) is MyList
assert type([0] + ml) is MyList
assert type(ml * 2) is MyList
assert type(ml.copy()) is MyList
ml_copy = ml.copy()
assert type(ml_copy) is MyList
assert ml_copy.data is not ml.data


# === UserString ===
s0 = UserString('hello')
assert str(s0) == 'hello'
assert repr(s0) == "'hello'"
assert len(s0) == 5
assert 'ell' in s0
assert UserString('lo') in s0
assert hash(s0) == hash('hello')
assert s0 == 'hello'
assert s0 == UserString('hello')
assert s0 < 'world'
assert s0 <= UserString('hello')
assert s0 > 'abc'
assert s0 >= 'hello'
assert type(s0[1:4]) is UserString
assert s0[1:4] == 'ell'
assert list(iter(s0)) == ['h', 'e', 'l', 'l', 'o']
assert list(s0.__reversed__()) == ['o', 'l', 'l', 'e', 'h']
assert int(UserString('42')) == 42
assert float(UserString('3.5')) == 3.5

# Operators.
assert type(s0 + '!') is UserString
assert (s0 + '!') == 'hello!'
assert type('say ' + s0) is UserString
assert ('say ' + s0) == 'say hello'
assert type(s0 * 2) is UserString
assert (s0 * 2) == 'hellohello'
assert type(2 * s0) is UserString
assert (2 * s0) == 'hellohello'
assert (UserString('hi %s') % 'there') == 'hi there'
assert ('hi %s' % UserString('there')) == 'hi there'

# String methods.
assert type(s0.upper()) is UserString and s0.upper() == 'HELLO'
assert type(s0.lower()) is UserString and s0.lower() == 'hello'
assert type(s0.capitalize()) is UserString and s0.capitalize() == 'Hello'
assert type(s0.title()) is UserString and s0.title() == 'Hello'
assert type(s0.swapcase()) is UserString and s0.swapcase() == 'HELLO'
assert type(UserString('  hi  ').strip()) is UserString and UserString('  hi  ').strip() == 'hi'
assert UserString('  hi  ').lstrip() == 'hi  '
assert UserString('  hi  ').rstrip() == '  hi'
assert s0.replace(UserString('l'), UserString('L')) == 'heLLo'
assert s0.find(UserString('ll')) == 2
assert s0.rfind('l') == 3
assert s0.index('e') == 1
assert s0.rindex('l') == 3
assert s0.count('l') == 2
assert s0.startswith('he') is True
assert s0.endswith('lo') is True
assert s0.removeprefix('he') == 'llo'
assert s0.removesuffix('lo') == 'hel'
assert s0.split('l') == ['he', '', 'o']
assert s0.rsplit('l', 1) == ['hel', 'o']
assert UserString('a\nb').splitlines() == ['a', 'b']
assert s0.partition('l') == ('he', 'l', 'lo')
assert s0.rpartition('l') == ('hel', 'l', 'o')
assert UserString('-').join(['a', 'b']) == 'a-b'
assert UserString('42').zfill(5) == '00042'
assert UserString('hi').center(6, '*') == '**hi**'
assert UserString('hi').ljust(4, '.') == 'hi..'
assert UserString('hi').rjust(4, '.') == '..hi'
assert UserString('a\tb').expandtabs(4) == 'a   b'
assert UserString('{x}').format(x=7) == '7'
assert UserString('{x}').format_map({'x': 7}) == '7'
table = UserString.maketrans('el', '31')
assert s0.translate(table) == 'h311o'
assert s0.isalpha() is True
assert s0.isalnum() is True
assert s0.isascii() is True
assert s0.islower() is True
assert UserString('HI').isupper() is True
assert UserString('123').isdigit() is True
assert UserString('   ').isspace() is True
assert UserString('foo_bar').isidentifier() is True
assert s0.encode('utf-8') == b'hello'


# Subclassing UserString preserves subclass type.
class MyStr(UserString):
    pass


ms = MyStr('abc')
assert type(ms.upper()) is MyStr
assert type(ms[0]) is MyStr
assert type(ms + 'd') is MyStr
assert type('z' + ms) is MyStr
assert type(ms * 2) is MyStr
