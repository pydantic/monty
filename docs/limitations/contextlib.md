# `contextlib`

Monty includes `contextmanager`, `closing`, `nullcontext`, `suppress`, `chdir`, `ExitStack`, `ContextDecorator`,
`AbstractContextManager`, `AbstractAsyncContextManager` and `aclosing`.

## Missing APIs

- `asynccontextmanager` is absent because Monty does not support [async generators](generators.md).
- `AsyncContextDecorator` and `AsyncExitStack` are absent.
    `aclosing` and `nullcontext` have awaitable `__aenter__` and `__aexit__` methods, but
    [async `with`](with.md#not-supported) is not supported.
- `redirect_stdout` and `redirect_stderr` are absent.
    The sandbox's [`sys.stdout` and `sys.stderr`](sys.md) are read-only markers, not replaceable streams.

## Behavioural differences

- `AbstractContextManager` and `AbstractAsyncContextManager` are ordinary classes: they can be instantiated,
    have no ABC registration or structural subclass checks, and cannot be subscripted at runtime.
- `contextmanager` and `ContextDecorator` do not copy the decorated function's metadata or set `__wrapped__`.
- `ExitStack.enter_context()` and `ExitStack.push()` cannot discover the exit methods of native types,
    such as files and in-memory streams.
    To close a file or stream when the stack exits, use `stack.enter_context(closing(file))` instead.
- `ExitStack` passes `None` for the traceback argument of exit callbacks and does not reconstruct the exception
    context chain when a callback raises or suppresses an exception.
- `suppress` can suppress individual exceptions, but Monty has no exception groups to split.
- `chdir` changes the [sandbox's virtual working directory](os.md), not the host process's directory.
