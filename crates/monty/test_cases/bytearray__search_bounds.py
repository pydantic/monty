for method in ['find', 'count', 'index', 'rfind', 'rindex', 'startswith', 'endswith']:
    for position in ['start', 'end']:
        for mutation in ['clear', 'grow']:
            a = bytearray(b'abc')
            calls = []

            class Bound:
                def __init__(self, name):
                    self.name = name

                def __index__(self):
                    calls.append(self.name)
                    if self.name == position:
                        if mutation == 'clear':
                            a.clear()
                        else:
                            a.extend(b'abc')
                    return 0 if self.name == 'start' else 6

            needle = b'cabc' if method == 'endswith' else b'a'
            try:
                result = getattr(a, method)(needle, Bound('start'), Bound('end'))
            except ValueError:
                assert method in ['index', 'rindex'] and mutation == 'clear'
            else:
                expected = {
                    'find': 0 if mutation == 'grow' else -1,
                    'count': 2 if mutation == 'grow' else 0,
                    'index': 0,
                    'rfind': 3 if mutation == 'grow' else -1,
                    'rindex': 3,
                    'startswith': mutation == 'grow',
                    'endswith': mutation == 'grow',
                }
                assert result == expected[method], (method, position, mutation, result)
            assert calls == ['start', 'end']


# Bound conversion can also replace a mutable needle.
class Start:
    def __index__(self):
        needle[:] = b'bc'
        return 0


for data in [b'abc', bytearray(b'abc')]:
    needle = bytearray(b'x')
    assert data.find(needle, Start()) == 1


# Borrow the separator and receiver only after maxsplit has run.
class MaxSplit:
    def __index__(self):
        sep[:] = b'::'
        data.extend(b'::c')
        return 1


for split, expected in [('split', [b'a', b'b::c']), ('rsplit', [b'a::b', b'c'])]:
    data = bytearray(b'a::b')
    sep = bytearray(b',')
    assert getattr(data, split)(sep, MaxSplit()) == expected
