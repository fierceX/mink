.PHONY: build check test clippy feature-matrix test-surface-exhaustive bench bench-quick regression-mock regression-client regression-api regression-all coverage coverage-core coverage-core-real coverage-with-ignored clean \
        pip-build pip-wheel pip-install pip-publish pip-clean

CORE_COVERAGE_IGNORE := (main\.rs|tui/|ui/|tools/(web|search|bash)\.rs|tools/runner(\.rs|/.*)|tools/file(\.rs|/.*)|llm/(client|transport)\.rs|sse/toolcall\.rs|session/compaction(\.rs|/.*)|config\.rs|prompt\.rs|assets\.rs|context\.rs|errors\.rs|events\.rs|session/(paths|init)\.rs|regression\.rs|agent/(orchestrator|prefix|compactor|sub_coordinator|sub_executor)\.rs|.*_tests(\.rs|/.*))
CORE_COVERAGE_REAL_IGNORE := (.*_tests(\.rs|/.*)|crates/mink-cli/src/tui/tests/.*|crates/[^/]+/tests/.*|regression(\.rs|/.*)|build\.rs)

build:
	cargo build --release

check:
	cargo check

test: check
	cargo test

clippy:
	cargo clippy --all-targets --all-features -- -D warnings

bench:
	./scripts/bench-runtime.sh

bench-quick:
	./scripts/bench-runtime.sh --quick

.PHONY: bench-check
bench-check:
	python3 scripts/test_runtime_bench.py

feature-matrix:
	cargo check -p mink-peer --no-default-features
	cargo check -p mink-peer --features lan
	cargo check -p mink-peer --features relay
	cargo check -p mink-peer --all-features
	cargo check -p mink-relay --all-targets
	@cargo tree -p mink-server -e normal --depth 1 | grep -q "mink-peer " || { echo "default mink-server must include peer-lan"; exit 1; }
	cargo check -p mink-server --no-default-features --features web-api
	cargo check -p mink-server --no-default-features --features peer-lan
	cargo check -p mink-server --no-default-features --features peer-relay
	cargo check -p mink-server --no-default-features --features "peer-lan peer-relay"
	cargo check -p mink-dag --all-targets
	cargo check -p mink-dag --no-default-features --all-targets
	cargo check -p mink-core --no-default-features --features runtime
	cargo check -p mink-rim
	cargo check -p mink-goal
	cargo check -p mink-mcp
	cargo check -p mink-mcp --no-default-features --features streamable-http
	cargo check -p mink-mcp --all-features
	cargo check -p mink-trace
	cargo check -p mink-server --no-default-features
	cargo check -p mink-server --no-default-features --features mcp-http
	cargo check -p mink-core --no-default-features --features sdk-bin --bin mink-core
	cargo check -p mink-core --no-default-features --features "sdk-bin python-sandbox" --bin mink-core
	cargo test -p mink-cli --all-features
	@cargo tree -p mink-core --no-default-features --features runtime -e normal > /tmp/mink-core-runtime-tree.txt; \
	if grep -E 'ratatui|crossterm|rustyline|unicode-width|mink-goal|mink-rim|mink-mcp|mink-trace|rmcp' /tmp/mink-core-runtime-tree.txt; then \
		echo "mink-core runtime dependency tree must not include terminal UI/rendering, goal, rim, mcp, or trace crates"; \
		exit 1; \
	fi
	@cargo tree -p mink-core --no-default-features --features sdk-bin -e normal > /tmp/mink-core-sdk-bin-tree.txt; \
	if grep -E 'ratatui|crossterm|rustyline|unicode-width|mink-goal|mink-rim|mink-mcp|mink-trace|rmcp' /tmp/mink-core-sdk-bin-tree.txt; then \
		echo "mink-core sdk-bin dependency tree must not include terminal UI/rendering, goal, rim, mcp, or trace crates"; \
		exit 1; \
	fi
	@cargo tree -p mink-mcp --no-default-features --features streamable-http -e normal > /tmp/mink-mcp-http-tree.txt; \
	if grep -E 'process-wrap|schemars' /tmp/mink-mcp-http-tree.txt; then \
		echo "mink-mcp streamable-http dependency tree must not include process-wrap or schemars"; \
		exit 1; \
	fi
	@cargo tree -p mink-cli -e normal > /tmp/mink-cli-default-tree.txt; \
	if grep -E 'wasmtime' /tmp/mink-cli-default-tree.txt; then \
		echo "default mink-cli dependency tree must not include python-sandbox (wasmtime)"; \
		exit 1; \
	fi

