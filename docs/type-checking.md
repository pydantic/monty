---
description: "Type check Python code before it runs in the Monty sandbox with the bundled ty type checker, and declare the functions and values your host provides."
---

# Type Checking

Monty supports modern Python type hints and bundles [ty](https://docs.astral.sh/ty/), Astral's type checker, in the same
binary.
There is nothing extra to install or configure.

Type checking is optional and off by default.
Turn it on per session:

=== "Python"

    ```python
    from pydantic_monty import Monty, MontyTypingError

    with Monty() as pool:
        with pool.checkout(type_check=True) as session:
            try:
                session.feed_run("x: int = 'not an int'")
            except MontyTypingError as exc:
                print('invalid-assignment' in exc.display())
                #> True
    ```

=== "TypeScript"

    ```ts
    import { Monty, MontyTypingError } from '@pydantic/monty'

    await using pool = await Monty.create()
    await using session = await pool.checkout({ typeCheck: true })
    try {
      await session.feedRun("x: int = 'not an int'")
    } catch (err) {
      if (!(err instanceof MontyTypingError)) throw err
      console.log(err.display().includes('invalid-assignment')) // true
    }
    ```

The snippet does not run, and the session survives — fix the code and feed again.

## Why it matters more here than usual

The Monty sandbox runs a [deliberately small subset](limitations/index.md) of Python.
For example, `import subprocess` works in CPython but not in Monty.

Monty checks against [`monty-typeshed`](https://crates.io/crates/monty-typeshed), a subset of typeshed patched to describe
Monty's runtime surface.
The checker uses `sys.platform == 'monty'` regardless of the host OS.
Code reaching for something Monty does not implement can fail the check up front, instead of failing at runtime.
Some stubs still describe more than the runtime implements; see the `os.path` examples in [limitations/os.md](limitations/os.md).

For an LLM writing code, that turns a whole class of runtime failures into a diagnostic you can hand straight back to
the model as a retry prompt.

## Declaring what the host provides

Sandboxed code calls [host functions](host-functions.md) that are not defined anywhere in the snippet, so a type checker
has never heard of them.
`type_check_stubs` is where you declare them:

=== "Python"

    ```python
    from pydantic_monty import Monty

    stubs = """
    def get_temperature(city: str) -> float: ...
    """


    def get_temperature(city: str) -> float:
        return 21.5


    with Monty() as pool:
        with pool.checkout(type_check=True, type_check_stubs=stubs) as session:
            result = session.feed_run(
                "get_temperature('London') * 2",
                external_lookup={'get_temperature': get_temperature},
            )
            print(result)
            #> 43.0
    ```

=== "TypeScript"

    ```ts
    import { Monty } from '@pydantic/monty'

    const stubs = `
    def get_temperature(city: str) -> float: ...
    `

    function getTemperature(city: string): number {
      return 21.5
    }

    await using pool = await Monty.create()
    await using session = await pool.checkout({ typeCheck: true, typeCheckStubs: stubs })
    const result = await session.feedRun("get_temperature('London') * 2", {
      externalLookup: { get_temperature: getTemperature },
    })
    console.log(result) // 43
    ```

The stubs are written alongside the source with a wildcard import injected, and diagnostic line numbers are adjusted
back to the original snippet — so an error points at the line the model wrote, not at an offset.

Stubs are scoped to the checkout.
A later session does not see them.

Global stubs declare names at the top level of the snippet.
For imported host modules, supply `.pyi` source in the `stubs` of each `external_modules` entry of the `checkout()`
(`externalModules` in JavaScript).
The worker requests it on the first type-checked import, running the entry's factory if needed.
The checker writes `<module>.pyi` beside the snippet so imports resolve against its declarations.
Replies must fit the [import-stub storage budget](resource-limits.md#import-stubs).
Module stubs are not star-imported.
A host module with neither `stubs` nor a typeshed entry fails a type-checked import as unresolved:

=== "Python"

    ```python
    from pydantic_monty import ExternalModule, Monty, MontyTypingError


    def add(a: int, b: int) -> int:
        return a + b


    tools = ExternalModule({'add': add}, stubs='def add(a: int, b: int) -> int: ...\n')
    modules = {'tools': tools}

    with Monty() as pool:
        with pool.checkout(type_check=True, external_modules=modules) as session:
            try:
                session.feed_run("from tools import add\nadd('x', 2)")
            except MontyTypingError as exc:
                print('invalid-argument-type' in exc.display())
                #> True
            print(session.feed_run('from tools import add\nadd(1, 2)'))
            #> 3
    ```

=== "TypeScript"

    ```ts
    import { ExternalModule, Monty, MontyTypingError } from '@pydantic/monty'

    const tools = new ExternalModule(
      { add: (a: number, b: number) => a + b },
      { stubs: 'def add(a: int, b: int) -> int: ...\n' },
    )

    await using pool = await Monty.create()
    await using session = await pool.checkout({ typeCheck: true, externalModules: { tools } })
    try {
      await session.feedRun("from tools import add\nadd('x', 2)")
    } catch (err) {
      if (!(err instanceof MontyTypingError)) throw err
      console.log(err.display().includes('invalid-argument-type')) // true
    }
    console.log(await session.feedRun('from tools import add\nadd(1, 2)')) // 3
    ```

The session requests each module's stub once and retains the answer in its dumps.
Later feeds use that first answer even if they supply a different stub or none.
A submodule's `stubs` is laid out as a package beside its parent's (`pkg/__init__.pyi`, `pkg/sub.pyi`), so
`import pkg.sub` and `from pkg import sub` resolve; a parent with no `stubs` of its own becomes an empty package.
A module name that is not an identifier, or that the sandbox provides itself (`json`, `math`, and `gc` in a test
build), raises `ValueError` (throws in JavaScript), since an import of it never reaches the host.
Hosts can supply modules such as `abc` and `enum` that the checker resolves but the runtime does not.
The checker retains its own stubs and never requests host stubs for vendored typeshed modules, including `__future__`
and `__main__`, or for `ty_extensions`.
In a session with the [import prelude](limitations/modules.md#import-prelude) the checker treats the prelude's modules
as imported by an earlier snippet.
A module whose name the top level of the session's stubs declares is left out of the prelude, at runtime too, so the
stubs' declaration is the one that holds.
See [modules](limitations/modules.md#modules-the-type-checker-resolves-but-the-runtime-does-not).
The runtime side of a host module is the entry's `module`; see
[importing host modules](host-functions.md#importing-host-modules).

Passing the same declarations to the model in its prompt, and to `type_check_stubs` here, is the pattern the
[`examples/`](https://github.com/pydantic/monty/tree/main/examples) directory uses: the model sees the tool signatures,
the checker enforces them.

## Imports from mounted files

A type-checked feed with a mount resolves static imports through the [normal import search](filesystem.md#importing-modules).
In each search directory, the checker looks for a package before a module, preferring `.pyi` to `.py` for each.
A stub-only module can resolve for type checking but still fail to import at runtime: Monty never runs a `.pyi` file.
The checker does not report diagnostics for the bodies of imported modules, and host modules take precedence even without stubs.

If the checker uses `.py` source, a different path or source at the first runtime load ends the feed with a `RuntimeError`.
To retry, submit a new feed containing the import with the mount attached so the checker can read the current file.
Later checks reuse loaded source, mounted stubs, and sources read only for type checking, including after restoring a snapshot.
See [the file-module limitations](limitations/modules.md#modules-from-files) for imports that depend on runtime state.

## Sessions accumulate

Each successfully executed snippet is appended to the context used to check subsequent snippets, so a REPL session type
checks as one growing program:

=== "Python"

    ```python
    from pydantic_monty import Monty, MontyTypingError

    with Monty() as pool:
        with pool.checkout(type_check=True) as session:
            session.feed_run('def double(n: int) -> int:\n    return n * 2')
            try:
                session.feed_run("double('three')")
            except MontyTypingError as exc:
                print('invalid-argument-type' in exc.display())
                #> True
    ```

=== "TypeScript"

    ```ts
    import { Monty, MontyTypingError } from '@pydantic/monty'

    await using pool = await Monty.create()
    await using session = await pool.checkout({ typeCheck: true })
    await session.feedRun('def double(n: int) -> int:\n    return n * 2')
    try {
      await session.feedRun("double('three')")
    } catch (err) {
      if (!(err instanceof MontyTypingError)) throw err
      console.log(err.display().includes('invalid-argument-type')) // true
    }
    ```

A snippet that fails the check never runs, so it never enters the accumulated context.
Committed module-level imports are retained for later checks, including imports inside module-level `if` and `try`
blocks.
They precede committed definitions, so later rebindings override them; deleting an imported name leaves it bound in the
checker.
Conditional imports are retained even if their branch never ran, so a later use can pass checking but raise `NameError`.
Retained imports lose their comments, including `# type: ignore`.
The checker suppresses their diagnostics because the earlier feed accepted them; unresolved names retain an unknown
type.

Set `skip_type_check=True` on an individual `feed_run` or `feed_start` (`skipTypeCheck` in JavaScript) to bypass
checking for that feed only.

## Reading the diagnostics

[`MontyTypingError.display()`][pydantic_monty.MontyTypingError.display] returns ty's rendered output — source context, underlines and rule names, one diagnostic
per block:

```text
error[unsupported-operator]: Unsupported `+` operation
 --> main.py:1:1
  |
1 | "hello" + 1
  | -------^^^-
  | |         |
  | |         Has type `Literal[1]`
  | Has type `Literal["hello"]`
  |
```

`main.py` is the `script_name` from `checkout()`; set it to something meaningful if you show diagnostics to a model or a
user.
Checking runs inside the worker, so the diagnostics arrive as pre-rendered text.
`type_check_format` on `checkout()` selects a different rendering — `'concise'`, `'json'`, `'github'` and the other ty
diagnostic formats — and `type_check_color` (`typeCheckColor` in JavaScript) colours it with ANSI escapes; on the CLI
the flag is `--type-check-format`.

## Elsewhere

- **JavaScript**: `pool.checkout({ typeCheck: true, typeCheckStubs: '...' })`, raising [`MontyTypingError`][pydantic_monty.MontyTypingError] with the same
    `.display()`.
- **Rust**: [`ReplConfig`](api/rust/monty-pool.md#replconfig) on `monty-pool`, or the [`monty-type-checking`](https://crates.io/crates/monty-type-checking)
    crate directly.
    [`PoolConfig::prewarm_type_checker`](api/rust/monty-pool.md#poolconfig) has subprocess workers resolve the builtins
    between checkouts, which cuts most of a session's first check, at about 6 MiB per worker.
- **CLI**: `monty --type-check file.py`.
    See [command line](cli.md).

## Caveats

- **Type checking is static only.** The `typing` module inside the sandbox provides markers, not runtime enforcement —
    no annotation is ever checked at runtime; annotations evaluate lazily, as in CPython 3.14.
    See [`limitations/typing.md`](limitations/typing.md).
- **Code compiled at runtime is not checked.** `eval()` and `exec()` compile their source strings inside the sandbox,
    where no checker runs.
    See [`limitations/eval_exec.md`](limitations/eval_exec.md).
- **Passing the type check does not mean the code runs.**
    Modules the stubs need, such as `abc` and `collections.abc`, resolve during checking, then raise
    `ModuleNotFoundError` at runtime.
    Other stub dependencies are omitted, so types imported from them can resolve to `Unknown`.
    See [`limitations/modules.md`](limitations/modules.md).
