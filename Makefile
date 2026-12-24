# =============================================================================
# Kora Protocol — Makefile
# =============================================================================

.PHONY: build test clean fmt lint check check-access-matrix audit coverage coverage-per-contract deploy-testnet deploy-mainnet fuzz fuzz-deep help build-optimized test-verbose setup sizes hooks

WASM_TARGET := wasm32-unknown-unknown
CONTRACTS   := access_control invoice_nft marketplace financing_pool treasury risk_registry price_oracle tranche dispute_resolution dispute_escrow governance governance_voting parameter_registry debtor_attestation secondary_market referral_rewards verifier_nomination fractionalizer vesting
COVERAGE_MIN ?= 95

# Per-contract coverage floors (issue #683).
#
# A workspace-wide aggregate can let one well-tested contract mask a poorly
# tested one, so each contract crate gets its own explicit minimum. Floors are
# set at (or just below) current levels and ratcheted up via follow-ups; they
# layer on top of the workspace-wide COVERAGE_MIN and D89's coverage-delta gate.
#
# Per-contract exceptions (thin wrapper / less testable surface area):
#   access_control  — thin role/permission wrapper, lower floor documented here.
#   risk_registry   — thin registry wrapper, lower floor documented here.
# Override any floor on the command line, e.g. COVERAGE_MIN_TREASURY=90.
COVERAGE_MIN_ACCESS_CONTROL   ?= 85
COVERAGE_MIN_INVOICE_NFT      ?= 95
COVERAGE_MIN_MARKETPLACE      ?= 95
COVERAGE_MIN_FINANCING_POOL   ?= 95
COVERAGE_MIN_TREASURY         ?= 95
COVERAGE_MIN_RISK_REGISTRY    ?= 85

# Fuzzing knobs (see contracts/fuzz/README.md)
FUZZ_ITERS  ?= 10000
FUZZ_TARGET ?= marketplace
FUZZ_RUNS   ?= 1000000

# ── Help ──────────────────────────────────────────────────────────────────────

help:
	@echo "Kora Protocol — Available Targets:"
	@echo ""
	@echo "Build targets:"
	@echo "  build                Build all contracts for wasm32-unknown-unknown"
	@echo "  build-optimized      Build and optimize all WASM contracts"
	@echo ""
	@echo "Test targets:"
	@echo "  test                 Run all tests (unit and integration)"
	@echo "  test-verbose         Run tests with output capture disabled"
	@echo "  fuzz                 Run deterministic fuzz tests with seed corpus"
	@echo "  fuzz-deep            Run libFuzzer deep fuzz testing (nightly required)"
	@echo "  coverage             Run code coverage analysis (requires cargo-tarpaulin)"
	@echo "  coverage-per-contract  Enforce per-contract coverage floors (issue #683)"
	@echo ""
	@echo "Code quality targets:"
	@echo "  fmt                  Format all Rust code using cargo fmt"
	@echo "  lint                 Run clippy linter with strict warnings-as-errors"
	@echo "  check                Run cargo check on all packages"
	@echo "  check-access-matrix  Verify entrypoint auth matches docs/ACCESS_MATRIX.md"
	@echo "  audit                Run cargo-deny and cargo-audit for supply chain security"
	@echo ""
	@echo "Deployment targets:"
	@echo "  deploy-testnet       Build optimized and deploy to Stellar testnet"
	@echo "  deploy-mainnet       Build optimized and deploy to Stellar mainnet (confirmation required)"
	@echo ""
	@echo "Utility targets:"
	@echo "  setup                Install Rust target and required tools"
	@echo "  hooks                Install and enable the pre-commit hooks (.pre-commit-config.yaml)"
	@echo "  sizes                Display WASM artifact sizes for all contracts"
	@echo "  clean                Remove all build artifacts"
	@echo "  help                 Display this help message"
	@echo ""
	@echo "Usage: make <target> [VARIABLE=value ...]"
	@echo ""
	@echo "Examples:"
	@echo "  make test"
	@echo "  make fuzz FUZZ_ITERS=50000"
	@echo "  make coverage COVERAGE_MIN=85"
	@echo "  make coverage-per-contract COVERAGE_MIN_TREASURY=90"

