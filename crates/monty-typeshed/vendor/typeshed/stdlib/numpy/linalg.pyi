# Monty's `numpy.linalg` subset: `norm`.
# See docs/limitations/numpy.md for what is missing and what differs from NumPy.
from typing import Any

from numpy import _ArrayLike

def norm(
    x: _ArrayLike,
    ord: float | str | None = None,
    axis: int | tuple[int, ...] | None = None,
    keepdims: bool = False,
) -> Any: ...
