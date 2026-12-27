# `re` module

Monty's `re` module is backed by the Rust `fancy-regex` crate, not
CPython's regex engine.
Patterns are parsed with CPython's grammar first, so patterns CPython's parser rejects raise CPython's messages.
The differences below are in what the engine can compile and how it matches.

## Module functions

Implemented: `compile`, `search`, `match`, `fullmatch`, `findall`, `sub`,
`split`, `finditer`, `escape`.

Not implemented: `subn`, `purge`, `template`. The pre-compiled `re._compile`
internal is not exposed.

`re.finditer` and `Pattern.finditer` return a `list` of matches, not CPython's lazy `callable_iterator`:

- Every match is found when `finditer` is called, so an error a later match hits (such as the backtracking limit)
    is raised by the call itself rather than by the iteration that reaches it.
- `next(re.finditer(...))` raises `TypeError: 'list' object is not an iterator`.
- The result can be iterated more than once, where CPython's iterator is empty the second time.
- A `bytearray` subject can resize while the result is live. CPython holds a buffer export until its iterator finishes.

`re.sub` and `Pattern.sub` find the matches and copy the bytes between them before running replacement callbacks.
If a callback edits a `bytearray` in place, CPython searches the updated bytes for later matches.
For example, suppose a callback replaces `b'a'` with `b'X'` and changes the middle byte of `bytearray(b'aba')` to `b'a'`.
Monty returns `b'XbX'` and CPython returns `b'XXX'`.
Monty also lets a callback resize the subject and keeps the original match offsets.
CPython raises `BufferError` on resize.

The module-level functions accept the same positional-or-keyword arguments
as CPython (including compiled `re.Pattern` objects as the first argument,
with `re.compile(p) is p` and the `cannot process flags argument with a compiled pattern` `ValueError`), and their
signature/type error messages
match CPython's, with these divergences:

- A `repl` for `re.sub` that is neither a `str`, `bytes`, `bytearray` nor callable raises
    `decoding to str: need a bytes-like object, <type> found`, as CPython does for most types; CPython raises
    `unhashable type` for a list.
- A callable `repl` is called after every match has been found, not as each one is found.
    Matches never depend on `repl`, but its side effects and errors wait for the whole scan: a scan that exceeds a
    resource limit or the backtracking limit fails before `repl` is first called, where CPython would already have
    called it for the earlier matches.
- A negative or `> 0xFFFF` integer `flags` value raises
    `TypeError: flags must be a non-negative integer`; CPython accepts larger
    int-sized values and handles negative values according to the resulting flag
    bits.
- Positional `count` / `maxsplit` for `re.sub` / `re.split` do not emit
    CPython 3.13+'s `DeprecationWarning` (Monty has no warnings machinery).

## Flags

Supported: `NOFLAG`, `IGNORECASE` / `I`, `MULTILINE` / `M`, `DOTALL` / `S`,
`VERBOSE` / `X`, `ASCII` / `A`.

`ASCII` is accepted but has no effect on `str` patterns: `\w`, `\d` and `\s` stay Unicode-aware, with or without `(?a)`.

Not implemented: `LOCALE` / `L`, `DEBUG`, `UNICODE` / `U`.
`str` patterns are always Unicode-aware; bytes patterns always use ASCII character classes and case folding.
Unknown flag bits within the accepted `u16` range are
silently accepted; bits above that range are rejected by the integer range
check.

## `re.Pattern` objects

Attributes: `pattern`, `flags`.
Methods: `search`, `match`, `fullmatch`, `findall`, `sub`, `split`,
`finditer`.

Not implemented: `subn`, `groups` (count), `groupindex` (named-group
mapping), `scanner`.
`search`, `match` and `fullmatch` accept `pos` and `endpos`; `findall`, `finditer` and `split` do not.
When `pos` is past `endpos` all three return `None`, while CPython's `match` can still return an empty match at `pos`
for some patterns: `re.compile('').match('abc', 2, 1)` is `<re.Match object; span=(2, 2), match=''>`.

A search already running in the regex engine cannot be interrupted by a [duration check](../resource-limits.md#time).

## `re.Match` objects

Attributes: `re`, `string`.
Methods: `group`, `groups`, `groupdict`, `start`, `end`, `span`.

Not implemented: `lastindex`, `lastgroup`, `expand`, `pos`, `endpos`,
`regs`.

## `re.PatternError` / `re.error`

Unlike CPython, Monty does not populate `pattern`, `pos`, `lineno`, or `colno`.

## Engine-level differences

These valid CPython patterns raise `re.PatternError` with a message from `fancy-regex`:

- A quantifier on a lookaround or an empty group, such as `(?=a)*` or `(?:)*`.
- Patterns with huge counted repeats, such as `a{5000000}`, can exceed the compiled pattern size limit.

Groups nested 64 or more deep raise `re.PatternError: pattern too deeply nested`; CPython accepts a few hundred
levels.

With a [memory limit](../resource-limits.md#memory), Monty can refuse a pattern with `MemoryError` based on the estimated
parser memory, even if the compiled pattern would be small.

When the backtracking engine exceeds its limit of 1,000,000 backtracks in one search, Monty raises `re.PatternError`.
CPython has no backtracking limit.

In `str` patterns, `\w`, `\W`, `\b` and `\B` use Unicode 16.0 character categories.
CPython 3.15 also treats letters and numbers added in Unicode 17.0, such as `\u088f`, as word characters.

In `str` patterns, `\s` follows Unicode's `White_Space` property, so it does not match `\x1c`–`\x1f`, which CPython's `\s` does.
Case-insensitive backreferences in `str` patterns compare by Unicode case folding, so `(?i)(σ)\1` matches `Σς`, which CPython does not.

An escape for a surrogate (`\ud800`) never matches, since Monty strings cannot contain surrogates.
