# Release Process

## 1. Bump Version

Edit `Cargo.toml` to bump the version: the main `version` and every internal crate in `[workspace.dependencies]`.
Keep the internal crates' `=` prefix: each published crate must depend on exactly its own release of the others.

Run

```bash
make lint-rs
```

This will update `Cargo.lock`, sync `package.json`/`package-lock.json` (via `crates/monty-js/build.rs`),
and sync the `pydantic-monty` metapackage's version and its exact pins on
`pydantic-monty-client`/`pydantic-monty-runtime`/`pydantic-monty-js-runtime` (via `crates/monty-python/build.rs`).

## 2. Commit and Push a new branch

```bash
git checkout -b prepare-release-vX.Y.Z
git commit -am "Bump version to vX.Y.Z"
git push --set-upstream origin HEAD
```

## 3. Create Release via GitHub UI

Once the PR is merged, create a release in the GitHub UI with a tag matching the version in `Cargo.toml`.

## 4. CI Handles Publishing

Once the tag is pushed, CI will:

- Build wheels for all platforms
- Publish to PyPI (`pydantic-monty-client` wheels, `pydantic-monty-runtime` wheels, `pydantic-monty-js-runtime`
    wheels, and the `pydantic-monty` metapackage that pins the first two and offers the third as the `js` extra)
- Publish to NPM (`@pydantic/monty` + the platform packages carrying the napi library, the `monty` and `monty-js`
    binaries, and the wasm build)
- Publish the Rust crates to crates.io (`monty`, `monty-types`, `monty-alloc`, `monty-fs`, `monty-heap`, `monty-runtime`,
    `monty-macros`, `monty-proto`, `monty-pool`, `monty-type-checking`, `monty-typeshed`, `monty-regexp`, `monty-ecma`,
    `monty-js-runtime`) via `cargo publish --workspace`

`crates/monty-js/scripts/assemble-packages.mjs` stages the main npm package under `npm/main/`
and adds exact platform `optionalDependencies` there before packing.
The development manifest and lockfile omit these dependencies so version bumps do not need unpublished packages.
CI tests the assembled tarballs, then publishes the platform packages before the main package.

Worker wheels and npm packages include the combined `crates/monty-runtime/LICENSE`.
After a change to the upstream licences or `crates/monty/stdlib/NOTICE`, run `make update-licenses`.
CI checks the licence files in the built runtime wheel and source archives, npm tarballs, and the affected crate archives.

Monitor the workflow at https://github.com/pydantic/monty/actions

## Pre-release Tags

For pre-releases (alpha, beta, rc), use a tag like `v0.0.2-beta.1`:

- PyPI: Published normally
- NPM: Published with `--tag next` (not `latest`)
