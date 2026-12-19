.DEFAULT_GOAL := main

ifeq ($(OS),Windows_NT)
EXE_EXT := .exe
else
EXE_EXT :=
endif

.PHONY: .cargo
.cargo: ## Check that cargo is installed
	@cargo --version || echo 'Please install cargo: https://github.com/rust-lang/cargo'

.PHONY: .uv
.uv: ## Check that uv is installed
	@uv --version || echo 'Please install uv: https://docs.astral.sh/uv/getting-started/installation/'

.PHONY: install-py
install-py: .uv ## Install python dependencies
	# --only-group avoids building the python packages; --inexact preserves builds installed by make dev-py
	uv sync --all-packages --only-group dev --only-group grpc --inexact

.PHONY: install-js
install-js: ## Install JS package dependencies
	cd crates/monty-js && npm install

.PHONY: install
install: .cargo install-py install-js ## Install the package, dependencies, and prek for local development
	cargo check --workspace
	uvx prek install --install-hooks

.PHONY: dev-py
dev-py: dev-py-runtime dev-py-bindings ## Install python packages for development

.PHONY: dev-py-runtime
dev-py-runtime: install-py ## Install the debug workers (`monty` and `monty-js`) for Python development
	uv run maturin develop --uv -m crates/monty-runtime/Cargo.toml
	uv run maturin develop --uv -m crates/monty-js-runtime/Cargo.toml

.PHONY: dev-py-bindings
dev-py-bindings: install-py ## Install debug Python bindings without rebuilding the worker
	uv run maturin develop --uv -m crates/monty-python/Cargo.toml

.PHONY: dev-py-release
dev-py-release: dev-py-runtime-release dev-py-bindings-release ## Install python packages for development with a release build

.PHONY: dev-py-runtime-release
dev-py-runtime-release: install-py ## Install the release worker for Python development
	uv run maturin develop --uv -m crates/monty-runtime/Cargo.toml --release

.PHONY: dev-py-bindings-release
dev-py-bindings-release: install-py ## Install release Python bindings without rebuilding the worker
	uv run maturin develop --uv -m crates/monty-python/Cargo.toml --release

.PHONY: build-js
build-js: install-js ## Build the JS package (napi debug build + TypeScript)
	cd crates/monty-js && npm run build:debug

.PHONY: lint-js
lint-js: install-js ## Lint JS code with oxlint and type-check the tests
	cd crates/monty-js && npm run lint

.PHONY: test-js
test-js: build-js ## Test the JS package (builds the monty and monty-js binaries the workers run)
	cargo build -p monty-runtime -p monty-js-runtime
	cd crates/monty-js && MONTY_BIN="$${CARGO_TARGET_DIR:-../../target}/debug/monty$(EXE_EXT)" MONTY_JS_BIN="$${CARGO_TARGET_DIR:-../../target}/debug/monty-js$(EXE_EXT)" npm test

.PHONY: build-wasm
build-wasm: install-js ## Build the WASI 0.2 worker component (requires the wasm32-wasip1 target)
	cd crates/monty-js && npm run build:wasm && npm run build:ts

WASM_GENERATED_SOURCES := \
	crates/monty-js/ts/worker/component \
	crates/monty-js/ts/worker/componentModules.ts \
	crates/monty-js/ts/worker/loadModule.browser.ts

.PHONY: check-wasm-types
check-wasm-types: build-wasm ## Verify checked-in component declarations and asset loaders match Jco output
	git diff --exit-code -- $(WASM_GENERATED_SOURCES)
	@untracked=$$(git ls-files --others --exclude-standard -- $(WASM_GENERATED_SOURCES)); \
		test -z "$$untracked" || { echo "Untracked generated component files:"; echo "$$untracked"; exit 1; }
	@# the published `dist` has to type-check for a strict consumer, and the
	@# build cannot see that because it compiles from `ts`
	cd crates/monty-js && npm run check:dist-types

.PHONY: test-wasm
test-wasm: install-js ## Test the wasm worker component from node, with no browser
	cd crates/monty-js && npm run build:wasm && npm run build:ts && npm run test:wasm

.PHONY: test-browser
test-browser: install-js ## Browser (Vitest) test of the wasm path in a real headless browser
	cd crates/monty-js && npm run build:wasm && npm run build:ts && npx playwright install chromium && npm run test:browser

