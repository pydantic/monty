# Method calls on a user class instance, so the class lookup is on the hot path:
# `add` is the class's own method, `get` is inherited through two bases.


class Base:
    def __init__(self) -> None:
        self.total = 0

    def get(self) -> int:
        return self.total


class Middle(Base):
    pass


class Counter(Middle):
    def add(self, k: int) -> None:
        self.total += k


c = Counter()
r = 0
for i in range(10_000):
    c.add(i)
    r += c.get()
assert r == 166_666_665_000
