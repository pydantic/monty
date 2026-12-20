# JavaScript sandbox

The `monty-js` worker runs JavaScript on Monty's own engine (`monty-ecma`), behind the same protocol as the Python worker.
Its reference is the current Node release, which CI runs, executing the same code as an ES module; this page records where the engine behaves differently.
The engine is at an early stage, so most entries are features that are not implemented at all.

## Execution model

- Every feed is parsed as a strict-mode ES module: sloppy-mode-only syntax (`with`, legacy octal literals, duplicate
    parameter names, `delete identifier`) is a `SyntaxError`, `this` at the top level is `undefined`, and a function
    called without a receiver sees `this === undefined`.
- Top-level `var` and function declarations become `globalThis` properties, and top-level `let`, `const` and `class`
    bindings persist across feeds in a session-wide scope; a later feed may redeclare one, which replaces the binding
    instead of raising the `SyntaxError` a module would.
- A feed's inputs are bound as `let` bindings in that scope, not as `globalThis` properties, so later feeds see them
    and the snippet may assign to them.
- `eval` runs its source at global scope even when called directly, so the code never sees the caller's local
    variables: a name that is not global is a `ReferenceError`, and a local that shadows a global reads the global.
    Its `var` and function declarations become globals and its `let`, `const` and `class` stay local, as for an indirect
    `eval`. The result is the value of the last top-level expression statement only, so `eval('if (x) { 1 }')` is
    `undefined`.
- `eval`'d code and functions built by `Function`, `AsyncFunction` or `GeneratorFunction` are still strict, except
    that their ordinary functions take a nullish `this` as `globalThis` (so `Function('return this')()` finds the
    global object) unless the source contains `"use strict"`.
- The completion value of the last top-level expression statement is the feed's result, as a REPL would report it.
- Syntax errors carry oxc's wording (`Unexpected token`) rather than V8's, and the `SyntaxError` names the whole
    feed.
- A feed whose estimated nesting (brackets, prefix and binary operator chains, arrows, conditionals, template holes,
    member chains) exceeds 500 levels is rejected with `SyntaxError: Source is too deeply nested` before parsing,
    since the parser and compiler recurse on the native stack. `JsRepl::check_source` applies the same test for hosts.
    The estimate is lexical, so some deep sources pass it (very long `else if` chains, long runs of unary operators,
    nesting inside what looks like a regex literal) and overflow the worker's stack: the worker ends and the pool
    replaces it.
- Compiler limits, each a `SyntaxError` with no source position: a loop or `if` body over 32 KiB of bytecode (about
    2,500 simple statements, `jump offset out of range`), more than 255 arguments in one call or children in one JSX
    element (`too many arguments (at most 255)`), more than 253 substitutions in a tagged template, and more than
    65,536 constants or variables in one function.
- Strings used as property keys at run time (`o['k' + i]`, `JSON.parse` of an object, a host `dict`'s keys) are
    interned for the rest of the session and never freed; they count against `max_memory`.
- Builtins that walk a structure recursively stop with `RangeError: Maximum call stack size exceeded` instead of
    overflowing: `JSON.stringify` and `JSON.parse` beyond 512 levels, and chains of builtins calling each other
    (`String` of arrays nested 200 deep, a `toString` that stringifies its own object); a value nested more than 1000
    levels cannot be sent to the host (`RangeError: value is nested too deeply to send to the host`), and a host
    value nested more than 1000 levels is refused the same way (`RangeError: value from the host is nested too deeply`).
    `Array.prototype.flat` walks any depth.
    Some paths still recurse without a limit and overflow the worker's stack, ending the worker: calling a chain of
    tens of thousands of `bind` results, a `JSON.parse` reviver that grafts a deeply nested value into the result,
    and a `toJSON` or replacer that calls `JSON.stringify` (or `renderToString`) on deep values from inside one.
- The memory and time limits end the feed with `MemoryError` or `TimeoutError`, the Python names, and the snippet
    cannot catch them; only the recursion limit is a catchable `RangeError: Maximum call stack size exceeded`.
- An uncaught throw ends the feed with the thrown error's nearest builtin class (`Error`, `TypeError`, `RangeError`,
    `ReferenceError`, `SyntaxError`, `EvalError`, `URIError`, `AggregateError`) and its `message`; a thrown non-error
    value is reported as `Error` with the message `Uncaught <value>`.
    An error whose `name` is not its class's (`class MyError extends Error { name = 'MyError' }`) reports that name
    at the start of the message: `Error: MyError: boom`.
