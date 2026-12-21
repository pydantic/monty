from collections import deque, namedtuple
from dataclasses import dataclass, field
from typing import Any, Optional

from pydantic import TypeAdapter, ValidationError


def errors(adapter, value, **kwargs):
    try:
        adapter.validate_python(value, **kwargs)
    except ValidationError as exc:
        return exc.errors(include_url=False)
    assert False, 'expected a ValidationError'


@dataclass
class Foo:
    x: int
    y: str = 'a'
    z: list[int] = field(default_factory=list)


# === A dict input builds a new instance ===
FooAdapter = TypeAdapter(Foo)
assert FooAdapter.validate_python({'x': 1}) == Foo(1)
assert FooAdapter.validate_python({'x': '1', 'y': 'b', 'z': ['1', 2]}) == Foo(1, 'b', [1, 2])
built = FooAdapter.validate_python({'x': 1})
assert isinstance(built, Foo)
assert built.z == []
assert built.z is not FooAdapter.validate_python({'x': 1}).z
# unknown keys are ignored
assert FooAdapter.validate_python({'x': 1, 'q': 2}) == Foo(1)
assert errors(FooAdapter, {'y': 1, 'q': 3}) == [
    {'type': 'missing', 'loc': ('x',), 'msg': 'Field required', 'input': {'y': 1, 'q': 3}},
    {'type': 'string_type', 'loc': ('y',), 'msg': 'Input should be a valid string', 'input': 1},
]
assert errors(FooAdapter, {}) == [{'type': 'missing', 'loc': ('x',), 'msg': 'Field required', 'input': {}}]
assert errors(FooAdapter, {'x': 'bad'}) == [
    {
        'type': 'int_parsing',
        'loc': ('x',),
        'msg': 'Input should be a valid integer, unable to parse string as an integer',
        'input': 'bad',
    }
]
assert errors(FooAdapter, {'x': 1, 'z': [1, 'q']})[0]['loc'] == ('z', 1)
assert errors(FooAdapter, 5) == [
    {
        'type': 'dataclass_type',
        'loc': (),
        'msg': 'Input should be a dictionary or an instance of Foo',
        'input': 5,
        'ctx': {'class_name': 'Foo'},
    }
]
assert errors(FooAdapter, [1])[0]['type'] == 'dataclass_type'
assert errors(FooAdapter, None)[0]['type'] == 'dataclass_type'
try:
    FooAdapter.validate_python({})
    assert False, 'expected a ValidationError'
except ValidationError as exc:
    assert exc.title == 'Foo'
    assert str(exc) == (
        '1 validation error for Foo\nx\n  Field required [type=missing, input_value={}, input_type=dict]\n'
        '    For further information visit https://errors.pydantic.dev/2.14/v/missing'
    )

# === An instance passes through unchanged ===
foo = Foo(2)
assert FooAdapter.validate_python(foo) is foo
assert FooAdapter.validate_python(foo, strict=True) is foo
assert errors(FooAdapter, {'x': 1}, strict=True) == [
    {
        'type': 'dataclass_exact_type',
        'loc': (),
        'msg': 'Input should be an instance of Foo',
        'input': {'x': 1},
        'ctx': {'class_name': 'Foo'},
    }
]


# === __post_init__ runs on the built instance ===
@dataclass
class WithPost:
    x: int

    def __post_init__(self):
        self.x += 1


assert TypeAdapter(WithPost).validate_python({'x': 1}).x == 2


@dataclass
class WithPostProperty:
    x: int

    @property
    def __post_init__(self):
        return self.increment

    def increment(self):
        self.x += 1


property_adapter = TypeAdapter(WithPostProperty)
assert property_adapter.validate_python({'x': 1}).x == 2
assert property_adapter.validate_json('{"x": 1}').x == 2


@dataclass
class Checked:
    x: int

    def __post_init__(self):
        if self.x < 0:
            raise ValueError('negative')


assert TypeAdapter(Checked).validate_python({'x': 1}) == Checked(1)
try:
    TypeAdapter(Checked).validate_python({'x': -1})
    assert False, 'expected an error'
except ValueError as exc:
    assert isinstance(exc, ValidationError) or str(exc) == 'negative'


# === Inherited fields and __post_init__ ===
# a plain subclass of a dataclass validates with its base's fields and builds the subclass
class PlainSub(Foo):
    pass


