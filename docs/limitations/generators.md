# Generators

Generator functions, expressions and lambdas run lazily. Use `next(g)`, `g.__next__()` or
`g.send(value)` to advance a generator. A returned value becomes `StopIteration.value`.

## Cleanup and suspension

- `g.throw(exception)` accepts a single exception instance or built-in exception class.
- `g.close()` injects `GeneratorExit`. Dropping the last reference releases storage without
    running pending `finally` blocks or context exits. Close generators explicitly when cleanup matters.
- An active generator can suspend on a host call and resume from a dump. This includes the
    [suspendable consumers](language.md#generator-functions). Native consumers such as
    `list.extend` drive iteration synchronously.
- Frame and delegation inspection attributes such as `gi_frame` and `gi_yieldfrom` are unavailable.

## Async generators

Use an async generator body with [`contextlib.asynccontextmanager`](contextlib.md).
General async iteration and async generator expressions are unavailable. Python rejects
`yield from` inside an async function.