- A synchronous uncaught throw ends the feed at once; Node first runs the microtasks already queued.
- Stack traces (`Error.prototype.stack`) use V8's `    at name (file:line:column)` shape with the feed's script name
    (or the module's path) as the file, and show at most ten frames.

## Modules

A feed or module can `import` and `export`, and `import()` loads a module dynamically.
The engine reads each module once per session with an OS `ReadText` call, which the pool answers from the feed's
mounts, so modules live under a [mount](../filesystem.md); there is no other module source.

- Specifiers resolve against the importing module's path; a feed resolves against its script name's directory, `/`
    for a bare name like `main.js`. Bare specifiers (packages, `node:` modules) fail with `Cannot find package`, and
    `require` and `import.meta` do not exist.
- Where Node requires the exact file name, the engine falls back as TypeScript's bundler resolution does: a `.js`,
    `.jsx`, `.mjs` or `.cjs` specifier also tries the `.ts`, `.tsx`, `.mts` or `.cts` file it stands for, and a
    specifier with no extension tries `.ts`, `.tsx`, `.js`, `.jsx`, `.mts` and `.mjs`, then the directory's
    `index` file. Each candidate tried is one host round trip.
- A module's dialect follows its extension, as a feed's does.
- An import of a name the module does not export fails once that module has run, where Node fails before any module
    of the graph runs.
- A module whose body throws stays loaded: importing it again gives its partly initialised namespace instead of the
    error.
- Top-level `await` works in feeds but not in an imported module (`SyntaxError`).
- `import()` of a module that is still evaluating (an import cycle) resolves at once with its partial namespace.
- Import attributes (`with { type: 'json' }`) are ignored, and JSON or other non-JavaScript modules cannot be loaded.
- A feed's import bindings are session-wide like its `const`s, so a later feed sees them and may redeclare them.
- The `monty-js` command-line runner has no mounts, so an import there fails as not found.

## Language features not implemented

Each of these is a `SyntaxError` at compile time naming the feature (`decorators is not supported`):

- `accessor` properties, decorators
- `super()` inside an arrow function in a derived constructor
- A computed key before a rest element in an object pattern (`const { [k]: a, ...rest } = o`)
- `for await` and async generators (`async function*`)
- `BigInt` literals; the `BigInt` global exists so feature checks work, but calling it throws a `TypeError`
- `using` declarations

Generators (`function*`, `yield`, `yield*`, generator methods) and async functions (`async function`, async
arrows and methods, `await`, top-level `await`) work as in Node, with these differences:

- The `GeneratorFunction` and `AsyncFunction` constructors exist as `prototype.constructor` so identity checks work,
    but calling them throws an `EvalError` like `Function()`.
- `setTimeout`, `setInterval` and `setImmediate` run on a virtual clock: timers fire in due order once the microtask
    queue is empty, without waiting, and the feed ends when both queues are empty. They return a numeric id rather
    than Node's `Timeout`/`Immediate` object, and `clearTimeout` accepts only that id.
- A promise rejection that still has no handler when the feed's queues drain fails the feed with the rejection
    reason as the uncaught error (Node prints it and exits with code 1); a rejection handled later in the same feed is
    not reported, so there is no `unhandledrejection` event.
- `Promise[Symbol.species]` is defined but not consulted: `then`, the combinators and `finally` always build plain
    promises, so a `class MyPromise extends Promise` gets plain `Promise` results from them.
- A `Promise.all`/`allSettled`/`any` element function that is called twice (a misbehaving thenable) records both calls
    instead of ignoring the second.

Within classes:

- A computed field key (`[expr] = value`) is evaluated when each instance is initialized rather than once when
    the class is defined.
- `super.x` reads a getter with the home object's prototype as its receiver rather than the current `this`.
- `Symbol.hasInstance` is not consulted by `instanceof`.
- Private members (`#x`, `#m()`, private accessors, `#x in o`) work as in Node, but using a private method or
    accessor on an object without it reports the field message (`Cannot read private member #m from an object whose   class did not declare it`) where V8 says `Receiver must be an instance of class X`.

## TypeScript and JSX

The script name's extension selects the dialect for the whole session: `.ts`, `.mts` and `.cts` are TypeScript,
`.tsx` TypeScript with JSX, `.jsx` JavaScript with JSX, and anything else JavaScript (a `language='typescript'` pool
defaults to `main.ts`).
The reference for `.ts` is Node's own type stripping (`node --input-type=module-typescript`), and for JSX the
reference `jsx` / `renderToString` in `crates/monty-js-datatest/jsx_runtime.js`, which the differential cases run
under Node.

- Types are erased, never checked: a snippet with a type error runs like its JavaScript.
- The constructs strip-only mode cannot erase are a `SyntaxError` with Node's message: `enum` ("TypeScript enum is
    not supported in strip-only mode"), a `namespace` or `module` with values, parameter properties
    (`constructor(private x: number)`), `import x = require()`, `export =`, and the angle-bracket assertion `<T>expr`.
    A namespace holding only types, a `declare`d declaration and a type-only import or export are erased.
- `export as namespace X` is reported as `SyntaxError: Unexpected token 'export'`, as Node does.
- Decorators and `accessor` fields are unsupported in both dialects; Node reports them as a plain `SyntaxError`.
- JSX elements lower to calls of the realm's `jsx` function with the classic shape `jsx(type, props, ...children)`;
    the `jsx`, `Fragment` and `renderToString` globals are also callable directly. They exist in every dialect,
    plain JavaScript included, so a host function with one of those names is never asked for. A script-level `jsx` binding does
    not change how elements compile, and `/** @jsx */` pragma comments are ignored. `jsx` is not a constructor.
- JSX text follows the usual whitespace rules (lines trimmed and joined with a space, blank lines dropped) and
    decodes HTML entities; spread children (`{...xs}`) are not supported.
- An element is a plain object `{ type, props, children }` with `Object.prototype`; `children` is flattened, drops
    `null`, `undefined` and booleans, and holds numbers as strings. A component receives `children` the way React
    passes them: absent, the single child, or an array. `key` is an ordinary prop. A non-node object or a symbol as a
    child is a `TypeError` ("Objects are not valid as a JSX child"), and a type that is neither a string nor a
    function is `TypeError: Element type is invalid: expected a string or a function but got: <typeof>`.
- A thenable child (an `async` component's result, a promise) makes the element a promise of its node, settled with
    `Promise.all` semantics once every child has; a component receives settled values, never promises.
- `renderToString` serialises HTML5: void elements (`br`, `img`, `input`, …) have no closing tag; `className` and
    `htmlFor` become `class` and `for`; `true` is a bare attribute and `false` is omitted except for `aria-*` and
    `data-*`, which render `"false"`; nullish values and functions are skipped; `style` objects render
    `name:value` pairs joined with `;` with camelCase names converted to kebab-case and numbers kept unitless;
    `dangerouslySetInnerHTML={{ __html }}` replaces the children; `key`, `ref` and `children` never render. Text and
    attribute values escape `&`, `<`, `>`, `"` and `'`. A pending tree returns a promise of the string.

## Builtins

Available: `globalThis`, `undefined`, `NaN`, `Infinity`, `parseInt`, `parseFloat`, `isNaN`, `isFinite`, `console`
(`log`, `info`, `debug`, `dir`, `table`, `count`, `countReset`, `group`, `groupCollapsed`, `groupEnd`, `time`,
`timeLog` and `timeEnd` to stdout; `error`, `warn`, `assert` and `trace` to stderr), `Object`, `Function.prototype` (`call`, `apply`,
`bind`, `toString`), `Array`, `String`, `Number`, `Boolean`, `Symbol` (with the well-known symbols), `Map`, `Set`,
`WeakMap`, `WeakSet`, `RegExp`, `Promise`, `queueMicrotask`, `setTimeout`/`setInterval`/`setImmediate` and their
`clear*` counterparts, `eval`, `Function` (with the `AsyncFunction` and `GeneratorFunction` constructors), `Date`, `Math`, `JSON`, `Iterator` (with the iterator helpers), the `Error` family, `ArrayBuffer`, the typed arrays (`Int8Array`,
`Uint8Array`, `Uint8ClampedArray`, `Int16Array`, `Uint16Array`, `Int32Array`, `Uint32Array`, `Float32Array`,
`Float64Array`), `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `encodeURIComponent`, `encodeURI`,
`decodeURIComponent`, `decodeURI`, `atob`, `btoa`, `structuredClone`, `crypto` (`randomUUID` and `getRandomValues`),
`performance` (`now`), `DOMException`, `Proxy` (with `Proxy.revocable`) and `Reflect`.

Not available: `WeakRef`, `FinalizationRegistry`, `DataView`, `SharedArrayBuffer`,
`BigInt64Array`/`BigUint64Array`, `Float16Array`, `Intl`, `Atomics`, `MessageChannel`, `fetch`, `AbortController`,
`Blob`, `crypto.subtle`, `globalThis.process` and every Node module.

Differences within the available builtins:

- `Proxy` does not check trap invariants: a trap may report a value, key list or descriptor that contradicts a
    non-configurable or non-extensible target, where V8 throws a `TypeError`.

- `instanceof`, `Array.isArray` and the keys a proxy shows when it crosses to the host come from the target without
    running traps; a revoked proxy is not an array rather than a `TypeError`.

- An `Array.prototype` method called on a proxy reads `length` and every element through the traps first, runs on a
    copy and then writes the changed elements and `length` back through `set` (and `deleteProperty` for removed
    elements), so the traps fire in a different order than in V8 and a callback's third argument is the copy.

- An `ArrayBuffer` can neither be resized (`maxByteLength`) nor detached (`transfer`), and typed arrays do not accept
    a `SharedArrayBuffer`.

- `TextDecoder` knows UTF-8, UTF-16LE and windows-1252 (and their labels); other encodings are a `RangeError`.
    `decode(..., { stream: true })` keeps no state between calls.

- `Symbol.for` keys are kept per session, and a dump keeps them.

- `Array.prototype` lacks `group` and the locale methods; `String.prototype` lacks `localeCompare` with locales
    (it compares code units), `anchor` and the other HTML methods. `String.prototype.normalize` uses the
    Unicode 17 tables vendored with the regexp engine rather than the host's ICU.

- When coercing an index argument runs code that shrinks the array (`a.splice({ valueOf() { a.length = 1; return 0; } }, 5)`),
    `splice` and `copyWithin` work on the shrunk array, where Node keeps the length it read first and leaves holes;
    `fill`, `with` and `toSpliced` match Node.

- `RegExp` is QuickJS's ECMAScript engine, from the `quickjs-oxide-regexp` crate: all flags (`dgimsuvy`), named groups,
    lookbehind, Unicode property escapes and `v`-mode set operations work, and `String.prototype.match`,
    `matchAll`, `replace`, `replaceAll`, `search` and `split` dispatch through the `Symbol.match`/`matchAll`/
    `replace`/`search`/`split` protocol, so a custom matcher object works as it does in Node. Differences:
    an invalid pattern reports V8's `Invalid regular expression: /…/…: ` prefix followed by QuickJS's wording
    (`unexpected end` where V8 says `Unterminated character class`); `RegExp.escape`, `RegExp.prototype.compile`,
    the legacy static properties (`RegExp.$1`, `RegExp.lastMatch`) and `Symbol.species` are absent, so the results of
    `split`/`matchAll` on a subclass are built with the builtin `RegExp`; a match that exhausts the backtracking
    stack throws `RangeError: Maximum call stack size exceeded` where V8 keeps going; and a pattern that runs past
    the feed's time limit ends the feed with the limit's error rather than returning.

- `WeakMap` and `WeakSet` hold their keys strongly: a key stays alive as long as the collection does, since the
    sandbox has no finalization. `console.log` prints them as Node does, `WeakMap { <items unknown> }`.

- A `Map` or `Set` keeps a tombstone for each deleted entry until it is cleared, so a collection with heavy
    insert/delete churn uses memory proportional to the insertions, within the memory limit.

- Arrays are always dense: assigning an index more than 1 048 576 past the end throws a `RangeError`
    ("Array index too sparse") instead of creating a sparse array, and `length` can grow by at most that much at once.

- `for…in` snapshots the enumerable keys before the first iteration, so keys added or deleted during the loop do not
    affect it.

- A `for…of` loop does not call the iterator's `return()` when the body throws (it does on `break` and `return`),
    and array destructuring does not call it when a `next()` call throws.

- The not-iterable error of a destructuring declaration names the initializer as V8's call printer renders it
    (`{}`, `null`, an identifier) and falls back to `(intermediate value)` for other expressions; V8 prints the full
    source text.

- `Symbol.hasInstance` and `Symbol.species` are not consulted; `Iterator.prototype` has no `Symbol.toStringTag`, and
    its `constructor` cannot be assigned.

- Array methods called on an array-like (`Array.prototype.map.call({ length: 2, 0: 'a', 1: 'b' }, f)`) work on a copy,
    so the callback's third argument is that copy rather than the object.

- `Number.prototype.toLocaleString` ignores its locale and options: it always groups by three with a comma and
    rounds to three fraction digits, as `en-US` does.

- `Error.captureStackTrace(target)` sets `target.stack` to `name: message` with no frames.

- `Math`'s transcendental functions use the `libm` crate, a port of musl's fdlibm-derived routines, where V8 has its own fdlibm port, so results such as `Math.acos(0.604)` can differ from V8 in the last bit.

- `Array.prototype.shift` and `delete` of an object property take time proportional to the size of the array or object.

- `Math.random()` is a session-local xorshift generator seeded on the first draw from `OsPolicy.random_start`: OS
    entropy for `System`, and for `CallHost` too (the sandbox does not ask the host for entropy); a `Seed` gives a
    reproducible sequence that is not CPython's or V8's.

- `Date` reads its clock from `OsPolicy.datetime` (`System`, a `Fixed` instant, or `CallHost`, which suspends with
    an `OsCall` the host answers as `time.time()`, so `Date.now()` and `new Date()` under `CallHost` work only when
    called from the dispatch loop, not from a builtin's callback) and its local zone from `OsPolicy.timezone`
    (UTC by default). `Date.parse` and the string constructor accept the ISO format and the `toString` /
    `toUTCString` shapes only, not V8's legacy forms (`new Date('5')`, `'2020/01/02'`); `toLocaleString`,
    `toLocaleDateString` and `toLocaleTimeString` take no arguments and use fixed en-US shapes (`10/19/2026`,
    `10:16:11 PM`); `toString` names the zone from the policy (`Coordinated Universal Time` for UTC, the zone's
    abbreviation otherwise, where V8 prints ICU's long name); `getYear`, `setYear` and `toGMTString` are absent.

- `Number.prototype.toString(radix)` prints at most 52 fractional digits for a non-integer; V8 prints the shortest
    representation that round-trips.

- `Function.prototype.toString` returns the function's source text for compiled functions and
    `function name() { [native code] }` for builtins; the `name` of a function defined by `defineProperty` or in a
    computed-key position is the empty string.

- `console.log` follows Node's `util.inspect` with its defaults (depth 2, 100 array items, 10 000 string
    characters, 80-column line breaking) and `%s %d %i %f %j %o %O %c %%` directives; colours are not reproduced, and a
    boxed `Symbol` prints as `[Symbol: Symbol(x)]`.

- `JSON.parse` reports V8's messages and positions; a quoted preview of the input shows the whole text up to 40
    characters, else a 20-character window around the error.

- `console.table` and `console.dir` follow Node's layout; `console.dir` honours only the `depth` option, and
    `groupCollapsed` is `group`. The `time` family reads the clock `Date` uses, so a `Fixed` clock always reports
    `0ms`, and its warnings for unknown or repeated labels go to stderr without Node's `(node:PID)` prefix.

- `URL` and `URLSearchParams` follow the WHATWG URL standard through the `url` crate. An invalid URL is a
    `TypeError: Invalid URL` without Node's `code` and `input` properties, `URL.createObjectURL` and
    `revokeObjectURL` are absent, and the `keys`, `values` and `entries` iterators of `URLSearchParams` are
    snapshots taken when called rather than live views.

- `structuredClone` copies plain objects, arrays, `Date`, `RegExp`, `Map`, `Set`, `ArrayBuffer`, typed arrays,
    errors and boxed primitives, keeping shared references and cycles; functions, symbols, `WeakMap`, `WeakSet`,
    promises and the other builtins throw a `DataCloneError` `DOMException` as in Node. The `transfer` option is
    ignored, and a value nested more than 512 levels is a `RangeError`.

- `crypto.getRandomValues` and `crypto.randomUUID` draw OS entropy; under a `Seed` `random_start` they draw from
    `Math.random`'s seeded generator instead, so a seeded session repeats them and they are not cryptographically
    secure.

- `performance.now()` counts milliseconds from the session's first call, not from process start, on the clock
    `Date` uses (so a `Fixed` clock always reads `0`, and under `CallHost` it asks the host); `performance` has no
    other members.

- `JSON.stringify` has no `BigInt` to reject and treats a boxed primitive as its primitive; the `indent` argument
    is honoured up to 10 characters.

## Host values

The sandbox exchanges values with the host as the same graph the Python worker uses, so the mapping is lossy in
both directions:

| JavaScript                                       | Host value (`MontyObject`)                                          |
| ------------------------------------------------ | ------------------------------------------------------------------- |
| `undefined`, `null`                              | `None`                                                              |
| integral number in the safe range, `-0`          | `int` (`-0` becomes `0`)                                            |
| other numbers                                    | `float`                                                             |
| string                                           | `str` (a lone surrogate becomes U+FFFD)                             |
| array, `arguments`                               | `list`                                                              |
| `ArrayBuffer`, `Uint8Array`, `Uint8ClampedArray` | `bytes` (a view's own bytes)                                        |
| other typed arrays                               | `list` of numbers                                                   |
| plain object                                     | `dict` with `str` keys, own enumerable properties, insertion order  |
| `Map`                                            | `dict`                                                              |
| `Set`                                            | `set`                                                               |
| `Error`                                          | exception of the nearest builtin class with its `message`           |
| boxed primitive                                  | the primitive                                                       |
| `Date`                                           | an aware `datetime` in UTC (`Invalid Date` becomes a `repr` string) |
| `URL`                                            | `str` (its `href`)                                                  |
| function, symbol, iterator, anything else        | `repr` string                                                       |

Inputs convert the other way: `list`, `tuple`, `set`, `frozenset` and named tuples become arrays, `dict` becomes a
plain object (keys converted with `ToPropertyKey`), `bytes` becomes a `Uint8Array`, `int`s beyond the double
range lose precision, `datetime` and `date` become `Date` objects (a naive `datetime` is read as UTC), `time`/`timedelta`/`complex`/`Path`
become their string representation,
exceptions become `Error` objects, and a shared sub-object is shared again in the sandbox.
A cycle in an exported value is cut with a `[...]` / `{...}` placeholder.

## Host functions

An undeclared name that is called (`fetchData(1)`) suspends the feed with a `FunctionCall` for the host, exactly as
the Python worker does; a `Return` answer is the call's value, an `Error` answer is thrown at the call as an `Error`
of the matching class, `NotFound` throws a `ReferenceError`, and a `Future` answer makes the call return a promise
that settles when the host resolves it (`ResolveFutures` is raised once nothing else can run).
An undeclared name that is read (`answer + 1`, `typeof answer`) suspends with a `NameLookup`; a found value is also
stored on `globalThis`, so the same name is not asked again in that session, and an unknown name is a
`ReferenceError` (or `"undefined"` under `typeof`).
Differences from the Python worker:

- A host function called from a callback that a builtin is running (`[1, 2].map((x) => host(x))`,
    `arr.sort((a, b) => host(a, b))`, a generator driven by `for…of`, the top level of `eval`'d code) throws a `TypeError`
    (`Host function 'host' cannot be called from a callback run by a builtin`), because the interpreter cannot
    suspend while the builtin is on the native stack. Promise reactions, `await` continuations and timer callbacks
    run from the dispatch loop and can suspend. Prefer `await` on host functions that return futures.
- Host objects (`object_id` on a call or lookup) and eager awaits are not produced.

## Pools and options

- The script name's extension picks the dialect, not the pool's `language`: `Monty(language='typescript')` with
    `script_name='job-123'` runs JavaScript. The language only picks the worker binary and the default script name, so
    a `language='javascript'` pool pointed at a `monty` binary runs the snippet as Python.
- Remote and WASM pools run Python only: a remote server picks its own worker, and the WASM worker has no
    JavaScript engine.
- A JavaScript session ignores `external_modules`, `type_check_stubs`, `skip_type_check` and `cwd`, and its OS
    handler is asked only for the clock and module reads; `type_check=True` and the CPU execution clock are refused.
- Timers run on a virtual clock, so `max_total_sleep_secs` has nothing to limit.

## Snapshots

Dumps (`Dump`/`Load`) capture an idle session or a feed suspended on the host, including parked generators,
promises and timers; the format is the sandbox's own (`MONTYJS` magic, a CBOR body) and is not readable by the
Python worker or vice versa.
The engine's only OS calls are the clock and module reads; there is no filesystem API, and type checking
(`Configure.type_check`) is refused.
