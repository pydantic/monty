# Generators

Generator functions and expressions, `yield`, `yield from`, `send()` and `StopIteration.value` are supported.
See [comprehensions.md](comprehensions.md) for restrictions on generator expression targets and clauses.

## Cleanup and suspension

- `g.throw(exception)` accepts a single exception instance or built-in exception class.
    The legacy multiple-argument form is unavailable.
- `g.close()` injects `GeneratorExit`.
    Dropping the last reference releases storage without running pending `finally` blocks or context exits.
    Close generators explicitly when cleanup matters.
- Frame and delegation inspection attributes such as `gi_frame` and `gi_yieldfrom` are unavailable.

A generator can suspend on a host call and resume from a dump.
Whether it can suspend during iteration depends on the [consumer](iter.md#suspension).
Generator expressions acquire their outermost iterator immediately and evaluate the remaining expressions lazily.

## Async generators

Use an async generator body with [`contextlib.asynccontextmanager`](contextlib.md).
General async iteration, async generator methods and async generator expressions are unavailable.
`yield from` inside `async def` raises `SyntaxError`.