.PHONY: dev-py-pgo
dev-py-pgo: install-py ## Install the Python package with a PGO-optimized Monty interpreter
	rustup component add llvm-tools --toolchain stable
	rm -rf target/pgo-wheels
	uv run maturin develop --uv -m crates/monty-runtime/Cargo.toml --pgo
	uv run maturin develop --uv -m crates/monty-python/Cargo.toml --release

.PHONY: format-rs
format-rs:  ## Format Rust code with fmt
	@cargo +nightly fmt --version
	cargo +nightly fmt --all

.PHONY: format-py
format-py: ## Format Python code - WARNING be careful about this command as it may modify code and break tests silently!
	uv run ruff format
	uv run ruff check --fix --fix-only

.PHONY: format-js
format-js: install-js ## Format JS code with prettier
	cd crates/monty-js && npm run format

# tracked markdown, minus the vendored typeshed, the `.macroscope/` config files that only
# look like markdown, and the crate READMEs: rustdoc embeds those and clippy's
# `doc_overindented_list_items` rejects the
# four-space list continuations mdformat-mkdocs writes
MD_FILES := $(shell git ls-files '*.md' ':!:crates/monty-typeshed/**' ':!:.macroscope/**' ':!:crates/*/README*.md')

.PHONY: format-md
format-md: ## Format markdown with mdformat (tables, mkdocs admonitions, frontmatter)
	uv run mdformat $(MD_FILES)

.PHONY: lint-md
lint-md: ## Check markdown formatting with mdformat
	uv run mdformat --check $(MD_FILES)

.PHONY: format
format: format-rs format-py format-js format-md ## Format Rust code, this does not format Python code as we have to be careful with that

.PHONY: lint-rs
lint-rs:  ## Lint Rust code with clippy and import checks
	@cargo clippy --version
	cargo clippy --workspace --tests -p monty-bench --benches -- -D warnings
	cargo clippy --workspace --tests --all-features -- -D warnings
	./scripts/check_imports.py

REFCOUNT_NIGHTLY := nightly-2026-08-31

.PHONY: refcount-nightly
refcount-nightly:
	@echo $(REFCOUNT_NIGHTLY)

.PHONY: lint-refcounts
lint-refcounts: ## Check Monty's reference-count ownership against MIR (requires nightly-2026-08-31)
	@set -eu; \
		mir_dir=$$(mktemp -d); \
		trap 'rm -rf "$$mir_dir"' EXIT; \
		mir="$$mir_dir/monty.mir"; \
		probes="$$mir_dir/probes.mir"; \
		rustc +$(REFCOUNT_NIGHTLY) --edition=2024 --crate-type=lib -Zinline-mir=yes --emit=mir="$$probes" crates/monty-refcount-lint/probes.rs; \
		cargo +$(REFCOUNT_NIGHTLY) rustc -p monty --lib --features memory-model-checks -- -Zmir-include-spans=yes --emit=mir="$$mir"; \
		cargo +$(REFCOUNT_NIGHTLY) run --quiet --release -p monty-refcount-lint -- "$$mir" --probes "$$probes"

.PHONY: clippy-fix
clippy-fix: ## Fix Rust code with clippy
	cargo clippy --workspace --tests -p monty-bench --benches --all-features --fix --allow-dirty

.PHONY: generate-proto
generate-proto: ## Regenerate monty-proto's checked-in code from the .proto schema
	cargo run -p monty-proto --features generate --bin generate-proto
	cargo +nightly fmt -p monty-proto

.PHONY: check-proto
check-proto: generate-proto ## Verify monty-proto's checked-in code matches the .proto schema
	git diff --exit-code crates/monty-proto/src/generated crates/monty-proto/tests/oracle

.PHONY: generate-api-docs
generate-api-docs: ## Generate the Rust API reference into docs/api/rust/ (gitignored) from rustdoc JSON
	@rustdoc-markdown --toolchain > /dev/null || (echo 'Please install rustdoc-markdown and the nightly it needs:'; \
		echo '  cargo install --locked --git https://github.com/pydantic/rustdoc-markdown'; \
		echo '  rustup toolchain install "$$(rustdoc-markdown --toolchain)" --profile minimal'; exit 1)
	rustdoc-markdown --config .rustdoc-markdown.toml