# ── Build ─────────────────────────────────────────────────────────────────────

build:
	cargo build --target $(WASM_TARGET) --release $(foreach c,$(CONTRACTS),-p kora-$(subst _,-,$(c)))

build-optimized: build
	@for c in $(CONTRACTS); do \
		wasm="target/$(WASM_TARGET)/release/kora_$${c}.wasm"; \
		if [ -f "$$wasm" ]; then \
			stellar contract optimize --wasm "$$wasm"; \
			echo "Optimized: $$wasm"; \
		fi; \
	done

# ── Test ──────────────────────────────────────────────────────────────────────

# Run the workspace test suite, then explicitly run every contract crate under
# contracts/*/Cargo.toml. Several contract crates are not workspace members, so
# `cargo test --all` alone silently skips them (issue #1325). Failures are
# aggregated so the target exits non-zero if any crate fails, and a summary
# names every contract crate that was not covered.
test:
	@failed=0; \
	tested=""; \
	echo "==> Running workspace tests (cargo test --all)"; \
	cargo test --all || failed=1; \
	for manifest in contracts/*/Cargo.toml; do \
		[ -f "$$manifest" ] || continue; \
		crate=$$(basename $$(dirname "$$manifest")); \
		echo "==> Testing contract crate: $$crate ($$manifest)"; \
		if cargo test --manifest-path "$$manifest"; then \
			tested="$$tested $$crate"; \
		else \
			echo "  $$crate: FAILED"; \
			tested="$$tested $$crate"; \
			failed=1; \
		fi; \
	done; \
	echo "==> Contract crate test summary:"; \
	untested=""; \
	for manifest in contracts/*/Cargo.toml; do \
		[ -f "$$manifest" ] || continue; \
		crate=$$(basename $$(dirname "$$manifest")); \
		case " $$tested " in \
			*" $$crate "*) echo "  [tested]   $$crate" ;; \
			*) echo "  [SKIPPED]  $$crate"; untested="$$untested $$crate" ;; \
		esac; \
	done; \
	if [ -n "$$untested" ]; then \
		echo "WARNING: contract crates not tested:$$untested"; \
	fi; \
	if [ "$$failed" -ne 0 ]; then \
		echo "Test run FAILED — see failures above"; \
		exit 1; \
	fi; \
	echo "All contract crates tested successfully"

test-verbose:
	@failed=0; \
	tested=""; \
	echo "==> Running workspace tests (cargo test --all -- --nocapture)"; \
	cargo test --all -- --nocapture || failed=1; \
	for manifest in contracts/*/Cargo.toml; do \
		[ -f "$$manifest" ] || continue; \
		crate=$$(basename $$(dirname "$$manifest")); \
		echo "==> Testing contract crate: $$crate ($$manifest)"; \
		if cargo test --manifest-path "$$manifest" -- --nocapture; then \
			tested="$$tested $$crate"; \
		else \
			echo "  $$crate: FAILED"; \
			tested="$$tested $$crate"; \
			failed=1; \
		fi; \
	done; \
	echo "==> Contract crate test summary:"; \
	untested=""; \
	for manifest in contracts/*/Cargo.toml; do \
		[ -f "$$manifest" ] || continue; \
		crate=$$(basename $$(dirname "$$manifest")); \
		case " $$tested " in \
			*" $$crate "*) echo "  [tested]   $$crate" ;; \
			*) echo "  [SKIPPED]  $$crate"; untested="$$untested $$crate" ;; \
		esac; \
	done; \
	if [ -n "$$untested" ]; then \
		echo "WARNING: contract crates not tested:$$untested"; \
	fi; \
	if [ "$$failed" -ne 0 ]; then \
		echo "Test run FAILED — see failures above"; \
		exit 1; \
	fi; \
	echo "All contract crates tested successfully"

# ── Code Quality ──────────────────────────────────────────────────────────────

