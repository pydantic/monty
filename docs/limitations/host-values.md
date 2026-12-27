# Values crossing the host boundary

Passing values between Monty and a host is not equivalent to calling another function in CPython.
These restrictions apply to inputs, host-function arguments and results, and a snippet's final result.
See the [Python](../quickstart/python.md#which-values-cross-the-boundary) and
[JavaScript](../quickstart/javascript.md#value-conversion) conversion tables for supported types.

## Copies and identity

Containers cross as copies; mutating a received list or dict does not mutate the sender's object.
Repeated references within one message share one copy, including across arguments or inputs.
Separate feeds and calls make separate copies.
[Host objects and sandbox instance proxies](classes.md#crossing-the-host-boundary-pydantic_monty-pydanticmonty)
have their own identity rules.

## Mutable byte buffers

A sandbox `bytearray` crosses the host boundary as a copy of its contents in the `bytes` representation.
Sending it back creates immutable bytes; mutable identity and type are not preserved across the boundary.

## Lossy outputs

Sandbox values without a host representation become strings rather than raising a conversion error.
Examples include `object()` instances, functions and compiled `re` patterns, which return their repr text.
Iterators return type placeholders, and a host-function proxy returned from the sandbox becomes its name.
Python and JavaScript hosts cannot distinguish these from ordinary sandbox strings with the same text.
Rust hosts can distinguish the corresponding `MontyNode` variants.

Sandbox-defined class objects cross without class attributes.
Passing a [`MontyClassTypeProxy`][pydantic_monty.MontyClassTypeProxy] back after its class has been freed raises
[`MontyRuntimeError`][pydantic_monty.MontyRuntimeError].
JavaScript receives a `Type` marker for the class and rejects it as an input.

Builtin functions and type objects outside the data-type allowlist never resolve to the host's own objects.
Python receives a read-only [`MontyStdTypeProxy`][pydantic_monty.MontyStdTypeProxy] with `kind` and `name`,
JavaScript a `{ __monty_type__, value }` marker.
The Python proxy and both JavaScript markers re-enter the sandbox as the builtin they name.
The allowlist is `type`, `object`, `bool`, `int`, `float`, `complex`, `str`, `bytes`, `list`, `tuple`, `dict`, `set`,
`frozenset`, `range`, `slice`, `NoneType`, `ellipsis`, `NotImplementedType`, the `datetime` classes, `decimal.Decimal`,
`collections.deque`, `re.Pattern`, `re.Match`, `types.GenericAlias`, `types.UnionType`,
`pathlib.PurePosixPath` and the exception classes.
So `open`, `functools.partial` and `type(iter([]))` reach a Python host as proxies, while `int` and `datetime.date`
are the host classes.
A host class outside the allowlist passed *in*, such as `functools.partial` or an `itertools` adaptor, is an
unmodelled class and enters as a host function.

A self-referential container replaces the cycle with a placeholder string such as `[...]`, `{...}`, `(...)` or `...`.
Rust receives a `Cycle` node, which cannot be sent back as an input.
Cyclic host inputs are rejected: Python raises [`MontyRuntimeError`][pydantic_monty.MontyRuntimeError]
wrapping `ValueError('Circular reference detected')`; JavaScript throws `TypeError`.

Exporting sandbox values counts against `max_recursion_depth` (1000 by default, shared with the call stack).
Values below the remaining depth become the string `<deeply nested>` (`Repr` nodes in Rust).
The turn completes and the session remains usable; the wire format itself has no nesting limit.

## Host-function proxies

A host-function proxy dispatches by name against the current feed's `external_lookup`, not to a fixed callable.
Replacing an entry changes the target of every retained proxy for that name.
Replacing it with a non-callable makes calls raise `TypeError`.
A proxy also remembers whether the host function is `async`.
When the pool streams async calls (`stream_async_calls` in Python, `streamAsyncCalls` in JavaScript: off for
subprocess pools, on for remote ones), that decides whether its calls start without waiting; otherwise every call
suspends (see [asyncio.md](asyncio.md#calls-to-async-host-functions-raise-at-the-await)).
A sync and an async host function sharing one name are two distinct proxies (`f is g` is `False`), each keeping its own behaviour.

Non-callable values resolved through `external_lookup` are cached in the sandbox namespace.
Later host-side changes to that entry are not observed by reads of the cached value.
Only undefined names trigger lookup: an entry named `len`, for example, does not override the builtin.
Use `inputs` to bind such a name explicitly.

## `decimal.Decimal`

A `Decimal` crosses as its exact string form, so the value, its exponent (`1.20` stays `1.20`) and NaN payloads
survive; the string always uses `E`, whatever the sandbox context's `capitals` is.
A host `Decimal` subclass arrives in the sandbox, and comes back, as plain `decimal.Decimal`.
A host `Decimal` whose coefficient exceeds 4300 digits is rejected as an invalid input
(see [decimal.md](decimal.md)).
A trapped decimal signal reaching a Python host is the real `decimal` exception class, but its `args` hold the
message string rather than CPython's list of condition classes.

## Type hints

`typing.get_type_hints()` of a host function or host class in the sandbox asks the host for its hints (see [typing.md](typing.md#get_type_hints)).
The host evaluates them only then, never when the function or class crosses, and the sandbox returns them as the host answers.

- **Hints other than builtin types become text.**
    A type outside the allowlist above crosses as its dotted name (`'mymod.User'`), and an alias or union as its repr (`'list[str]'`, `'int | None'`); `None` crosses as `NoneType`.
    The sandbox cannot resolve the text back to an object.
- **`include_extras` is not sent to the host either.**
    The Python binding calls `typing.get_type_hints(obj)`, so `Annotated` metadata on a host function's hints is stripped even under `include_extras=True`; a `ClassType.get_type_hints` override answers as it chooses.
- **`globalns` and `localns` are not sent to the host.**
    A host that stores its annotations as strings (`from __future__ import annotations`) resolves them in its own module, where CPython would use the namespaces given.
- **An error from the host's `typing.get_type_hints` is raised in the sandbox**, as CPython raises it: a `NameError` for an unresolvable forward reference, say.
    Only a hint that cannot be converted (its `repr()` raises, say) is left out rather than failing the call.
- **A host function is looked up by name, as a call to it would be.**
    A function the sandbox could not call (a callable passed in `inputs` rather than `external_lookup`) has no hints.
- **A class wrapped in [`ClassType`][pydantic_monty.ClassType] answers through [`ClassType.get_type_hints`][pydantic_monty.ClassType.get_type_hints]**, called each time the sandbox asks.
    `HostCls.__annotations__` is not set in the sandbox.
    An unwrapped host class enters as a host function: `get_type_hints(HostCls)` returns its hints too.
- **JavaScript hosts send no hints**, so `get_type_hints` of a JavaScript function is `{}`.
- **A Rust host answers the `typing.get_type_hints` OS call itself**; a host that does not handle it gives `{}`.

## Conversion failures

An unsupported host-function or `os` callback result raises a catchable `TypeError` inside the sandbox.
A cyclic result raises a catchable `ValueError` from Python hosts, or `TypeError` from JavaScript hosts.
An uncaught conversion exception ends the feed as a runtime error.
Values supplied through `inputs` or `external_lookup` instead fail host-side;
see [Python error handling](../quickstart/python.md#errors).

Some sandbox results have no CPython equivalent, such as a set containing a dataclass proxy whose hash reads a field
the instance never set (see [classes.md](classes.md)).
A Python host also rejects a value whose dict and set keys share too many CPython hashes, with `ValueError`.
The sandbox hashes `int`s differently, so on 64-bit hosts keys like `k * (2**61 - 1)` are cheap to build there,
but all hash to 0 in CPython, where inserting n of them costs O(n²).
The limit is about a million key comparisons summed over every dict and set in the value (around 1,400 such `int` keys),
each weighted by the key's size, so fewer colliding tuple or long `int` keys reach it.
A key's size counts each value it holds at any depth, including list, dict and dataclass field values, plus one
per 8 bytes of a long `int`, `str`, `bytes`, `Decimal` or path payload.
Instances compared by `id` count as one value.
It also rejects a value whose keys nest one tuple many times, like `a = (a, a)` repeated: counting repeats, the sizes
of all its dict and set keys may total 16 million, or four times the size of the whole value, whichever is larger.
This total leaves out values inside lists, dicts and sets, which hashing never reaches.
A key whose tuples and namedtuples nest more than 200 deep is rejected with `RecursionError`.
CPython's tuple hash recurses on the host's native stack, with no guard before CPython 3.15, and the host may be
converting on a thread with a small one.
Dataclass instances in a key do not count, nor do the tuples inside their fields: a Python host hashes those without
recursion (see [classes.md](classes.md)).
Two keys of one dict or set that share a hash are compared with `==` when the second is inserted, which recurses
through tuples, lists, dicts, sets and compared dataclass fields.
Such a key is rejected with `RecursionError` when it nests those more than 100 deep.
A dataclass with its own `__hash__` can produce one: the host hashes the fields its `__eq__` compares, leaving out
those it cannot hash, so two instances that differ only inside a list field share a hash.
A Python host raises [`MontyRuntimeError`][pydantic_monty.MontyRuntimeError] for such a result, with the original
exception type and the message prefixed `cannot convert the result to a Python value: `.

JavaScript hosts cannot see engine hashes, so they bound time instead: inserting a value's `Map` and `Set` keys may take
250 ms plus 1 µs per key, after which decoding fails with an `Error`.
Keys that share a bucket in the host engine, such as BigInts with equal low 64 bits in V8, reach this limit.
Because the limit is a time limit, a heavily loaded host could, rarely, reject a large value whose keys do not collide.

A Python host receives every namedtuple as an instance of one class, [`MontyNamedTuple`][pydantic_monty.MontyNamedTuple],
rather than of a class per sandbox type, so the sandbox cannot make the host build classes.
Field access, indexing, equality, `repr`, `_fields`, `_asdict()`, `_replace()` and `_make()` behave as on a
`collections.namedtuple` instance, but:

- `type(p)` is `MontyNamedTuple`; the sandbox type name is `p._type_name`, such as `'Point'` for a namedtuple defined
    in sandbox code or `'sys.version_info'`.
- `isinstance` against the sandbox type and class-level API such as `type(p)._make(...)` or `type(p)(...)` do not
    work, and `__match_args__` is not set, so only keyword class patterns match.
- Setting any attribute raises `AttributeError: '<name>' object is immutable`, and `vars(p)` returns the instance's
    `_type_name` and `_fields`.
- `_field_defaults` is always empty.
- Fields starting with `_`, which `rename=True` produces, are kept, though a host namedtuple class cannot have them.
- Each instance carries a `__dict__`, so it costs more memory than a `collections.namedtuple` instance, and field
    access goes through `__getattr__` rather than a C accessor, so it is slower.
- `repr()` of namedtuples nested inside one another raises `RecursionError` when the calling thread has less than
    32 KiB of native stack left, as `==` and `repr()` of dataclass proxies do (see [classes.md](classes.md)).

JavaScript hosts receive sandbox named tuples as `__tuple__`-marked arrays (positional access only, for backward
compatibility). Going the other way, host-to-sandbox inputs accept `StatResult` or a `MontyNamedTupleInput` marker
(`{ __monty_type__: 'NamedTuple', typeName, fieldNames, values }`) to construct a Python named tuple inside the sandbox.
`typeName` and every entry in `fieldNames` must be non-empty strings, `fieldNames` must not contain duplicates, and
`fieldNames` and `values` must have the same length.

## Deeply nested results

The wire imposes no nesting limit, and a list built leaf first exports each level before the next, so a result can
nest lists, tuples, dicts or dataclass instances tens of thousands deep.
A Python host converts such a value without recursion, but what the host then does with it runs in CPython.
On CPython before 3.14, `==`, `repr()` and deallocation of nested containers are bounded by a call count, not by
the native stack of the calling thread.
There, comparing or printing such a result, or dropping the last reference to it, can overflow a thread with a
small stack (2 MiB or less in the cases measured) and end the host process.
CPython 3.14 and later check the remaining stack in `==` and `repr()` and raise `RecursionError`.
A conversion that fails releases what it built one object at a time, so the failure itself does not recurse.
Hosts that run untrusted code on CPython 3.13 or earlier should convert and use results on threads with a
default-sized stack.

## Message size

A value and its message envelope must fit within 256 MiB.
An oversized input, result or host-function payload fails the call without killing the worker.
If arguments make a suspension announcement too large, the feed ends with a host-visible `RuntimeError`
that sandboxed code cannot catch.
[Session dumps](../snapshots.md#storing-and-restoring) have the same size cap.

On protobuf transports, the receiver also limits cumulative decoded allocation requests to 1 GiB per frame.
A message can exceed this budget even if its final decoded values occupy less than 1 GiB.
A client receiving such a frame discards the worker with a protocol error.
The browser component separately limits its WIT value arenas to an estimated 1 GiB.
Protocol validation and accounting are described in the
[`monty-proto` README](https://github.com/pydantic/monty/blob/main/crates/monty-proto/README.md#workers-are-untrusted).
