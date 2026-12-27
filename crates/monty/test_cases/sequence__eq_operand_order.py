# Searching a container evaluates `element == value`, so the element's `__eq__`
# decides before the searched-for value's does.
from collections import deque, namedtuple


class Always:
    def __eq__(self, other):
        return True


class Never:
    def __eq__(self, other):
        return False


class Defers:
    def __eq__(self, other):
        return NotImplemented


Point = namedtuple('Point', 'x y')


def index_of(seq, value):
    try:
        return seq.index(value)
    except ValueError:
        return None


# === count() and index() ===
for make in (list, tuple, deque, Point._make):
    assert make([Always(), Always()]).count(Never()) == 2, 'count asks the elements'
    assert make([Never(), Never()]).count(Always()) == 0, 'count ignores the value when the elements answer'
    assert index_of(make([Never(), Always()]), Never()) == 1, 'index asks the elements'
    assert index_of(make([Never(), Never()]), Always()) is None, 'index ignores the value when the elements answer'

    # the value's `__eq__` still runs when the element returns NotImplemented
    assert make([Defers(), Defers()]).count(Always()) == 2, 'count falls back to the value'
    assert index_of(make([Defers(), Defers()]), Always()) == 0, 'index falls back to the value'

    # identity wins without calling `__eq__`
    never = Never()
    assert make([Never(), never]).count(never) == 1, 'count accepts the same object'
    assert index_of(make([Never(), never]), never) == 1, 'index accepts the same object'

# === remove() ===
for make in (list, deque):
    first, second = Never(), Always()
    items = make([first, second])
    items.remove(Never())
    assert len(items) == 1 and items[0] is first, 'remove asks the elements'
    try:
        items.remove(Always())
        assert False, 'expected ValueError'
    except ValueError:
        pass
    assert len(items) == 1, 'remove ignores the value when the elements answer'

# === `in` ===
for make in (list, tuple, deque, iter, lambda items: Point(items[0], items[0]), lambda items: (x for x in items)):
    assert Never() in make([Always()]), 'in asks the elements'
    assert Always() not in make([Never()]), 'in ignores the value when the elements answer'
    assert Always() in make([Defers()]), 'in falls back to the value'
