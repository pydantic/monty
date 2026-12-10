# `contextlib`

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
    A `ContextDecorator` applied to a coroutine or generator function wraps the call that creates the coroutine or
    generator, not its execution.
- `ExitStack` looks up `__enter__` and `__exit__` on the type and passes the instance explicitly.
    Unlike CPython, it does not support these methods as static methods or class methods.
- `ExitStack.enter_context()` and `ExitStack.push()` cannot discover the exit methods of native types,
    such as files and in-memory streams.
    To close a file or stream when the stack exits, use `stack.enter_context(closing(file))` instead.
- `ExitStack` passes `None` for the traceback argument of exit callbacks.
    It does not reconstruct the exception context chain when a callback raises.
- `suppress` can suppress individual exceptions, but Monty has no exception groups to split.
- `chdir` changes the [sandbox's virtual working directory](os.md), not the host process's directory.
