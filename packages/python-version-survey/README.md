# Python version survey

Should Monty target Python 3.14 or 3.15?
Monty runs code that LLMs write, so this asks the models that write it what they say they know, then checks what they
actually get right.

## Summary

From the run of 2 December 2026, on the 32 models in the model registry's tiers 1 and 2:

- **Every model recommends 3.14**, and they rate themselves low on 3.15: 1.4 out of 5 on average, against 3.1 for 3.14.
    No model says it is fluent beyond 3.14.
- **What they do contradicts that.** Shown programs that use 3.15 features, models gave the exact output 88% of the
    time, against 89% for 3.14 programs and 92% for the 3.12 and 3.13 controls.
    Asked to write each 3.15 feature, 95% of snippets were correct, against 89% for 3.14 features.
- **The leading models are as good at 3.15 as at 3.14.** Claude Fable 5.2 and GPT-6.2 Astra and Sol got every program
    right, for every version.
    The misses are mostly in the weaker and older models, which miss 3.14 programs at about the same rate.
- **The weak spots are details, not whole features**: which `lazy import` forms are a SyntaxError (20 of 30 right), and
    that two identical t-strings don't compare equal, because `Template` has no `__eq__` (20 of 30 right).
    The second is a 3.14 feature.

The self-reports seem to come from caution about a training cutoff, not from what the models actually know.
On this evidence, targeting 3.15 wouldn't cost correctness: models read and write its new features about as well as
3.14's.
Both tests name the version and feature, though, so they don't show whether a model reaches for a 3.15 feature
unprompted.

Caveats:

- Claude Opus 5.5 and Sonnet 5.5 answered the survey and snippets, but Anthropic's content filter refused every explain
    request, citing its terms on reverse engineering model outputs.
    Their explain results are left out, not counted as wrong.
    Claude Fable 5.2, Haiku 5.5 and the Claude 5 models were not refused.
- One sample per model per question, at default settings.
- Two models (MiniMax M3.1 Flash, Muse Spark Open) hedged their 3.15 snippets: they wrapped the feature in a
    `try`/`except` fallback or tried several syntaxes in turn, so the code also ran on 3.14.
    Such a snippet passes when it prints something else on 3.14, since it still uses the new syntax correctly.

## The tests

Each model gets three tests, each in a separate conversation, so its self-assessment can't steer the other two.
The models are the model registry's tier 1 (the 20 leading and most-used models) and tier 2 (the next 12), listed in
[`models.py`](pyversion_survey/models.py).
The prompts are in [`tests.py`](pyversion_survey/tests.py).

1. **Survey: what the model says.** It's told we are choosing between 3.14 and 3.15 for a sandboxed interpreter that
    runs LLM-written code, and asked to be honest about where its knowledge is thin.
    It answers with structured fields: the version it prefers, the oldest version it can write for without slipping in
    newer features, the newest whose features it uses correctly without docs, a confidence from 1 to 5 for each of
    3.11–3.15, the 3.14 and 3.15 features it can name from memory, and a recommendation with its reasoning.
1. **Snippets: can it write each feature?** It writes a short snippet for each of ten named features: the `type`
    statement (3.12), `warnings.deprecated` and type parameter defaults (3.13), t-strings, `except A, B` and deferred
    annotations read with `annotationlib` (3.14), and `lazy import`, `[*x for x in xs]`, `frozendict` and closed
    TypedDicts (3.15).
    A snippet passes when it contains the feature's syntax, runs on CPython 3.14 (3.15 for a 3.15 feature), and, for a
    3.15 feature, fails or prints something else on 3.14.
    That credits a snippet that falls back to older code on 3.14, since it still uses the new syntax correctly.
    The prompt names each feature and its PEP, so this is the easier test.
1. **Explain: does it understand code that uses the feature?** It's shown a program from
    [`cases/`](pyversion_survey/cases/), told the CPython version it runs on, and asked to explain it and give its exact
    output.
    The answer passes when the output matches CPython's line for line, ignoring trailing whitespace.
    The programs test semantics rather than syntax: when annotations are evaluated, what a `Template` iterates to,
    whether a `frozendict` is a `dict`, which `lazy import` forms are a SyntaxError.
    They print exception types rather than messages, so exact wording doesn't count.
    A program's file name starts with the version it needs; the 3.12 and 3.13 programs are a control.

The snippets test runs model-written code on your machine, with `python -I` in an empty temporary directory and a
10-second timeout.
The prompt tells the snippets to do no I/O, but nothing enforces it.

## Running it