fmt:
	cargo fmt --all

lint:
	cargo clippy --all --all-targets -- -D warnings

check:
	cargo check --all

# Verify every contract entrypoint's authorization matches docs/ACCESS_MATRIX.md
# (single source of truth; the checker parses the markdown — no hardcoded copy).
check-access-matrix:
	cargo run -p kora-xtask --bin check_access_matrix

# ── Fuzz ──────────────────────────────────────────────────────────────────────

# Deterministic smoke harness on stable Rust: FUZZ_ITERS seeded iterations per
# contract plus the checked-in seed corpus. This is the CI fuzz check.
#   make fuzz FUZZ_ITERS=50000
fuzz:
	FUZZ_ITERS=$(FUZZ_ITERS) cargo test -p kora-fuzz --test smoke -- --ignored --nocapture

# libFuzzer deep run for one target. Needs nightly + `cargo install cargo-fuzz`.
#   make fuzz-deep FUZZ_TARGET=marketplace FUZZ_RUNS=5000000
fuzz-deep:
	cd contracts/fuzz/fuzz && cargo +nightly fuzz run fuzz_$(FUZZ_TARGET) -- -runs=$(FUZZ_RUNS)

# ── Mutation Testing (Issue #681) ──────────────────────────────────────────────
#
# Mutation testing evaluates test suite strength by introducing small code changes
# and verifying if tests detect them. Line coverage measures whether code ran during
# tests, but mutation testing verifies tests would actually catch a bug.
#
# Requires: cargo install cargo-mutants
#
# Usage:
#   make mutants              - Run mutation testing on entire workspace
#   make mutants TIMEOUT=60   - Run with custom timeout (seconds)
#   make mutants-json         - Generate JSON baseline report
#   make mutants-html         - Generate HTML report

MUTANTS_TIMEOUT ?= 120

mutants:
	@command -v cargo-mutants >/dev/null 2>&1 || { \
		echo "Error: cargo-mutants not found. Install with: cargo install cargo-mutants"; \
		exit 1; \
	}
	@echo "Running mutation testing with $(MUTANTS_TIMEOUT)s timeout..."
	cargo mutants --timeout $(MUTANTS_TIMEOUT) -j 4

mutants-json: mutants
	@echo "Mutation test results available in: mutants.out/"

mutants-html: mutants
	@echo "Generating HTML report..."
	@ls -la mutants.out/ 2>/dev/null || echo "No mutation output directory found"

mutants-focus-financing-pool:
	@command -v cargo-mutants >/dev/null 2>&1 || { \
		echo "Error: cargo-mutants not found. Install with: cargo install cargo-mutants"; \
		exit 1; \
	}
	@echo "Running mutation testing on financing_pool contract..."
	cargo mutants --timeout $(MUTANTS_TIMEOUT) -p kora-financing-pool -j 4

mutants-focus-treasury:
	@command -v cargo-mutants >/dev/null 2>&1 || { \
		echo "Error: cargo-mutants not found. Install with: cargo install cargo-mutants"; \
		exit 1; \
	}
	@echo "Running mutation testing on treasury contract..."
	cargo mutants --timeout $(MUTANTS_TIMEOUT) -p kora-treasury -j 4

mutants-baseline:
	@echo "Generating baseline mutation kill-rate report..."
	@echo "See: https://docs.rs/cargo-mutants/latest/cargo_mutants/"
	cargo mutants --baseline=tests --timeout $(MUTANTS_TIMEOUT) -j 4 2>&1 | tee mutants-baseline.log

# ── Audit ─────────────────────────────────────────────────────────────────────
#
# Run locally to replicate the `supply-chain-audit` CI gate (issue #609).
# Requires:  cargo install cargo-deny --locked --version 0.14.24
#            cargo install cargo-audit --locked --version 0.21.0
# Exception process: see deny.toml and docs/INCIDENT_RESPONSE.md §7b.

audit:
	cargo deny check
	cargo audit --deny warnings

