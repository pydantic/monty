# monty-differential

A differential fuzzer: it mutates Monty's test cases and checks that Monty and CPython agree on what each mutant does.

```bash
make fuzz-differential                    # 10,000 mutants of every test case
cargo run -p monty-differential -- --filter numpy --max-time 3600
cargo run -p monty-differential -- --replay target/differential-fuzz/value-0123456789.py
```

It needs a built `monty` binary (`target/debug/monty` by default; a debug build also turns integer overflow into a
panic) and a CPython with the packages the test cases import (`.venv/bin/python` by default).
It runs on Linux and macOS, since the CPython side forks.

## How it works

The seeds are the files of `crates/monty/test_cases` that need no host: those without a `# /// monty` header.
Each is parsed with `ruff_python_parser`, mutated as a `ruff_python_ast` tree, and written back out with
`ruff_python_codegen`.

Before a program runs it is instrumented.
An `assert` and a bare expression print the type and `repr` of the value they compute, and every top-level statement
reports the exception it raises without ending the program, so one program yields many comparable lines.

Each program then runs three times:

- on a `monty-pool` worker, over the wire protocol;
- on the `monty` CLI, which hosts the interpreter with no protocol in between;
- on CPython, in a fork of a server process that has NumPy loaded (`src/cpython_server.py`).

A mutant on which the interpreters agree, and whose output shows something no earlier program showed, joins the corpus
and is mutated in turn.
Mutators that produce such mutants, or new findings, are chosen more often.

## Findings

The first lines that differ decide the kind of a finding:

| Kind        | Meaning                                                           |
| ----------- | ----------------------------------------------------------------- |
| `crash`     | a Monty process died or panicked                                  |
| `wire`      | the worker and the CLI disagree, so the protocol changed a value  |
| `value`     | both ran, and computed different values                           |
| `accepts`   | Monty ran what CPython refuses                                    |
| `rejects`   | Monty raised where CPython ran                                    |
| `exception` | both raised, with different exception types                       |
| `missing`   | Monty lacks an attribute or a name that CPython has               |
| `message`   | both raised the same exception type with different messages       |

Each distinct difference is written to `target/differential-fuzz/<kind>-<hash>.py`, reduced to the top-level statements
that show it, with the two differing lines in a comment at the top.
The hash is of the difference with numbers and quoted names blanked, so a later run recognises the file, leaves it alone
and reports only what is new: keep the directory between runs and it serves as the list of known differences.
The exit code is 1 when a run finds a new `crash` or `wire` difference.

Many findings are documented limitations and not bugs: check `docs/limitations/` before fixing one.

Some differences are not reported:

- a program that hits a time, memory or recursion limit on either side;
- a program that prints something else on a second run (it reads a clock or an address);
- a program Monty rejects with `NotImplementedError`, a `SyntaxError` or a failed import;
- the values of a seed that mentions `random`, `uuid` or `secrets`, whose generators differ by design: such seeds are
  only checked for crashes and wire differences.

## Mutators

`src/mutators.rs` holds them. Each picks a place in the tree at random and edits it:

- operators and operands: `swap_operator`, `swap_operands`;
- values: `replace_constant` and `confuse_type` put in a value from the edge of some type, `splice_expression` one
  from another test case;
- names: `rename_name`, `swap_builtin`, `swap_method`, `probe_attribute`;
- calls and containers: `mutate_arguments`, `morph_container`, `mutate_subscript`, `wrap_expression`;
- statements: `edit_statements`, `wrap_statement`, `inject_failure`, `mutate_assignment`.

A replacement is written as source text and parsed, so adding a mutator or a value needs no hand-built syntax nodes.