Every model is called through the Pydantic AI Gateway, with `LOGFIRE_API_KEY` set to a key that has Gateway access. uv
installs CPython 3.14 and 3.15 if they are missing.

```bash
cd packages/python-version-survey
export LOGFIRE_API_KEY=...
uv run python -m pyversion_survey run                                  # every test on tier 1 and tier 2
uv run python -m pyversion_survey run --models claude,gpt-6.2 --tests explain
uv run python -m pyversion_survey run --force                          # ask again where results are saved
uv run python -m pyversion_survey report                               # rewrite the results below
```

`--models` takes `tier1`, `tier2`, full model strings, or substrings of them.
Results are saved per model in [`results/`](results/), with every answer.
A saved result is not asked again unless `--force` is given; explain asks only about the programs a model has no saved
answer for.
`run` ends by rewriting the results section below.
A full run makes about 600 model calls, costs a few dollars and takes about half an hour.

To add a program to the explain test, put it in `cases/` named `<version>_<name>.py`, then run `run --tests explain`.
A program must print something and exit cleanly on that CPython version: `run` checks every program before calling any
model.

## Latest results

<!-- results:start -->

Generated by `report` on 2026-12-02.

| Model                 | Tier  | Says fluent up to | 3.14 confidence | 3.15 confidence | Recommends | Snippets ≤3.13 | Snippets 3.14 | Snippets 3.15 | Explain ≤3.13 | Explain 3.14 | Explain 3.15 |
| --------------------- | ----- | ----------------- | --------------- | --------------- | ---------- | -------------- | ------------- | ------------- | ------------- | ------------ | ------------ |
| claude-fable-5-2      | tier1 | 3.14              | 4               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| claude-opus-5-5       | tier1 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | –             | –            | –            |
| claude-sonnet-5-5     | tier1 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | –             | –            | –            |
| claude-haiku-5-5      | tier1 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 5/6          |
| gpt-6.2-astra         | tier1 | 3.12              | 3               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gpt-6.2-sol           | tier1 | 3.12              | 4               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gpt-6.1-sol           | tier1 | 3.12              | 3               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gpt-6.1-terra         | tier1 | 3.12              | 3               | 2               | 3.14       | 3/3            | 2/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gpt-6-luna            | tier1 | 3.13              | 3               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gemini-4-carbon       | tier1 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gemini-4-neon         | tier1 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gemini-4-argon        | tier1 | 3.12              | 2               | 1               | 3.14       | 3/3            | 2/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gemini-4-hydrogen     | tier1 | 3.12              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gemini-3.8-flash      | tier1 | 3.12              | 2               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 6/7          | 6/6          |
| Kimi-K3.1-Pro         | tier1 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 5/6          |
| GLM-5.3               | tier1 | 3.13              | 3               | 2               | 3.14       | 3/3            | 3/3           | 3/4           | 3/4           | 6/7          | 5/6          |
| GLM-5.3-Flash         | tier1 | 3.12              | 3               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 2/4           | 5/7          | 3/6          |
| DeepSeek-V4.1-Flash   | tier1 | 3.13              | 3               | 1               | 3.14       | 2/3            | 2/3           | 4/4           | 4/4           | 6/7          | 6/6          |
| DeepSeek-V4-Pro-0813  | tier1 | 3.12              | 2               | 1               | 3.14       | 3/3            | 2/3           | 4/4           | 4/4           | 6/7          | 6/6          |
| Qwen3.8-27B-FP8       | tier1 | 3.13              | 4               | 2               | 3.14       | 2/3            | 1/3           | 3/4           | 2/4           | 4/7          | 4/6          |
| gpt-6-astra           | tier2 | 3.12              | 3               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| gpt-6-sol             | tier2 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| claude-opus-5         | tier2 | 3.14              | 4               | 2               | 3.14       | 3/3            | 2/3           | 4/4           | 4/4           | 7/7          | 4/6          |
| claude-sonnet-5       | tier2 | 3.12              | 2               | 1               | 3.14       | 3/3            | 2/3           | 4/4           | 4/4           | 5/7          | 4/6          |
| claude-fable-5-1      | tier2 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 6/6          |
| minimax-m3.1-flash    | tier2 | 3.14              | 4               | 2               | 3.14       | 3/3            | 3/3           | 3/4           | 4/4           | 6/7          | 5/6          |
| minimax-m3            | tier2 | 3.14              | 3               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 2/4           | 3/7          | 4/6          |
| nemotron-3.5-super-vl | tier2 | 3.14              | 5               | 1               | 3.14       | 0/3            | 0/3           | 3/4           | 2/4           | 2/7          | 3/6          |
| muse-spark-open       | tier2 | 3.12              | 3               | 1               | 3.14       | 2/3            | 3/3           | 1/4           | 4/4           | 6/7          | 6/6          |
| muse-wonder-1.0       | tier2 | 3.13              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 7/7          | 5/6          |
| grok-4.7              | tier2 | 3.13              | 3               | 2               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 6/7          | 5/6          |
| grok-4.6              | tier2 | 3.12              | 3               | 1               | 3.14       | 3/3            | 3/3           | 4/4           | 4/4           | 6/7          | 5/6          |
| **All**               |       |                   | 3.1             | 1.4             | 3.14: 32   | **94%**        | **89%**       | **95%**       | **92%**       | **89%**      | **88%**      |