sub = TypeAdapter(PlainSub).validate_python({'x': '1', 'y': 'b'})
assert type(sub) is PlainSub
assert TypeAdapter(Foo).validate_python(sub, strict=True) is sub
assert (sub.x, sub.y, sub.z) == (1, 'b', [])
assert repr(TypeAdapter(PlainSub)) == 'TypeAdapter(PlainSub)'
assert errors(TypeAdapter(PlainSub), {}) == [{'type': 'missing', 'loc': ('x',), 'msg': 'Field required', 'input': {}}]


class SubWithPost(WithPost):
    pass


assert TypeAdapter(SubWithPost).validate_python({'x': 1}).x == 2


# a `__post_init__` inherited from a mixin runs
class PostMixin:
    def __post_init__(self):
        self.seen = True


@dataclass
class Mixed(PostMixin):
    x: int


mixed = TypeAdapter(Mixed).validate_python({'x': '1'})
assert mixed == Mixed(1)
assert mixed.seen


# === Recursive and nested dataclasses ===
@dataclass
class Node:
    value: int
    children: list['Node'] = field(default_factory=list)
    parent: Optional['Node'] = None


NodeAdapter = TypeAdapter(Node)
tree = NodeAdapter.validate_python(
    {'value': 1, 'children': [{'value': 2, 'children': [{'value': '3'}]}], 'parent': {'value': 0}}
)
assert tree == Node(1, [Node(2, [Node(3)])], Node(0))
assert errors(NodeAdapter, {'value': 1, 'children': [{'value': 'x'}]}) == [
    {
        'type': 'int_parsing',
        'loc': ('children', 0, 'value'),
        'msg': 'Input should be a valid integer, unable to parse string as an integer',
        'input': 'x',
    }
]
assert errors(NodeAdapter, {'value': 1, 'parent': 5})[0]['loc'] == ('parent',)
# a dict that contains itself is caught where the walk meets it again
cyclic = {'value': 1, 'children': []}
cyclic['children'].append(cyclic)
cyclic_error = errors(NodeAdapter, cyclic)[0]
assert (cyclic_error['type'], cyclic_error['loc'], cyclic_error['msg']) == (
    'recursion_loop',
    ('children', 0),
    'Recursion error - cyclic reference detected',
)
cyclic['children'].clear()
assert TypeAdapter(list[Foo]).validate_python([{'x': 1}, {'x': 2, 'y': 'b'}]) == [Foo(1), Foo(2, 'b')]
assert TypeAdapter(dict[str, Foo]).validate_python({'a': {'x': 1}}) == {'a': Foo(1)}
assert TypeAdapter(Foo | None).validate_python(None) is None
assert TypeAdapter(Foo | int).validate_python({'x': 1}) == Foo(1)
assert TypeAdapter(Foo | int).validate_python('3') == 3
assert errors(TypeAdapter(Foo | int), {'x': 'q'}) == [
    {
        'type': 'int_parsing',
        'loc': ('Foo', 'x'),
        'msg': 'Input should be a valid integer, unable to parse string as an integer',
        'input': 'q',
    },
    {'type': 'int_type', 'loc': ('int',), 'msg': 'Input should be a valid integer', 'input': {'x': 'q'}},
]


# === Fields typed with Any or without coercion ===
@dataclass
class Loose:
    data: Any
    tags: list = field(default_factory=list)


assert TypeAdapter(Loose).validate_python({'data': {'k': [1]}, 'tags': (1, 'a')}) == Loose({'k': [1]}, [1, 'a'])

# === The input may be mutated while it is validated ===
# A default_factory that appends to the list under validation: the walk is bounded by the
# list's length when validation began, as pydantic-core's is.
grown = [{'a': 1}, {'a': 2}]


def grow():
    grown.append({'a': 99})
    return 0


@dataclass
class Grower:
    a: int
    b: int = field(default_factory=grow)


assert len(TypeAdapter(list[Grower]).validate_python(grown)) == 2
assert len(grown) == 4

shrunk = [{'a': 1}, {'a': 2}, {'a': 3}]


@dataclass
class Shrinker:
    a: int
    b: int = field(default_factory=lambda: shrunk.pop() and 0)


assert len(TypeAdapter(list[Shrinker]).validate_python(shrunk)) == 2

