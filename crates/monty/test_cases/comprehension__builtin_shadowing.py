# Module-level comprehension targets can shadow builtin functions and types.
assert [id for id in ['a', 'b']] == ['a', 'b']
assert [str for str in ['a']] == ['a']
assert [type for type in ['a']] == ['a']
assert [len for len in [1, 2, 3]] == [1, 2, 3]
assert [sum for sum in [4, 5]] == [4, 5]

assert {id for id in ['a', 'b']} == {'a', 'b'}
assert {id: 1 for id in ['a', 'b']} == {'a': 1, 'b': 1}
values = (id for id in ['a', 'b'])
assert list(values) == ['a', 'b']

assert [id for id in [0, 1, 2] if id > 0] == [1, 2]
assert [(id, str) for id in [1, 2] for str in ['a', 'b']] == [(1, 'a'), (1, 'b'), (2, 'a'), (2, 'b')]
assert [(id, str) for id, str in [(1, 'a'), (2, 'b')]] == [(1, 'a'), (2, 'b')]
assert [len for len in []] == []
assert [str() for str in [lambda: 'local']] == ['local']
assert [len(str) for str in ['ab']] == [2]
assert len([10, 20]) == 2
assert callable(id)

rows = [[1, 2], [3, 4]]
assert [[id for id in id] for id in rows] == rows
assert [[id for id in [1, 2]] for id in [3, 4]] == [[1, 2], [1, 2]]
# Closures over the target share its final binding.
functions = [lambda: id for id in ['a', 'b']]
assert [function() for function in functions] == ['b', 'b']

try:
    [x for x in [1] for y in [sum] for sum in [2]]
except UnboundLocalError:
    pass
else:
    assert False, 'expected an unbound comprehension target'

# The first iterable uses its enclosing scope, even when it reads the target name.
assert [len for len in [len([10, 20])]] == [2]
len = [1, 2, 3]
assert [len for len in len] == [1, 2, 3]
assert len == [1, 2, 3]

id = 'outer'
assert [id for id in ['inner']] == ['inner']
assert id == 'outer'


def function_scope():
    return [str for str in ['a']]


assert function_scope() == ['a']
