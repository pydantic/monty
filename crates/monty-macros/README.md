# monty-macros

Procedural macros used by the [`monty`](https://crates.io/crates/monty) crate.
Not a public crate — consumers get the macros re-exported
(`monty::args::FromArgs` / `monty::args::ToArgs`) and should not depend on
`monty-macros` directly.

## `#[derive(FromArgs)]`

Generates the `from_args` body for a Rust-implemented Python function. The
macro is deliberately thin: it emits a `static ParamSpec` describing the
signature and one call to the runtime binder
(`crates/monty/src/args/bind_native.rs`), which owns all positional/kwarg
dispatch, arity checks, duplicate detection, and reference-count cleanup.
The generated code then converts each raw slot via `FromValue` in
declaration order and applies defaults.

```rust
use monty::args::FromArgs;
use monty::value::Value;

#[derive(FromArgs)]
#[from_args(name = "function", style = c)]
struct DatetimeArgs {
    year: i32,
    month: i32,
    day: i32,
    #[from_args(default = 0)]
    hour: i32,
    #[from_args(default = Value::None)]
    tzinfo: Value,
}

let DatetimeArgs { year, month, day, hour, tzinfo } =
    DatetimeArgs::from_args(args, vm)?;
```

Fields must appear in Python signature order:
`[pos_only…] [pos_or_keyword…] [varargs] [kw_only…] [varkwargs]`, with
required fields before optional ones in each region. Field types must
implement `FromValue` (impls live in `monty::args::from_value`). Coercion
failures are structured (`FromValueFail`): wrong-type failures get their
wording from the extraction site (`bad_arg`/`bad_arg_named`, or the impl's
`type_error`), while value-level failures (`ValueError`, `OverflowError`)
surface unchanged. `str` arguments the function only reads should use
`StrArg`, which validates without copying the text and lends `&str` via
`as_str(vm)`.

### `style` — pick the CPython parser family

The `style` attribute names the argument parser the target function uses in
CPython. It selects both the error *wording* and the error *ordering*
(binding errors vs conversion errors — see `ErrorFamily` in
`crates/monty/src/args/bind_native.rs` for the exact contracts). Pick it by
looking at how the function is implemented in CPython:

| CPython implementation | `style` | tell-tale error wording |
|---|---|---|
| pure-Python `def` (`re` module, `json.dumps`, `Path.mkdir`) | `def` | `f() takes from 1 to 2 positional arguments but 3 were given` |
| Argument Clinic — most modern builtins/methods (look for clinic blocks / `*.c.h` includes in the CPython source) | `clinic` (the default — omit it) | `replace() takes at least 2 positional arguments (1 given)` |
| `PyArg_ParseTupleAndKeywords`, no `:name` in the format string | `c` | `function missing required argument 'day' (pos 3)` |
| `PyArg_ParseTupleAndKeywords` with `:name` | `c_named` | `timezone() missing required argument 'offset' (pos 1)` |
| `PyArg_UnpackTuple` (positional-only, fixed `min..max`) | `unpack` | `name expected at most 2 arguments, got 3` (`expected N …` when min == max) |

Style-derived behaviour that used to be separate flags: the C
"… positional arguments …" overflow pivot turns on automatically for
`style = c` and `style = c_named` structs with `kw_only` fields (CPython's
`vgetargskeywords` / `_PyArg_UnpackKeywords` behave the same way; the named
variant additionally says `takes exactly N positional argument(s)` when every
positional param is required, e.g. `os.stat`), and `unpack` collapses to the
exact-arity `expected N argument(s)` wording when no positional field has a
default.

Since CPython's `def` binding never type-checks, `style = def` structs
should declare fields as raw `Value` (or `StrArg`-in-body) and coerce in the
function body, so type errors carry the message the CPython function body
would produce. `bad_arg` is rejected under `style = def` for the same
reason. `varargs` is allowed: a `*args` signature never overflows, but a
missing required parameter still wants the `def` wording.

`style = unpack` models `PyArg_UnpackTuple`'s fixed positional `min..max`
range, so the derive rejects anything outside that shape: every positional
field must be `pos_only`, and `varargs`, `varkwargs`, and `at_most_total`
are all incompatible.

### Modifiers

- `name = dynamic` — pass the function name as a third `&'static str` argument to
  `from_args(args, vm, name)` when several functions share a signature.
- `at_most_total` — pre-count positionals + kwargs against all named parameters,
  including keyword-only parameters, before dispatch (`{name}() takes at most N arguments (M given)`).
  This is a per-function empirical fact, not derivable from the fields or
  the style. Litmus test: call the CPython function with valid positionals
  plus one bogus kwarg — if it reports `takes at most N arguments (M
  given)`, set the flag; if it reports `unexpected keyword argument`,
  don't. Only meaningful for the C-parser families (`clinic`/`c`/`c_named`)
  on signatures with a fixed maximum — rejected under `style = def` /
  `style = unpack` and with `varargs`/`varkwargs`.
- `vectorcall` — kwarg-free calls check positional arity first with
  `_PyArg_CheckPositional` wording (`{name} expected at most N arguments,
  got M`), modeling `tp_vectorcall` fast paths (`int`, `str`) that only
  fall back to the clinic parser when keywords are present. Requires the
  default `clinic` style plus `at_most_total` (which supplies the
  parenthesised wording for the kwargs path).
- `bad_arg` / `bad_arg_named` — report `FromValue` wrong-type failures in
  CPython's `_PyArg_BadArgument` wording (`{name}() argument {pos|'arg'}
  must be {expected}, not {got}`).
- `kwarg_error_name = "..."` — override the function name in the
  unknown-kwarg error only (`json.dumps` reports `JSONEncoder.__init__`).
  Under `style = unpack` it instead names the function in the blanket
  `takes no keyword arguments` rejection (`unicodedata.name()`).
- `kwargs_not_supported_yet` — reject every kwarg with a
  `NotImplementedError`; a Monty TODO marker.

Field-level attributes: `pos_only`, `kw_only` (must carry a `default` — the
runtime binder's fast paths skip the missing-keyword check, so required
keyword-only params are rejected at derive time), `varargs` (must be
`Vec<Value>` — elements are handed over unconverted), `varkwargs`,
`default[ = expr]`, `static_string = "..."` (override the `StaticStrings`
variant used for kwarg matching; neither applies to `varargs`/`varkwargs`
fields). All are documented inline in
[`src/from_args.rs`](src/from_args.rs), which also carries `#[cfg(test)]`
unit tests for every attribute-validation error.

## `#[derive(ToArgs)]`

Projects a struct into the `CallArgs` a host callback takes, reusing the `#[from_args(...)]` field attributes.
`varargs` fields contribute one positional argument per element.

## `#[pyattrs]`

Registers methods, class values and instance attributes on a namespace implementing `PyAttrs` inside `monty`.
The macro keeps their native bodies in an inherent implementation and generates `PyAttrs::TABLE`.
The table contains enumerable entries and a lookup function generated from the same declarations.
`TypeDef::attrs` registers each native namespace once.
Lookup follows the native MRO and retains the defining namespace for descriptor receiver checks.
Class methods receive the accessing class as a borrowed `TypeRef`; the caller keeps that class alive during the call.
Bases with different native payloads register a `TypeDef::subtype_call` adapter for their instance methods.

Use `#[pyattrs(pytrait_adapters(__len__, __getitem__, __iter__))]` to expose selected `PyTrait` operations.
Iterator types select both `__iter__` and `__next__`.
The macro binds positional arguments and borrows single operands. Item assignment takes ownership of its key and value.
The sequence adapters handle length, ordering, concatenation and repetition for `list` and `str`.
In-place operations return the mutated receiver.
A handwritten attribute and a `PyTrait` adapter cannot register the same key.

The attribute annotations are:

- `#[pymethod(Sort)]` registers an instance method with a native receiver, `ArgValues`, and `&mut VM`.
  Methods return `RunResult<Value>` or `RunResult<CallResult>`; the adapter converts values and preserves suspension.
  Inherited methods are registered only on their defining base; MRO lookup supplies the owner for receiver validation.
- `#[pyclassmethod(Fromkeys)]` registers `(StaticStrings, TypeRef, ArgValues, &mut VM) -> RunResult<CallResult>`.
  The adapter supplies the registered key and bound class, including calls through instances.
- `#[pystaticmethod(Maketrans)]` receives only `ArgValues` and `&mut VM`, whether called on a class or an instance.
  It can return `RunResult<Value>` or `RunResult<CallResult>`.
  For `__new__`, the caller supplies the class as the first positional argument.
- `#[pyvalue(Min)]` registers `(&mut VM) -> Value`.
- `#[pyget(Prec)]` registers `(Receiver, &mut VM)` returning `Value` or `RunResult<Value>` for an instance attribute.
  A class read returns a `getset_descriptor` without running the getter.
  Use `#[pyget(Real, member)]` when CPython exposes a `member_descriptor`, as for `complex.real`.
  Use `#[pyget(Flags, instance_only)]` when the name exists only on instances, as for `ctx.flags`.
- `#[pyget(Prec, set = set_prec)]` names an associated function as the setter.
  The setter takes `(Receiver, Value, &mut VM)` and returns `()` or `RunResult<()>`.
  The setter owns the incoming value and must release or store it on every path.
  A getter without a setter is read-only.

Only the getter needs an annotation. Rust checks the setter's name and signature.
The generated `Accessor` stores the optional setter separately from `descriptor: Option<DescriptorKind>`.
`member` selects `Some(DescriptorKind::Member)` instead of the default `Some(DescriptorKind::GetSet)`.
`instance_only` selects `None`: `#[pyget(Flags, instance_only, set = set_flags)]` lets code read and assign
`ctx.flags` without exposing `Context.flags`.
A class lookup creates a `BuiltinDescriptor::Accessor` only when a descriptor kind is present.
Both handlers run synchronously: they cannot return a suspended `CallResult`.
For example, `ctx.prec = 8` and `Context.prec.__set__(ctx, 8)` use the same setter.
The explicit call first checks that `ctx` is an instance of the type that declared the descriptor or a subclass.

`Receiver` declares the view borrowed from `PyValue`:
`HeapRead<'heap, T>`, `HeapReadMut<'heap, T>`, `HeapObjectRead<'heap, T>`,
`PyStr<'heap>`, `PyBytes<'heap>`, `PyInt<'heap>`, `f64`, or `bool`.
Heap methods can take `&HeapRead`, `&HeapReadMut`, or `&HeapObjectRead`; existing handlers may also take
`&mut HeapObjectRead` when they need the guard itself mutably.
String, bytes, and integer handlers take shared references to their logical views.
In particular, integer handlers use `PyInt` to cover both small and heap integers; an `i64` receiver is unsupported.
Immediate float and bool receivers are passed by value.
Tables shared by native types with different payloads can use `PyValue<'heap>` as the receiver.
An incompatible native view raises `TypeError` and releases the arguments.

Rust resolves the trait path, including aliases, and checks handler signatures and receiver type arguments.
The macro selects the receiver projection and checks duplicate attribute keys.
Use `#[cfg]`, not `#[cfg_attr]`, for conditional registrations.
The setter must be available whenever the getter is compiled.
Functions retain their visibility, lifetime parameters, documentation, and bodies.
Unannotated helper functions are preserved without registration.

## `#[explicit_discriminants(checksum = ...)]`

Requires an explicit integer literal on every enum variant used as a numeric identity code,
and a matching `checksum` argument.
The checksum is FNV-1a over sorted, NUL-terminated `name:code` pairs, with codes normalized to decimal.
Declaration order, integer-literal spelling and variant payloads do not affect it.
Existing codes must never change or be reused, including after a variant is removed.
New variants take unused codes.

To initialize the checksum, compile with `#[monty_macros::explicit_discriminants]`: the error reports the current checksum as a copyable attribute.
A mismatch reports both values and the replacement attribute; review the mappings before updating it.
Place the attribute before any derives so it checks every declared variant, including inactive `cfg` and `cfg_attr` variants.
One checksum covers every configuration.
The macro returns the enum unchanged, preserving its attributes and representation.
The macro rejects duplicate numeric codes even between mutually exclusive variants.

## Not a standalone crate

Argument-conversion code emits `crate::...` paths: `FromArgs` compiles inside `monty`, and `ToArgs` inside `monty-types`.
Cross-crate use would need `proc-macro-crate` and paths to the appropriate crate.

## Monty crates

- [`monty`](https://crates.io/crates/monty) — the core interpreter: Python parser, bytecode VM, and sandbox.
- [`monty-types`](https://crates.io/crates/monty-types) — the shared boundary data types (values, exceptions, OS calls, resource limits) hosts use without linking the interpreter.
- [`monty-fs`](https://crates.io/crates/monty-fs) — host-side filesystem mounts: maps virtual sandbox paths to real host directories.
- [`monty-runtime`](https://crates.io/crates/monty-runtime) — the `monty` binary: REPL, file runner, and subprocess worker mode.
- [`monty-pool`](https://crates.io/crates/monty-pool) — an elastic pool of crash-isolated `monty` worker subprocesses.
- [`monty-proto`](https://crates.io/crates/monty-proto) — the protobuf wire protocol spoken between clients and workers.
- [`monty-type-checking`](https://crates.io/crates/monty-type-checking) — type checking of sandboxed code, powered by [ty](https://docs.astral.sh/ty/).
- [`monty-typeshed`](https://crates.io/crates/monty-typeshed) — the trimmed typeshed stubs describing the stdlib subset Monty implements.
- [`monty-macros`](https://crates.io/crates/monty-macros) — the proc macros behind `monty`'s argument parsing and identity-code checks. **this crate**
