---
description: "Limits on Python comprehensions and generator expressions in Monty: no unpacking in the result, targets that must be names and other CPython differences."
---

# Comprehensions and generator expressions

For generator-specific restrictions, see [generators.md](generators.md).

## Divergences from CPython

- **Unpacking in a comprehension's result expression is unsupported.** Forms such as `[*xs for xs in groups]` and `{**d for d in mappings}` raise `NotImplementedError` before execution.
    Unpacking in the `for` target is unaffected.
- **A comprehension target must be a name.** CPython accepts
    `[i for obj.x in xs]` and `[i for d[k] in xs]`; Monty raises
    `SyntaxError: comprehension target must be a name, not an attribute` (or
    `not a subscript`).
- **`locals()` omits active loop targets** in both comprehensions and generator expressions.
    CPython includes them in the body.
- **Maximum number of `for` clauses.** Monty caps a single comprehension at
    255 `for` clauses; exceeding this raises
    `SyntaxError: comprehension has too many nested clauses (N); maximum is 255`.
    List, set and dict comprehensions can hit a tighter
    `SyntaxError: comprehension target + iterator count exceeds u8 depth operand` before that point.
    CPython has no equivalent compile-time limit.
