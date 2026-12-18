# /// monty
# xfail = ['cpython']
# ///
# Monty imports a sandbox module for an unbound name in a listed `module.attr`,
# where CPython raises NameError (see limitations/modules.md).

# === Module level ===
assert json.loads('[1, 2]') == [1, 2]
assert json.dumps({'a': 1}, sort_keys=True) == '{"a": 1}'
assert math.sqrt(16) == 4.0
assert math.pi > 3
assert re.sub('a', 'b', 'aa') == 'bb'
assert collections.Counter('aab').most_common(1) == [('a', 2)]
assert list(itertools.chain([1], [2])) == [1, 2]
assert datetime.timedelta(days=1).days == 1
assert copy.deepcopy([[1]]) == [[1]]
args = ([3, 1, 2],)
assert heapq.nsmallest(2, *args) == [1, 2]
assert isinstance(io.StringIO(), io.StringIO)

# === Every listed pair ===
# Each attribute exists, so a typo in the list fails here. `os.environ` is left out: reading it asks the host.
listed = [
    json.loads,
    json.dumps,
    json.load,
    json.dump,
    json.JSONDecodeError,
    re.match,
    re.search,
    re.fullmatch,
    re.findall,
    re.finditer,
    re.sub,
    re.split,
    re.compile,
    re.escape,
    re.IGNORECASE,
    re.MULTILINE,
    re.DOTALL,
    math.sqrt,
    math.floor,
    math.ceil,
    math.pi,
    math.e,
    math.inf,
    math.nan,
    math.isclose,
    math.log,
    math.log2,
    math.log10,
    math.exp,
    math.sin,
    math.cos,
    math.tan,
    math.atan2,
    math.hypot,
    math.gcd,
    math.lcm,
    math.factorial,
    math.comb,
    math.perm,
    math.prod,
    math.fsum,
    math.isqrt,
    math.isnan,
    math.isinf,
    math.dist,
    math.radians,
    math.degrees,
    math.trunc,
    random.random,
    random.randint,
    random.randrange,
    random.choice,
    random.choices,
    random.shuffle,
    random.sample,
    random.uniform,
    random.gauss,
    random.seed,
    itertools.chain,
    itertools.groupby,
    itertools.product,
    itertools.permutations,
    itertools.combinations,
    itertools.combinations_with_replacement,
    itertools.islice,
    itertools.accumulate,
    itertools.count,
    itertools.cycle,
    itertools.repeat,
    itertools.zip_longest,
    itertools.starmap,
    itertools.takewhile,
    itertools.dropwhile,
    itertools.pairwise,
    itertools.batched,
    itertools.tee,
    itertools.compress,
    itertools.filterfalse,
    functools.reduce,
    functools.partial,
    functools.lru_cache,
    functools.cache,
    collections.Counter,
    collections.defaultdict,
    collections.deque,
    collections.namedtuple,
    copy.deepcopy,
    copy.copy,
    statistics.mean,
    statistics.fmean,
    statistics.median,
    statistics.median_low,
    statistics.median_high,
    statistics.mode,
    statistics.multimode,
    statistics.stdev,
    statistics.pstdev,
    statistics.variance,
    statistics.quantiles,
    heapq.heappush,
    heapq.heappop,
    heapq.heapify,
    heapq.heappushpop,
    heapq.nlargest,
    heapq.nsmallest,
    heapq.merge,
    bisect.bisect,
    bisect.bisect_left,
    bisect.bisect_right,
    bisect.insort,
    base64.b64encode,
    base64.b64decode,
    base64.urlsafe_b64encode,
    base64.urlsafe_b64decode,
    base64.b32encode,
    base64.b16encode,
    hashlib.sha256,
    hashlib.sha1,
    hashlib.sha512,
    hashlib.md5,
    hashlib.new,
    textwrap.dedent,
    textwrap.wrap,
    textwrap.fill,
    textwrap.indent,
    textwrap.shorten,
    os.path,
    os.getenv,
    os.listdir,
    os.makedirs,
    os.getcwd,
    os.walk,
    os.sep,
    time.time,
    time.time_ns,
    time.sleep,
    time.perf_counter,
    time.monotonic,
    time.strftime,
    datetime.datetime,
    datetime.date,
    datetime.timedelta,
    datetime.timezone,
    datetime.time,
    decimal.Decimal,
    decimal.ROUND_HALF_UP,
    decimal.getcontext,
    csv.reader,
    csv.writer,
    csv.DictReader,
    csv.DictWriter,
    io.StringIO,
    io.BytesIO,
    dataclasses.dataclass,
    dataclasses.field,
    typing.Any,
    typing.Optional,
    typing.List,
    typing.Dict,
    typing.Union,
    typing.Callable,
    typing.Literal,
    typing.cast,
    typing.TYPE_CHECKING,
    asyncio.gather,
    asyncio.sleep,
    asyncio.create_task,
    asyncio.run,
]
assert len(listed) == 168

