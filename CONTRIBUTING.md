# Contributing to Monty

Monty targets CPython 3.14, with known divergences documented in [`limitations/`](limitations/).

Monty is developed with AI assistance, however we also expect contributors to have good oversight of their agents and sufficient understanding to justify any changes proposed.

Due to review capacity we are selective about contributions we accept from outside of the core team.
Please read the following guidelines before submitting a pull request.

Following these guidelines will give your contribution the best possible chance that it is accepted.
We cannot promise that every contribution following these guidelines will be accepted, for example if we are over capacity or if the contribution does not align with our planned roadmap for Monty.

We apologise in advance for any contributions we are not able to accept.
This is not a reflection on your work but rather the reality of the need to prioritise development on Monty appropriately.

The best communication channels to reach the team are GitHub issues and also the `#monty` channel on the [Pydantic Logfire slack](https://logfire.pydantic.dev/docs/join-slack/).

## What we accept

### Small compatibility fixes

Small, focused CPython compatibility fixes are generally welcome, including from first-time contributors.
A good example is a fix demonstrated by a [vendored CPython test](crates/monty-datatest/vendor/cpython/README.md)
or a case in [`crates/monty/test_cases/`](crates/monty/test_cases/) that fails on Monty before the fix and passes
on both Monty and CPython afterwards.

Keep the PR narrowly scoped, explain the behaviour being corrected, and include a regression test.
Minimise unrelated refactoring.

New stdlib modules or major additions to existing modules are unlikely to be accepted without prior agreement with the maintainers.

### New features

We generally only accept new feature PRs from recognised contributors: people whose previous contributions and
collaboration are known to the maintainers.
If that doesn't describe you, get a maintainer's agreement before starting feature work.
An open feature request is not, by itself, an invitation to submit an implementation.

## CPython compatibility tests

Prefer an upstream CPython test when it already covers the behavior.
Run `make test-cpython` for the enabled suites and `make test-cases` for focused Monty regressions, including
sandbox-specific behavior.
See the [CPython test vendoring guide](crates/monty-datatest/vendor/cpython/README.md) for adding a suite.

Keep upstream inputs and assertions intact when adapting test setup.
Fix unintended differences in Monty rather than changing the expected result.
Record remaining differences as narrowly scoped Monty-only exclusions with reasons, and remove the exclusions when
Monty supports the behavior.

For pure-Python stdlib modules, prefer [vendoring CPython's source](crates/monty/stdlib/vendor.toml) to porting it.
Fix Monty before patching vendored modules where possible.
Document behavior-changing patches in [`limitations/`](limitations/) and remove patches when they are no longer needed.

## Documentation

Changes to CPython divergences must update the owning page under [`limitations/`](limitations/), including changed
error types and messages.
Only divergences belong there, not migration history or general architecture notes.
Update the [subset overview](docs/limitations/index.md) when the supported language or module set changes.

Public API changes need updates to the relevant guide in [`docs/`](docs/) and the binding or crate reference.
Implementation rationale belongs in crate READMEs or code comments.
Update existing explanations rather than duplicating them.

## Resource-limit checks

Follow the [cooperative-check policy](docs/resource-limits.md#cooperative-checks) when changing native operations.
