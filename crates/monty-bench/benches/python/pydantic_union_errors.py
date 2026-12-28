# `TypeAdapter.validate_python` on a list where every item fails a smart-mode union, so each
# item files errors under every member's location label (`int`, `list[str]`, `Point`); the
# passing path is covered by `pydantic_validate_python.py`.
from dataclasses import dataclass

from pydantic import TypeAdapter, ValidationError


@dataclass
class Point:
    x: int
    y: int


adapter = TypeAdapter(list[int | list[str] | Point])

items = [{'x': 'a', 'y': n} if n % 2 else [n, 'b', None] for n in range(100)]
count = 0
for _ in range(20):
    try:
        adapter.validate_python(items)
    except ValidationError as exc:
        count += exc.error_count()
assert count == 7000
