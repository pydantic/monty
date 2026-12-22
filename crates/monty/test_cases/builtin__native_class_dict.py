from collections import Counter, defaultdict
from datetime import date
from decimal import Context

namespace = list.__dict__
assert type(namespace).__name__ == 'mappingproxy'
assert namespace is not list.__dict__
assert namespace == list.__dict__
assert namespace['append'] is list.append
assert [*namespace] == list(namespace.keys())
assert namespace != []
assert str.__dict__['maketrans']('a', 'b') == {97: 98}
assert complex.__dict__['real'].__get__(3 + 4j) == 3
context = Context(prec=7)
if 'prec' in Context.__dict__:
    assert Context.__dict__['prec'].__get__(context) == 7
else:
    # CPython's pure-Python decimal implementation stores precision on each instance.
    assert context.__dict__['prec'] == 7
assert namespace.get('append') is list.append
assert namespace.get('missing', 42) == 42
assert 'append' in namespace.keys()
assert list.append in namespace.values()
assert ('append', list.append) in namespace.items()
assert len(namespace) == len(list(namespace))
assert list(reversed(namespace)) == list(namespace)[::-1]
assert repr(namespace).startswith('mappingproxy({')
assert str(namespace).startswith('{')
assert 'get' not in defaultdict.__dict__
assert defaultdict.get is dict.get
assert date.__dict__['min'] == date.min

copied = namespace.copy()
assert copied.pop('append') is list.append
assert namespace['append'] is list.append
assert dict(namespace) == namespace
copied.update(namespace)
assert copied == namespace
assert {**namespace} == copied
for left, right in [(namespace, []), ([], namespace)]:
    try:
        left | right
    except TypeError:
        pass
    else:
        assert False, 'accepted a list in a mapping union'

assert (namespace | {'append': 3})['append'] == 3
assert ({'append': 3} | namespace)['append'] is list.append
match namespace:
    case {'append': method}:
        assert method is list.append
    case _:
        assert False, 'mapping pattern missed append'

try:
    namespace['append'] = None
except TypeError:
    pass
else:
    assert False, 'wrote through a class namespace'

try:
    namespace |= {'extra': True}
except TypeError:
    pass
else:
    assert False, 'updated a class namespace'

assert not hasattr(namespace, 'clear')
try:
    dict.clear(namespace)
except TypeError:
    pass
else:
    assert False, 'dict.clear accepted a class namespace'

# === CPython test_meth_class_get ===
raw = dict.__dict__['fromkeys']
assert type(raw).__name__ == 'classmethod_descriptor'
assert raw.__objclass__ is dict
assert raw is dict.__dict__['fromkeys']
try:
    raw()
except TypeError as exc:
    assert str(exc) == "descriptor 'fromkeys' of 'dict' object needs an argument"
else:
    assert False, 'unbound class method accepted a missing receiver'

assert raw(dict, ['a'], 42) == {'a': 42}
assert type(raw(defaultdict, ['a'])) is defaultdict
counter = raw(Counter, ['a'], 3)
assert type(counter) is Counter
assert counter['a'] == 3 and counter['missing'] == 0
assert raw.__get__(None, defaultdict).__self__ is defaultdict
assert raw.__get__({}).__self__ is dict
for wrong in [list, {}]:
    try:
        raw(wrong, [])
    except TypeError:
        pass
    else:
        assert False, 'classmethod descriptor accepted an unrelated receiver'

keys = [1, 2, 3]
expected = {1: None, 2: None, 3: None}
assert dict.fromkeys(keys) == expected
assert {}.fromkeys(keys) == expected
assert raw.__get__(None, dict)(keys) == expected
assert raw.__get__({})(keys) == expected

wrong_type = "descriptor 'fromkeys' requires a subtype of 'dict' but received 'int'"
for args, message in [
    ((None, None), '__get__(None, None) is invalid'),
    ((42,), wrong_type),
    ((None, 42), "descriptor 'fromkeys' for type 'dict' needs a type, not a 'int' as arg 2"),
    ((None, int), wrong_type),
]:
    try:
        raw.__get__(*args)
    except TypeError as exc:
        assert str(exc) == message
    else:
        assert False