# Explicit slow lane. CI may split the exhaustive mask space with
# MINK_SURFACE_SHARD=INDEX/COUNT while the local target checks it in one run.
test-surface-exhaustive:
	cargo test -p mink-core --all-features every_compiled_surface_preserves_combination_invariants_exhaustively -- --ignored

regression-mock:
	cargo test regression:: -- --nocapture

regression-client:
	cargo test llm::client::tests:: -- --ignored --nocapture
	cargo test builtin_http_retry_uses_exactly_three_requests -- --ignored --nocapture
	cargo test -p mink-core --features slow-tests summary_outage_endurance_long_run_300_rounds -- --nocapture

regression-api:
	MINK_REAL_API=1 cargo test regression::real_deepseek_api_smoke_streams_response -- --ignored --nocapture

regression-all: regression-mock regression-client test clippy

# Full workspace coverage: all targets/features with no source exclusions.
coverage:
	@if command -v cargo-llvm-cov >/dev/null 2>&1; then \
		cargo llvm-cov --all-targets --all-features; \
	else \
		echo "cargo-llvm-cov is not installed. Install with: cargo install cargo-llvm-cov"; \
		exit 1; \
	fi

# Focused 90% gate for the maintained subset below; this is not a whole-core
# coverage claim. Use `make coverage` to include orchestration, tools and IO.
coverage-core:
	@if command -v cargo-llvm-cov >/dev/null 2>&1; then \
		cargo llvm-cov --all-targets --all-features --ignore-filename-regex '$(CORE_COVERAGE_IGNORE)' --fail-under-lines 90; \
	else \
		echo "cargo-llvm-cov is not installed. Install with: cargo install cargo-llvm-cov"; \
		exit 1; \
	fi

# Whole-core production coverage report (excludes only test files and build scripts).
coverage-core-real:
	@if command -v cargo-llvm-cov >/dev/null 2>&1; then \
		cargo llvm-cov --all-targets --all-features --ignore-filename-regex '$(CORE_COVERAGE_REAL_IGNORE)'; \
	else \
		echo "cargo-llvm-cov is not installed. Install with: cargo install cargo-llvm-cov"; \
		exit 1; \
	fi

coverage-with-ignored:
	@if command -v cargo-llvm-cov >/dev/null 2>&1; then \
		cargo llvm-cov --all-targets --all-features -- --include-ignored; \
	else \
		echo "cargo-llvm-cov is not installed. Install with: cargo install cargo-llvm-cov"; \
		exit 1; \
	fi

clean:
	cargo clean

# ── pip / wheel targets ──────────────────────────────────────────────

pip-build:
	python scripts/build_wheel.py
	@echo "── Wheel(s) built ──"
	ls -lh dist/

pip-install: pip-build
	python -m pip install --force-reinstall dist/*.whl

pip-wheel:
	MINK_SDK_SKIP_BUILD=1 python scripts/build_wheel.py

pip-publish:
	twine upload dist/*

pip-clean:
	rm -rf mink_agent/_binary dist *.egg-info build

.PHONY: docs-check docs-site docs-examples
docs-check:
	node scripts/docs-site.mjs

docs-site:
	node scripts/docs-site.mjs --build

docs-examples:
	python3 scripts/check-doc-examples.py
	cargo check -p mink-core --examples --all-features
	cargo check -p mink-goal --examples
	cargo check -p mink-rim --examples

.PHONY: docs-browser
docs-browser:
	node scripts/test-home.mjs
