import typing
from typing import Annotated, ClassVar, Final, Literal, Optional, get_args, get_origin

# === builtin generic aliases ===
assert get_origin(list[int]) is list
assert get_args(list[int]) == (int,)
assert get_origin(dict[str, int]) is dict
assert get_args(dict[str, int]) == (str, int)
assert get_origin(type[int]) is type
assert get_args(tuple[int, ...]) == (int, ...)
assert get_args(tuple[()]) == ()

# === typing aliases of builtins report the builtin ===
assert get_origin(typing.List[int]) is list
assert get_origin(typing.Dict[str, int]) is dict
assert get_origin(typing.Type[int]) is type
assert get_args(typing.List[int]) == (int,)
assert get_origin(typing.List) is list
assert get_origin(typing.Tuple) is tuple
assert get_origin(typing.FrozenSet) is frozenset
assert get_args(typing.List) == ()

# === special forms report themselves ===
assert get_origin(ClassVar[int]) is ClassVar
assert get_args(ClassVar[int]) == (int,)
assert get_origin(Final[int]) is Final
assert get_origin(Literal[1, 2]) is Literal
assert get_args(Literal[1, 2]) == (1, 2)
assert get_origin(typing.Generic) is typing.Generic

# bare forms with no origin
for form in [ClassVar, Final, Literal, Annotated, Optional, typing.Any, typing.Union]:
    assert get_origin(form) is None
    assert get_args(form) == ()

# === Annotated reports Annotated, with the metadata flattened into the args ===
assert get_origin(Annotated[int, 'm']) is Annotated
assert get_args(Annotated[int, 'm']) == (int, 'm')
assert get_args(Annotated[Annotated[int, 1], 2]) == (int, 1, 2)

# === unions ===
assert get_origin(int | None) is typing.Union
assert get_args(int | None) == (int, type(None))
assert get_origin(Optional[list[int]]) is typing.Union
assert get_args(Optional[list[int]]) == (list[int], type(None))

# === Callable groups its parameters into a list, except `...` ===
assert get_args(typing.Callable[[int, str], None]) == ([int, str], type(None))
assert get_args(typing.Callable[[], int]) == ([], int)
assert get_args(typing.Callable[..., int]) == (..., int)
assert get_args(typing.Callable) == ()
assert get_args(typing.Sequence[int]) == (int,)
assert get_args(typing.Generator[int, None, None]) == (int, type(None), type(None))

# === anything else has no origin and no args ===
for value in [int, str, None, 1, 'int', object()]:
    assert get_origin(value) is None
    assert get_args(value) == ()

# === `tp` binds like a pure-Python parameter ===
assert get_origin(tp=list[int]) is list
assert get_args(tp=list[int]) == (int,)
try:
    get_origin()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "get_origin() missing 1 required positional argument: 'tp'"
try:
    get_args(1, 2)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'get_args() takes 1 positional argument but 2 were given'