.PHONY: lint-py
lint-py: dev-py-bindings ## Lint Python code with ruff
	uv run ruff format --check
	uv run ruff check
	# Type-check examples without pulling in the worker through the metapackage.
	uv sync --only-group examples --no-install-workspace --inexact
	uv run --no-sync basedpyright
	uv run -m mypy.stubtest pydantic_monty._monty --ignore-disjoint-bases

.PHONY: lint
lint: lint-rs lint-py lint-md ## Lint the code with ruff, clippy and mdformat

.PHONY: test-no-features
test-no-features: ## Run rust tests without any features enabled
	cargo test -p monty -p monty-heap -p monty-fs -p monty-types -p monty-fixture
	cargo run -p monty-datatest

.PHONY: test-memory-model-checks
test-memory-model-checks: ## Run rust tests with memory-model-checks enabled - THIS IS EXTREMELY SLOW, SHOULD MOSTLY BE RUN IN CI OR IF ABSOLUTELY NECESSARY
	cargo test -p monty --features "memory-model-checks test-hooks"
	cargo test -p monty-heap --features "memory-model-checks test-hooks"
	cargo run -p monty-datatest --features memory-model-checks

.PHONY: test-ref-count-return
test-ref-count-return: ## Run rust tests with ref-count-return enabled
	cargo test -p monty --features ref-count-return
	cargo test -p monty-heap --features ref-count-return
	cargo run -p monty-datatest --features ref-count-return
	cargo run -p monty-js-datatest --features ref-count-return

.PHONY: test-cases
test-cases: ## Run Monty's test cases on both interpreters
	cargo run -p monty-datatest

.PHONY: test-js-cases
test-js-cases: ## Run the JavaScript test cases against monty-ecma and Node
	cargo run -p monty-js-datatest

.PHONY: test-cpython
test-cpython: prepare-cpython-tests ## Type-check and run the enabled upstream CPython suites
	# Avoid CPU contention with the type checker while Monty's wall-clock watchdog is active.
	cargo --config profile.dev.package.monty.opt-level=1 run -p monty-datatest --features cpython-tests -- run_test_cases_monty_stdlib --nocapture
	cargo --config profile.dev.package.monty.opt-level=1 run -p monty-datatest --features cpython-tests -- run_test_cases_cpython_stdlib --nocapture
	cargo --config profile.dev.package.monty.opt-level=1 run -p monty-datatest --features cpython-tests -- run_type_check_stdlib --nocapture

.PHONY: prepare-cpython-tests
prepare-cpython-tests: ## Fetch the pinned CPython archive if needed and prepare the upstream test tree
	uv run --no-project scripts/vendor_stdlib.py --prepare-tests

PYDANTIC_SUITE := crates/monty-datatest/vendor/pydantic

.PHONY: prepare-pydantic-tests
prepare-pydantic-tests: ## Prepare the pinned Pydantic reference and patched Monty test trees
	uv run --no-project scripts/vendor_pytest.py

.PHONY: test-pydantic
test-pydantic: prepare-pydantic-tests ## Run the enabled upstream Pydantic cases on Monty and stock pytest
	PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 uv run --isolated --no-project --python 3.14 --with pytest==9.0.3 --with pydantic==2.14.4 --with dirty-equals==0.11 python -I -B $(PYDANTIC_SUITE)/run_reference.py
	cargo run --locked -p monty-runtime -- --mount "$(CURDIR)/$(PYDANTIC_SUITE)/work/site::/suite::ro" --mount "$(CURDIR)/$(PYDANTIC_SUITE)/work/collection::/collection::ro" --cwd /suite --max-feed-duration 5 --max-memory 64MB $(PYDANTIC_SUITE)/run_monty.py

.PHONY: miri
miri: ## Run library inline tests under miri (particularly relevant for heap.rs)
	cargo +nightly miri test -p monty --lib
	cargo +nightly miri test -p monty-heap

.PHONY: miri-test-cases
miri-test-cases: ## Run library inline tests under miri (particularly relevant for heap.rs)
	MIRIFLAGS=-Zmiri-disable-isolation cargo +nightly miri run -p monty-datatest -- run_test_cases_monty

.PHONY: test-type-checking
test-type-checking: ## Run rust tests on monty-type-checking
	cargo test -p monty-type-checking -p monty-typeshed

