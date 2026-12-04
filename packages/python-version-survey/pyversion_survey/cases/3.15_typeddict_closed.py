from typing import NoExtraItems, TypedDict


class Movie(TypedDict, extra_items=int):
    name: str


class Point(TypedDict, closed=True):
    x: int


print(Movie.__extra_items__)
print(Point.__closed__, Point.__extra_items__ is NoExtraItems)
print(Movie(name='x', year=1999))
