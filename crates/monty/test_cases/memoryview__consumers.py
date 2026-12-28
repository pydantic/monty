import copy

assert int.from_bytes(memoryview(b'.123.')[1:-1], 'big') == 0x313233
assert b'%.2b' % memoryview(b'1.2.3')[::2] == b'12'

assert int(memoryview(b'123')) == 123
assert int(memoryview(b' -1_234 ')) == -1234
assert int(memoryview(b'1234').cast('I')) == 1234
assert int(memoryview(b'1234').cast('B', [2, 2])) == 1234

view = memoryview(b'password')

for value in [view, iter(view)]:
    for copier in [copy.copy, copy.deepcopy]:
        try:
            copier(value)
        except TypeError as exc:
            expected = (
                'cannot pickle memoryview objects'
                if type(value) is memoryview
                else "cannot pickle 'memory_iterator' object"
            )
            assert str(exc) == expected
        else:
            assert False