coverage:
	@echo "Running coverage analysis (threshold: $(COVERAGE_MIN)%)..."
	cargo tarpaulin --all --timeout 300 --out Stdout | tee /tmp/coverage.txt
	@coverage=$$(grep -oP 'Coverage: \K[0-9.]+' /tmp/coverage.txt | head -1); \
	if [ -z "$$coverage" ]; then \
		echo "Error: Could not parse coverage percentage"; \
		exit 1; \
	fi; \
	if (( $$(echo "$$coverage < $(COVERAGE_MIN)" | bc -l) )); then \
		echo "Coverage $$coverage% is below threshold of $(COVERAGE_MIN)%"; \
		exit 1; \
	else \
		echo "Coverage $$coverage% meets threshold of $(COVERAGE_MIN)%"; \
	fi

# ── Per-Contract Coverage Enforcement (Issue #683) ─────────────────────────────
#
# Enforces an explicit minimum coverage floor per contract crate so a single
# well-tested contract cannot mask a poorly-tested one in the workspace-wide
# aggregate. Runs on top of `make coverage` (workspace floor) and D89's
# coverage-delta gate. Fails the build if any contract falls below its floor.
#
#   make coverage-per-contract
#   make coverage-per-contract COVERAGE_MIN_TREASURY=90
coverage-per-contract:
	@echo "Enforcing per-contract coverage floors (issue #683)..."
	@failed=0; \
	for c in $(CONTRACTS); do \
		pkg="kora-$$(echo $$c | tr '_' '-')"; \
		var="COVERAGE_MIN_$$(echo $$c | tr '[:lower:]' '[:upper:]')"; \
		floor=$$(eval echo \$$$$var); \
		out="/tmp/coverage_$$c.txt"; \
		cargo tarpaulin -p "$$pkg" --timeout 300 --out Stdout > "$$out" 2>&1; \
		cov=$$(grep -oP 'Coverage: \K[0-9.]+' "$$out" | head -1); \
		if [ -z "$$cov" ]; then \
			echo "  $$c: ERROR — could not parse coverage"; \
			failed=1; \
			continue; \
		fi; \
		if (( $$(echo "$$cov < $$floor" | bc -l) )); then \
			echo "  $$c: $$cov% < floor $$floor%  FAIL"; \
			failed=1; \
		else \
			echo "  $$c: $$cov% >= floor $$floor%  OK"; \
		fi; \
	done; \
	if [ "$$failed" -ne 0 ]; then \
		echo "Per-contract coverage gate failed (issue #683)"; \
		exit 1; \
	fi; \
	echo "All contracts meet their coverage floors"

# ── Clean ─────────────────────────────────────────────────────────────────────

clean:
	cargo clean

# ── Deploy ────────────────────────────────────────────────────────────────────

deploy-testnet: build-optimized
	bash scripts/deploy.sh testnet

deploy-mainnet: build-optimized
	@echo "WARNING: Deploying to MAINNET. Press Ctrl+C to abort, Enter to continue."
	@read _
	bash scripts/deploy.sh mainnet

# ── Helpers ───────────────────────────────────────────────────────────────────

setup:
	rustup target add $(WASM_TARGET)
	cargo install stellar-cli --locked

# Install and enable the git hooks declared in .pre-commit-config.yaml.
# Requires the `pre-commit` CLI (pipx install pre-commit / pip install pre-commit).
hooks:
	@command -v pre-commit >/dev/null 2>&1 || { \
		echo "Error: pre-commit not found. Install with: pipx install pre-commit (or pip install pre-commit)"; \
		exit 1; \
	}
	pre-commit install
	@echo "Pre-commit hooks installed. Run 'pre-commit run --all-files' to check the whole repo."

sizes: build
	@echo "WASM sizes:"
	@for c in $(CONTRACTS); do \
		wasm="target/$(WASM_TARGET)/release/kora_$${c}.wasm"; \
		if [ -f "$$wasm" ]; then \
			printf "  %-25s %s\n" "$$c" "$$(du -sh $$wasm | cut -f1)"; \
		fi; \
	done