.PHONY: test-subprocess
test-subprocess: ## Run subprocess protocol, worker-mode, and worker-pool tests
	cargo build -p monty-runtime
	cargo test -p monty-proto -p monty-runtime -p monty-pool --features monty-pool/telemetry

.PHONY: test-restore-policy
test-restore-policy: ## Verify snapshot limits with tracker, protocol, and real-process regressions
	cargo build -p monty-runtime
	cargo test -p monty-types --test resource_limits
	cargo test -p monty-proto --features worker-python --test dispatch restore_caps_idle_and_suspended_resource_limits
	cargo test -p monty-pool --features telemetry --test pool_test restored_session_cannot_raise_the_destination_memory_budget
	cargo test -p monty-pool --features telemetry --test pool_test a_load_reply_cannot_loosen_the_feed_backstop

.PHONY: pytest
pytest: ## Run Python tests with pytest
	uv run --package pydantic-monty-client --only-dev pytest crates/monty-python/tests

.PHONY: test-py
test-py: dev-py pytest ## Build the python package (debug profile) and run tests
	cargo test -p pydantic-monty-client --lib

.PHONY: test-docs
test-docs: dev-py ## Test docs examples only (docs/, README.md, crates/monty-python/README.md)
	uv run --package pydantic-monty-client --only-dev pytest crates/monty-python/tests/test_readme_examples.py
	cargo test --doc --workspace

.PHONY: docs
docs: generate-api-docs ## Build the docs site from docs/ and mkdocs.yml
	uv run --group docs mkdocs build --strict

.PHONY: docs-serve
docs-serve: generate-api-docs ## Serve the docs site locally with live reload
	uv run --group docs mkdocs serve

.PHONY: docs-dev
docs-dev: generate-api-docs ## Preview this checkout in a sibling pydantic/unified-docs checkout (../unified-docs)
	pnpm --dir ../unified-docs docs:dev --library monty --source $(CURDIR)

.PHONY: test
test: test-memory-model-checks test-ref-count-return test-no-features test-type-checking test-subprocess test-py miri ## Run rust tests

.PHONY: testcov
testcov: ## Run Rust tests with coverage, print table, and generate HTML report
	@cargo llvm-cov --version > /dev/null 2>&1 || echo 'Please run: `cargo install cargo-llvm-cov`'
	cargo llvm-cov clean --workspace
	echo "coverage for `make test-no-features`"
	cargo llvm-cov --no-report -p monty -p monty-heap -p monty-fs -p monty-types
	cargo llvm-cov run --no-report -p monty-datatest
	echo "coverage for `make test-memory-model-checks`"
	cargo llvm-cov --no-report -p monty -p monty-heap --features memory-model-checks,test-hooks
	cargo llvm-cov run --no-report -p monty-datatest --features memory-model-checks
	echo "coverage for `make test-ref-count-return`"
	cargo llvm-cov --no-report -p monty -p monty-heap --features ref-count-return
	cargo llvm-cov run --no-report -p monty-datatest --features ref-count-return
	echo "coverage for the type checker and proc macros"
	cargo llvm-cov --no-report -p monty-type-checking -p monty-typeshed -p monty-macros
	echo "Generating reports:"
	cargo llvm-cov report --ignore-filename-regex '(tests/|test_cases/|/tests\.rs$$)'
	cargo llvm-cov report --html --ignore-filename-regex '(tests/|test_cases/|/tests\.rs$$)'
	@echo ""
	@echo "HTML report: $${CARGO_TARGET_DIR:-target}/llvm-cov/html/index.html"

.PHONY: complete-tests
complete-tests: ## Fill in incomplete test expectations using CPython
	uv run scripts/complete_tests.py

.PHONY: generate-unicode-type
generate-unicode-type: ## Regenerate the str character-property tables from the current CPython
	uv run scripts/gen_unicode_type.py

.PHONY: vendor-stdlib
vendor-stdlib: ## Download the CPython stdlib modules listed in crates/monty/stdlib/vendor.toml
	uv run scripts/vendor_stdlib.py
	$(MAKE) update-licenses

.PHONY: check-stdlib
check-stdlib: ## Verify the vendored CPython stdlib modules match the pinned CPython release
	uv run scripts/vendor_stdlib.py --check

.PHONY: check-stdlib-patches
check-stdlib-patches: ## Fail if a vendored CPython module passes its test case without its patches
	uv run scripts/vendor_stdlib.py --check-patches