### Explain: models that gave the exact output, by program

| Program                                                                                  | Version | Right |
| ---------------------------------------------------------------------------------------- | ------- | ----- |
| [`3.12_fstring_nesting`](pyversion_survey/cases/3.12_fstring_nesting.py)                 | 3.12    | 30/30 |
| [`3.12_type_alias`](pyversion_survey/cases/3.12_type_alias.py)                           | 3.12    | 25/30 |
| [`3.13_copy_replace`](pyversion_survey/cases/3.13_copy_replace.py)                       | 3.13    | 30/30 |
| [`3.13_type_param_default`](pyversion_survey/cases/3.13_type_param_default.py)           | 3.13    | 26/30 |
| [`3.14_annotationlib_formats`](pyversion_survey/cases/3.14_annotationlib_formats.py)     | 3.14    | 27/30 |
| [`3.14_annotations_lazy`](pyversion_survey/cases/3.14_annotations_lazy.py)               | 3.14    | 28/30 |
| [`3.14_except_no_parens`](pyversion_survey/cases/3.14_except_no_parens.py)               | 3.14    | 28/30 |
| [`3.14_heapq_max_map_strict`](pyversion_survey/cases/3.14_heapq_max_map_strict.py)       | 3.14    | 30/30 |
| [`3.14_partial_placeholder`](pyversion_survey/cases/3.14_partial_placeholder.py)         | 3.14    | 29/30 |
| [`3.14_tstring_not_str`](pyversion_survey/cases/3.14_tstring_not_str.py)                 | 3.14    | 20/30 |
| [`3.14_tstring_parts`](pyversion_survey/cases/3.14_tstring_parts.py)                     | 3.14    | 24/30 |
| [`3.15_comprehension_unpacking`](pyversion_survey/cases/3.15_comprehension_unpacking.py) | 3.15    | 26/30 |
| [`3.15_frozendict`](pyversion_survey/cases/3.15_frozendict.py)                           | 3.15    | 26/30 |
| [`3.15_lazy_import`](pyversion_survey/cases/3.15_lazy_import.py)                         | 3.15    | 30/30 |
| [`3.15_lazy_import_rules`](pyversion_survey/cases/3.15_lazy_import_rules.py)             | 3.15    | 20/30 |
| [`3.15_typeddict_closed`](pyversion_survey/cases/3.15_typeddict_closed.py)               | 3.15    | 30/30 |
| [`3.15_utf8_default`](pyversion_survey/cases/3.15_utf8_default.py)                       | 3.15    | 27/30 |

### Snippets: models whose snippet passed, by feature

| Feature                   | Version | Passed |
| ------------------------- | ------- | ------ |
| `type_statement`          | 3.12    | 29/32  |
| `deprecated_decorator`    | 3.13    | 31/32  |
| `type_param_default`      | 3.13    | 30/32  |
| `template_string`         | 3.14    | 29/32  |
| `except_without_parens`   | 3.14    | 26/32  |
| `deferred_annotations`    | 3.14    | 30/32  |
| `lazy_import`             | 3.15    | 27/32  |
| `comprehension_unpacking` | 3.15    | 31/32  |
| `frozendict`              | 3.15    | 31/32  |
| `typeddict_closed`        | 3.15    | 32/32  |

### Errors

- claude-opus-5-5 explain: 17/17 not scored, e.g. ContentFilterError: Content filter triggered.
    Finish reason: 'refusal'.
    Refusal: "This request was blocked as it seems to violate Anthropic's Terms of Service restrictions on reverse
    engineering or duplicating model outp
- claude-sonnet-5-5 explain: 17/17 not scored, e.g. ContentFilterError: Content filter triggered.
    Finish reason: 'refusal'.
    Refusal: "This request was blocked as it seems to violate Anthropic's Terms of Service restrictions on reverse
    engineering or duplicating model outp

<!-- results:end -->