# === Exceptions from an implicitly imported module ===
try:
    json.loads('[')
    assert False, 'expected JSONDecodeError'
except json.JSONDecodeError as exc:
    assert isinstance(exc, ValueError)


# === Function, nested function, lambda and comprehension scopes ===
def outer(x):
    def inner():
        return statistics.mean([x, x + 2])

    return inner()


assert outer(1) == 2
assert (lambda: functools.reduce(lambda a, b: a + b, [1, 2, 3]))() == 6
assert [textwrap.dedent('  x') for _ in range(2)] == ['x', 'x']


# === Class body ===
class Config:
    pattern = re.compile('a+')


assert Config.pattern.match('aa').group() == 'aa'

# === eval and exec ===
assert eval('base64.b64encode(b"hi")') == b'aGk='
ns = {}
exec('value = bisect.bisect_left([1, 3], 2)', ns)
assert ns['value'] == 1
# a function defined under a globals dict resolves its globals through that dict
ns = {}
exec('def dumps(v):\n    return json.dumps(v)', ns)
assert ns['dumps']([1]) == '[1]'

# === Repeated accesses in a loop ===
total = 0.0
for i in range(100):
    total += math.sqrt(i) + math.floor(math.pi)
assert total > 0

# === The name is not bound ===
assert json.dumps(1) == '1'
try:
    json.JSONEncoder
    assert False, 'expected NameError'
except NameError as exc:
    assert str(exc) == "name 'json' is not defined. Did you forget to import 'json'?"

# === Unlisted attributes still raise NameError ===
# `datetime.now()` means `from datetime import datetime`, so it is not listed.
try:
    datetime.now()
    assert False, 'expected NameError'
except NameError as exc:
    assert str(exc) == "name 'datetime' is not defined"
# the qualified form goes through the listed `datetime.datetime`
assert datetime.datetime.strptime('2020', '%Y').year == 2020

# === A bound name is used as is ===
random = 'not a module'
try:
    random.choice([1])
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'str' object has no attribute 'choice'"
del random
assert random.choice([7]) == 7
# a deleted import is unbound again
import json

del json
assert json.loads('2') == 2


# === A local name is never imported ===
def uses_local():
    value = os.sep
    os = None
    return value


try:
    uses_local()
    assert False, 'expected UnboundLocalError'
except UnboundLocalError as exc:
    assert str(exc) == "cannot access local variable 'os' where it is not associated with a value"


# === Annotations import only in the VALUE format ===
import annotationlib


def annotated(x: decimal.Decimal) -> json.JSONDecodeError: ...


class Annotated:
    field: decimal.Decimal


annotations = annotationlib.get_annotations(annotated, format=annotationlib.Format.STRING)
assert annotations == {'x': 'decimal.Decimal', 'return': 'json.JSONDecodeError'}
annotations = annotationlib.get_annotations(annotated, format=annotationlib.Format.FORWARDREF)
assert type(annotations['x']) is annotationlib.ForwardRef
assert annotations['x'].__forward_arg__ == 'decimal.Decimal'
assert annotated.__annotations__ == {'x': decimal.Decimal, 'return': json.JSONDecodeError}
assert Annotated.__annotations__ == {'field': decimal.Decimal}
