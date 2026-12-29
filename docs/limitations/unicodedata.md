---
description: "Which functions of Python's unicodedata module Monty implements, such as category, name and normalize, which are missing and the Unicode versions they use."
---

# `unicodedata` module

Covers the most-used Unicode Character Database queries. Implemented functions
follow CPython 3.15 apart from the notes below.

## Implemented

`category`, `name`, `lookup`, `combining`, `normalize`, `is_normalized`.

**Constants**: `unidata_version`.

## Not implemented

`decimal`, `digit`, `numeric` (numeric-value tables), `bidirectional`,
`east_asian_width`, `mirrored`, `decomposition`, and the `ucd_3_2_0` object.
Accessing these names raises `AttributeError`.

## Behavioural notes

- **Unicode version skew**: `unidata_version` reports `"17.0.0"` as in CPython 3.15.
    `category()` uses Unicode 16.0, `name()` and `lookup()` use Unicode 17.0, and `combining()`, `normalize()` and `is_normalized()` use Unicode 18.0.
    Results can differ from CPython for code points whose data changed between those versions.
- `lookup` resolves character names and some aliases, but named sequences that
    CPython accepts (e.g. `"KEYCAP NUMBER SIGN"`) raise `KeyError`.
- `lookup` requires a `str` argument; CPython also accepts `bytes`. A non-`str`
    argument raises `TypeError: "expected string, not <type>"` rather than
    CPython's bytes-oriented message.
- All implemented functions are positional-only, but keyword-argument error
    wording does not match CPython. CPython raises
    `unicodedata.<fn>() takes no keyword arguments`; Monty reports the generated
    positional arity or unexpected-keyword error.
