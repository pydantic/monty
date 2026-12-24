# Builtin container repr is iterative, so nesting past the recursion limit still
# matches CPython instead of writing `[...]`.

from collections import deque


def nest_list(depth):
    value = []
    for _ in range(depth):
        value = [value]
    return value


def nest_tuple(depth):
    value = (0,)
    for _ in range(depth):
        value = (value,)
    return value


def nest_dict(depth):
    value = {}
    for _ in range(depth):
        value = {'k': value}
    return value


# === lists nested past the default and test recursion limits ===
assert repr(nest_list(80)) == '[' * 81 + ']' * 81
assert repr(nest_list(1500)) == '[' * 1501 + ']' * 1501
assert str(nest_list(80)) == '[' * 81 + ']' * 81

# === tuples, dicts, deques, sets and frozensets ===
assert repr(nest_tuple(80)) == '(' * 81 + '0' + ',)' * 81
assert repr(nest_dict(80)) == "{'k': " * 80 + '{}' + '}' * 80

deep_deque = deque()
for _ in range(80):
    deep_deque = deque([deep_deque])
assert repr(deep_deque) == 'deque([' * 81 + '])' * 81

deep_frozenset = frozenset()
for _ in range(20):
    deep_frozenset = frozenset([deep_frozenset])
expected_frozenset = 'frozenset({' * 20 + 'frozenset()' + '})' * 20
assert repr(deep_frozenset) == expected_frozenset
assert repr({deep_frozenset}) == '{' + expected_frozenset + '}'

# === cycles still use the short placeholders ===
cycle = []
cycle.append(cycle)
assert repr(cycle) == '[[...]]'