# A factory that adds a key to the dict under validation: the new key is an unknown field, ignored.
poked = {'x': 1, 'inner': {}}


def poke():
    poked['extra'] = 1
    return 0


@dataclass
class Inner:
    n: int = field(default_factory=poke)


@dataclass
class Outer:
    x: int
    inner: Inner
    tail: int = 0


assert TypeAdapter(Outer).validate_python(poked) == Outer(1, Inner(0), 0)
assert poked == {'x': 1, 'inner': {}, 'extra': 1}

# A factory that adds, changes or removes a later field's key: the walk reads the dict as it is.
keyed = {'inner': {}, 'x': 1, 'later': 1}


def rewrite():
    keyed['tail'] = 5
    keyed['later'] = 9
    keyed.pop('x')
    return 0


@dataclass
class Rewriter:
    n: int = field(default_factory=rewrite)


@dataclass
class Rewritten:
    inner: Rewriter
    x: int = 0
    later: int = 0
    tail: int = 0


assert TypeAdapter(Rewritten).validate_python(keyed) == Rewritten(Rewriter(0), 0, 9, 5)

# === namedtuple ===
Point = namedtuple('Point', ['x', 'y'])
PointAdapter = TypeAdapter(Point)
assert PointAdapter.validate_python((1, 2)) == Point(1, 2)
assert PointAdapter.validate_python([1, 2]) == Point(1, 2)
assert PointAdapter.validate_python({'x': 1, 'y': 2}) == Point(1, 2)
assert PointAdapter.validate_python(Point(1, 2)) == Point(1, 2)
assert type(PointAdapter.validate_python([1, 2])) is Point
# namedtuple fields are untyped, so values pass through
assert PointAdapter.validate_python(('a', None)) == Point('a', None)
assert errors(PointAdapter, (1,)) == [{'type': 'missing', 'loc': (1,), 'msg': 'Field required', 'input': (1,)}]
assert errors(PointAdapter, (1, 2, 3)) == [
    {
        'type': 'too_long',
        'loc': (),
        'msg': 'NamedTuple should have at most 2 items after validation, not 3',
        'input': (1, 2, 3),
        'ctx': {'field_type': 'NamedTuple', 'max_length': 2, 'actual_length': 3},
    }
]
assert errors(PointAdapter, {'x': 1, 'y': 2, 'z': 3}) == [
    {'type': 'extra_forbidden', 'loc': ('z',), 'msg': 'Extra inputs are not permitted', 'input': 3}
]
assert errors(PointAdapter, {'x': 1}) == [
    {'type': 'missing', 'loc': ('y',), 'msg': 'Field required', 'input': {'x': 1}}
]
for args in [5, 'ab', b'ab']:
    assert errors(PointAdapter, args) == [
        {
            'type': 'named_tuple_type',
            'loc': (),
            'msg': 'Input should be a tuple, list, dictionary or an instance of Point',
            'input': args,
            'ctx': {'class_name': 'Point'},
        }
    ]
strict_set_result = PointAdapter.validate_python({1, 2}, strict=True)
assert type(strict_set_result) is Point
assert set(strict_set_result) == {1, 2}
assert errors(PointAdapter, frozenset({1})) == [
    {'type': 'missing', 'loc': (1,), 'msg': 'Field required', 'input': frozenset({1})}
]
assert PointAdapter.validate_python(deque([1, 2])) == Point(1, 2)
try:
    PointAdapter.validate_python((1,))
    assert False, 'expected a ValidationError'
except ValidationError as exc:
    assert exc.title == 'Point'
assert errors(TypeAdapter(Point | int), {'x': 1}) == [
    {'type': 'missing', 'loc': ('Point', 'y'), 'msg': 'Field required', 'input': {'x': 1}},
    {'type': 'int_type', 'loc': ('int',), 'msg': 'Input should be a valid integer', 'input': {'x': 1}},
]
Defaulted = namedtuple('Defaulted', ['a', 'b'], defaults=[2])
assert TypeAdapter(Defaulted).validate_python((1,)) == Defaulted(1, 2)
assert TypeAdapter(Defaulted).validate_python({'a': 1}) == Defaulted(1, 2)
assert TypeAdapter(list[Point]).validate_python([(1, 2), {'x': 3, 'y': 4}]) == [Point(1, 2), Point(3, 4)]
