# Method calls with zero, one and three positional arguments, which run without
# repacking the arguments when the method is a plain `def`.


class Point:
    def __init__(self) -> None:
        self.x = 0

    def reset(self) -> None:
        self.x = 0

    def move(self, dx: int) -> int:
        return dx

    def scale(self, a: int, b: int, c: int) -> int:
        return a + b + c


p = Point()
r = 0
for i in range(10_000):
    p.reset()
    r += p.move(i)
    r += p.scale(i, 1, 2)
assert r == 99_990_000 + 30_000
