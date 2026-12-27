from functools import Placeholder as _, partial


def f(a, b, c):
    return f'{a}-{b}-{c}'


g = partial(f, _, 'B')
print(g('A', 'C'))
h = partial(g, 'X')
print(h('Y'))
print(partial(f, _, _, 'C')('A', 'B'))