.PHONY: stdlib-candidates
stdlib-candidates: ## Report which CPython stdlib modules Monty can load, the first blocker of each, and every syntax blocker
	cargo build --release -p monty-runtime --bin monty
	uv run scripts/stdlib_candidates.py

.PHONY: check-unicode-type
check-unicode-type: generate-unicode-type ## Verify the checked-in str character-property tables match the current CPython
	git diff --exit-code crates/monty/src/types/unicode_type_data.rs

.PHONY: generate-type-check-warm-up
generate-type-check-warm-up: ## Regenerate the type checker's warm-up snippet from the vendored builtins stub
	uv run scripts/gen_type_check_warm_up.py

.PHONY: check-type-check-warm-up
check-type-check-warm-up: generate-type-check-warm-up ## Verify the checked-in type checker warm-up snippet matches the vendored stubs
	git diff --exit-code crates/monty-type-checking/src/warm_up.py

.PHONY: update-typeshed
update-typeshed: ## Update vendored typeshed from the pinned upstream commit and patches
	uv run scripts/vendor_typeshed.py
	uv run scripts/gen_type_check_warm_up.py
	$(MAKE) update-licenses

.PHONY: check-typeshed
check-typeshed: ## Verify vendored typeshed matches the pinned commit and patches
	uv run scripts/vendor_typeshed.py --check

.PHONY: update-licenses
update-licenses: ## Regenerate the crate and worker licence files from their sources
	uv run scripts/check_licenses.py --write

.PHONY: check-publish
check-publish: ## Package and verify-build every publishable crate as `cargo publish` would, without uploading
	uv run scripts/check_licenses.py
	cargo publish --workspace --dry-run
	uv run scripts/check_licenses.py --crates "$(or $(CARGO_TARGET_DIR),target)/package/tmp-crate"

.PHONY: bench
bench: ## Run benchmarks
	cargo bench -p monty-bench --bench main

.PHONY: bench-pool
bench-pool: ## Run subprocess pool benchmarks (spawn, checkout, wire round-trips)
	cargo build -p monty-runtime --release
	MONTY_TEST_BIN=$(CURDIR)/target/release/monty cargo bench -p monty-bench --bench pool

.PHONY: bench-decode
bench-decode: ## Run worker-frame protobuf decode benchmarks
	cargo bench -p monty-bench --bench decode

.PHONY: dev-bench
dev-bench: ## Run benchmarks to test with dev profile
	cargo bench --profile dev -p monty-bench --bench main -- --test

.PHONY: profile
profile: ## Profile the code with pprof and generate flamegraphs
	cargo bench -p monty-bench --bench main --profile profiling -- --profile-time=10
	uv run scripts/flamegraph_to_text.py

.PHONY: type-sizes
type-sizes: ## Write type sizes for the crate to ./type-sizes.txt (requires nightly and top-type-sizes)
	RUSTFLAGS="-Zprint-type-sizes" cargo +nightly build -j1 2>&1 | top-type-sizes -f '^monty.*' > type-sizes.txt
	@echo "Type sizes written to ./type-sizes.txt"

.PHONY: fuzz-string_input_panic
fuzz-string_input_panic: ## Run the `string_input_panic` fuzz target
	cargo +nightly fuzz run --fuzz-dir crates/fuzz string_input_panic

.PHONY: fuzz-tokens_input_panic
fuzz-tokens_input_panic: ## Run the `tokens_input_panic` fuzz target (structured token input)
	cargo +nightly fuzz run --fuzz-dir crates/fuzz tokens_input_panic

.PHONY: main
main: lint test-memory-model-checks test-subprocess test-py ## run linting and the most important tests

# (must stay last!)
.PHONY: help
help: ## Show this help (usage: make help)
	@echo "Usage: make [recipe]"
	@echo "Recipes:"
	@awk '/^[a-zA-Z0-9_-]+:.*?##/ { \
	    helpMessage = match($$0, /## (.*)/); \
	        if (helpMessage) { \
	            recipe = $$1; \
	            sub(/:/, "", recipe); \
	            printf "  \033[36mmake %-20s\033[0m %s\n", recipe, substr($$0, RSTART + 3, RLENGTH); \
	    } \
	}' $(MAKEFILE_LIST)
