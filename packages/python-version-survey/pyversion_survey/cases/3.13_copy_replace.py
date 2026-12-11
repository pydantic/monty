import copy
from collections import namedtuple
from dataclasses import dataclass


@dataclass(frozen=True)
class P:
    x: int
    y: int = 0


p = copy.replace(P(1, 2), y=5)
print(p, p == P(1, 5))
Pt = namedtuple('Pt', 'x y')
print(copy.replace(Pt(1, 2), x=9))
