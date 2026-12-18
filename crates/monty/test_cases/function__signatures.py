# === Basic functions ===
def simple(a, b, c):
    return a + b + c


assert simple(1, 2, 3) == 6
assert simple(10, 20, 30) == 60


# === Positional-only parameters ===
def pos_only(a, b, /, c):
    return a + b + c


assert pos_only(1, 2, 3) == 6
assert pos_only(5, 5, 5) == 15
assert pos_only(5, 5, c=5) == 15


# === All positional-only ===
def all_pos_only(a, b, c, /):
    return a + b + c


assert all_pos_only(1, 2, 3) == 6

try:
    all_pos_only(**{'unknown': [], 'c': {}, 'b': []})
    assert False, 'expected TypeError for positional-only arguments passed by keyword'
except TypeError as exc:
    assert str(exc) == "all_pos_only() got some positional-only arguments passed as keyword arguments: 'b, c'"

try:
    pos_only(1, 2, 3, c=[], a={})
    assert False, 'expected TypeError for the duplicate argument'
except TypeError as exc:
    assert str(exc) == "pos_only() got multiple values for argument 'c'"


def pos_only_and_kwargs(positional_parameter, /, **kwargs):
    return positional_parameter, kwargs


name = ''.join(['positional_', 'parameter'])
assert pos_only_and_kwargs(1, **{name: 2}) == (1, {'positional_parameter': 2})
_, forwarded_kwargs = pos_only_and_kwargs(1, **{name: 2})
assert next(iter(forwarded_kwargs)) is name
try:
    pos_only_and_kwargs(**{name: 2})
    assert False, 'expected TypeError for the missing positional argument'
except TypeError as exc:
    assert str(exc) == "pos_only_and_kwargs() missing 1 required positional argument: 'positional_parameter'"


# === Multiple parameter groups ===
def multi_group(a, /, b, c):
    return f'a={a} b={b} c={c}'


assert multi_group(1, 2, 3) == 'a=1 b=2 c=3'
assert multi_group(1, b=2, c=3) == 'a=1 b=2 c=3'
assert multi_group(1, c=3, b=2) == 'a=1 b=2 c=3'


# === Call-site *args unpacking ===
def collect_all(*values):
    return values


source_tuple = (1, 2, 3)
assert collect_all(*source_tuple) == (1, 2, 3)

source_list = [4, 5]
assert collect_all(0, *source_list) == (0, 4, 5)
