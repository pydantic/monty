# `unicodedata` module

Covers the most-used Unicode Character Database queries. Implemented functions
follow CPython 3.15 apart from the notes below.

## Implemented

`category`, `name`, `lookup`, `combining`, `normalize`, `is_normalized`.

**Constants**: `unidata_version`.

## Not implemented

`decimal`, `digit`, `numeric` (numeric-value tables), `bidirectional`,
`east_asian_width`, `mirrored`, `decomposition`, and the `ucd_3_2_0` object.
These need Unicode property data the backing crates do not carry; accessing
them raises `AttributeError`.

## Behavioural notes

- **Unicode version skew**: `unidata_version` reports `"17.0.0"` to match CPython 3.15.
    The current backing tables use Unicode 16.0 for `category`, 17.0 for `name` and `lookup`, and 18.0 for `combining`, `normalize` and `is_normalized`.
    Results can differ from CPython for characters whose properties changed between those versions.
- `lookup` resolves character names and some aliases, but named sequences that
    CPython accepts (e.g. `"KEYCAP NUMBER SIGN"`) raise `KeyError`.
- `lookup` requires a `str` argument; CPython also accepts `bytes`. A non-`str`
    argument raises `TypeError: "expected string, not <type>"` rather than
    CPython's bytes-oriented message.
- All implemented functions are positional-only, but keyword-argument error
    wording does not match CPython. CPython raises
    `unicodedata.<fn>() takes no keyword arguments`; Monty reports the generated
    positional arity or unexpected-keyword error.
