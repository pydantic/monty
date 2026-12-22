# === Positional calls of plain methods ===
class Calc:
    def zero(self):
        return 'zero'

    def one(self, a):
        return a

    def three(self, a, b, c):
        return (a, b, c)

    def four(self, a, b, c, d):
        return a + b + c + d

    def me(self):
        return self


calc = Calc()
assert calc.zero() == 'zero'
assert calc.one(1) == 1
assert calc.three(1, 2, 3) == (1, 2, 3)
assert calc.four(1, 2, 3, 4) == 10
assert calc.me() is calc
assert calc.me().me().three('a', 'b', 'c') == ('a', 'b', 'c')


# === Arguments that are themselves method calls ===
def args_order():
    seen = []

    class Log:
        def add(self, x):
            seen.append(x)
            return x

        def three(self, a, b, c):
            return [a, b, c]

    log = Log()
    assert log.three(log.add(1), log.add(2), log.add(3)) == [1, 2, 3]
    assert seen == [1, 2, 3]


args_order()


# === Methods the exact-arity call does not cover ===
class Shapes:
    def defaults(self, a, b=2, c=3):
        return (a, b, c)

    def star(self, *args):
        return args

    def kwonly(self, a, *, b):
        return (a, b)

    def kwargs(self, **kw):
        return kw

    def closure(self, a, b, c):
        def inner():
            return a + b + c

        return inner()

    def gen(self, a, b, c):
        yield a
        yield b
        yield c

    @classmethod
    def cls(cls, a, b, c):
        return (cls.__name__, a, b, c)

    @staticmethod
    def static(a, b, c):
        return (a, b, c)


s = Shapes()
assert s.defaults(1) == (1, 2, 3)
assert s.defaults(1, 5, 6) == (1, 5, 6)
assert s.star(1, 2, 3) == (1, 2, 3)
assert s.kwonly(1, b=2) == (1, 2)
assert s.kwargs(a=1) == {'a': 1}
assert s.closure(1, 2, 3) == 6
assert list(s.gen(1, 2, 3)) == [1, 2, 3]
assert s.cls(1, 2, 3) == ('Shapes', 1, 2, 3)
assert Shapes.cls(1, 2, 3) == ('Shapes', 1, 2, 3)
assert s.static(1, 2, 3) == (1, 2, 3)
assert calc.three(1, 2, c=3) == (1, 2, 3)


# === A function stored on the instance takes no self ===
def free(a, b, c):
    return (a, b, c)


calc.free = free
assert calc.free(1, 2, 3) == (1, 2, 3)
calc.three = free
assert calc.three(4, 5, 6) == (4, 5, 6)
del calc.three
assert calc.three(4, 5, 6) == (4, 5, 6)

# === Wrong argument counts report the method's own error ===
try:
    calc.three(1, 2)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "Calc.three() missing 1 required positional argument: 'c'"

try:
    calc.zero(1, 2, 3)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'Calc.zero() takes 1 positional argument but 4 were given'


# === Recursion through methods ===
class Tree:
    def depth(self, n, acc, step):
        if n == 0:
            return acc
        return self.depth(n - 1, acc + step, step)


assert Tree().depth(20, 0, 2) == 40
