# Contributing to Kora Protocol

Thank you for your interest in contributing to Kora. This is an open-source protocol with real-world impact — your contributions help close the trade finance gap for African SMEs. We hold contributions to a high standard because this code handles real money.

---

## Table of Contents

- [Code of Conduct](#code-of-conduct)
- [New Here? Start With Onboarding](#new-here-start-with-onboarding)
- [How to Contribute](#how-to-contribute)
- [Development Setup](#development-setup)
- [Branching Strategy](#branching-strategy)
- [Commit Conventions](#commit-conventions)
- [Pull Request Process](#pull-request-process)
- [Testing Requirements](#testing-requirements)
- [Make Targets](#make-targets)
- [Security Vulnerabilities](#security-vulnerabilities)
- [Style Guide](#style-guide)

---

## Code of Conduct

This project follows the [Contributor Covenant](https://www.contributor-covenant.org/version/2/1/code_of_conduct/). By participating, you agree to uphold a respectful, inclusive environment. Harassment, discrimination, or bad-faith contributions will not be tolerated.

---

## New Here? Start With Onboarding

If this is your first PR to Kora, [`docs/ONBOARDING.md`](docs/ONBOARDING.md)
is the fastest path from clone to merged PR — local setup, how the codebase
is organized, and what "done" looks like for a first contribution. For what
to actually work on, see [`docs/GOOD_FIRST_ISSUES.md`](docs/GOOD_FIRST_ISSUES.md)
or browse issues labeled
[`good first issue`](https://github.com/OpenLedger-Foundation/Kora-Contract/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22).
The rest of this document is the full contributor reference; the onboarding
guide is the short version for getting started.

---

## How to Contribute

There are several ways to contribute:

- **Bug reports** — open a GitHub issue with a clear reproduction case
- **Feature proposals** — open a GitHub discussion before writing code for significant changes
- **Documentation** — improve clarity, fix typos, add examples
- **Contract improvements** — gas optimizations, security hardening, new features
- **Tests** — additional edge cases, fuzz tests, integration scenarios

For anything that changes protocol behavior or storage layout, open a discussion first. Breaking changes to deployed contracts require a migration plan.

---

## Development Setup
### Dev Container (Recommended)

This project includes a pre-configured development container with all required dependencies (Rust, Soroban CLI, Node.js). It does **not** include the `pre-commit` framework, so install it yourself (see step 5 below) if you want the hooks from `.pre-commit-config.yaml` to run on commit.

1. Install [Docker](https://docs.docker.com/get-docker/) and [VS Code](https://code.visualstudio.com/) with the [Dev Containers extension](https://marketplace.visualstudio.com/items?itemName=ms-vscode-remote.remote-containers).
2. Open the repository in VS Code and click "Reopen in Container" when prompted.
3. Wait for the post-create script to install `wasm32-unknown-unknown` and `stellar-cli`.
4. Verify setup: `make build && make test`
5. Install the git hooks (optional, but recommended): `pip install pre-commit && pre-commit install`

### Rust toolchain

The repo pins its Rust toolchain in `rust-toolchain.toml`: channel `1.75.0` with the
`rustfmt` and `clippy` components and the `wasm32-unknown-unknown` target. The dev
container ships Rust, but not necessarily this exact toolchain — `rustup` will fetch the
pinned channel, components, and target automatically the first time you run a `cargo`
command in the repo. To install it ahead of time (or if you are not using the dev
container), run:

```bash
rustup toolchain install 1.75.0 --component rustfmt --component clippy --target wasm32-unknown-unknown
```

```bash
# 1. Fork and clone
git clone https://github.com/your-fork/kora-contract.git
cd kora-contract

# 2. Install toolchain
rustup target add wasm32-unknown-unknown
cargo install stellar-cli --locked

# 3. Build
make build

# 4. Run tests
make test

# 5. Lint
make lint

# 6. Install pre-commit hooks (optional, but recommended)
pip install pre-commit
pre-commit install
```

All of these must pass before opening a PR.

---

## Branching Strategy

| Branch | Purpose |
|--------|---------|
| `main` | Stable, audited code. Protected. |
| `develop` | Integration branch for upcoming releases. |
| `feat/<name>` | New features. Branch from `develop`. |
| `fix/<name>` | Bug fixes. Branch from `develop` (or `main` for hotfixes). |
| `chore/<name>` | Tooling, CI, docs. |

Never push directly to `main` or `develop`. All changes go through pull requests.

---

## Commit Conventions

We follow [Conventional Commits](https://www.conventionalcommits.org/):

```
<type>(<scope>): <short description>

[optional body]

[optional footer]
```

Types: `feat`, `fix`, `docs`, `test`, `refactor`, `chore`, `perf`, `security`

Scopes: `invoice_nft`, `marketplace`, `financing_pool`, `treasury`, `risk_registry`, `access_control`, `shared`, `scripts`, `docs`

Examples:

```
feat(marketplace): add partial funding support with deadline enforcement
fix(financing_pool): correct yield distribution rounding for odd share sizes
security(invoice_nft): add require_auth on set_listed caller
docs(README): add mainnet deployment instructions
```

---

## Testing & Verification

Before opening a pull request, you **must** run the full local verification suite to ensure your changes pass all checks.

### Verification Commands

Run these commands in order from the repository root:

```bash
# 1. Format all code
make fmt

# 2. Lint with clippy (treats warnings as errors)
make lint

# 3. Type-check the workspace
make check

# 4. Build the contracts
make build

# 5. Run all unit and integration tests
make test
```

All of these must pass with no errors or warnings before opening a PR. Two additional
targets are available when you need them:

- `make test-verbose` — same tests as `make test`, with stdout output shown.
- `make check-access-matrix` — verifies the access-control matrix for auth-guarded entry points.

### Optional Tooling: Fuzz Harness and Kani Proofs

These checks are **optional** and require extra tooling beyond the base setup; they are not
part of the required verification suite above.

**Fuzz harness (`contracts/fuzz/`)** — a stable-Rust smoke harness that CI runs, plus a deeper
nightly mode:

```bash
# Stable Rust smoke harness (override iteration count with FUZZ_ITERS)
make fuzz

# Deep fuzzing with nightly Rust + cargo-fuzz
make fuzz-deep FUZZ_TARGET=<contract> FUZZ_RUNS=<n>
```

See [`contracts/fuzz/README.md`](contracts/fuzz/README.md) for targets, tooling requirements,
and how to add a new fuzz target.

**Kani proofs (`contracts/invoice_nft/kani/`)** — formal verification of invoice state
transitions:

```bash
cargo install --locked kani-verifier
cargo kani --package kora-invoice-nft

# Or run a single harness
cargo kani --package kora-invoice-nft --harness verify_only_valid_transitions_forward
```

The same properties are mirrored as ordinary unit tests, so `make test` covers them without
Kani installed.

> **Note:** `make test` runs the workspace tests and then explicitly runs
> `cargo test --manifest-path` for every crate under `contracts/*/Cargo.toml`.
> Contract crates that are not workspace members are therefore still compiled
> and tested, and a failure in any of them makes the target exit non-zero.

### Make Targets

The `Makefile` wraps the commands above (and a few extras) into targets you can run
from the repository root. The most common ones:

| Target | Command | Purpose |
|--------|---------|---------|
| `build` | `make build` | Build all contracts for `wasm32-unknown-unknown`. Run before testing or deploying. |
| `build-optimized` | `make build-optimized` | Build release WASM artifacts with size optimization. Use when preparing a release. |
| `test` | `make test` | Run all unit and integration tests. Run before opening a PR. |
| `test-verbose` | `make test-verbose` | Run all tests with stdout output. Use when debugging a failing test. |
| `fmt` | `make fmt` | Format all code with `cargo fmt`. Run before committing. |
| `lint` | `make lint` | Run `cargo clippy` with `-D warnings`. Run before opening a PR. |
| `check` | `make check` | Type-check the workspace without producing artifacts. Quick sanity check while iterating. |
| `check-access-matrix` | `make check-access-matrix` | Verify the access-control matrix is consistent. Run when touching auth logic. |
| `audit` | `make audit` | Run `cargo audit` against known vulnerabilities. Run periodically or when changing dependencies. |
| `coverage` | `make coverage` | Generate a workspace-wide test coverage report. Use to check coverage before a PR. |
| `coverage-per-contract` | `make coverage-per-contract` | Generate coverage broken down per contract. Use when reviewing a single contract's coverage. |
| `fuzz` | `make fuzz` | Run the fuzz targets for a short session. Use when changing parsing or arithmetic. |
| `fuzz-deep` | `make fuzz-deep` | Run an extended fuzz session. Use before merging security-sensitive changes. |
| `mutants` | `make mutants` | Run mutation testing across the workspace. Use to validate test strength. |
| `mutants-focus-financing-pool` | `make mutants-focus-financing-pool` | Run mutation testing scoped to the financing pool contract. |
| `mutants-focus-treasury` | `make mutants-focus-treasury` | Run mutation testing scoped to the treasury contract. |
| `mutants-baseline` | `make mutants-baseline` | Record a mutation-testing baseline for later comparison. |
| `setup` | `make setup` | Install the required toolchain and targets. Run once after cloning. |
| `sizes` | `make sizes` | Report compiled WASM sizes per contract. Use to catch size regressions. |
| `clean` | `make clean` | Remove build artifacts. Use when a build looks stale. |
| `help` | `make help` | List all available targets with descriptions. |
| `deploy-testnet` | `make deploy-testnet` | Deploy contracts to Stellar testnet. Maintainers only. |
| `deploy-mainnet` | `make deploy-mainnet` | Deploy contracts to Stellar mainnet. Maintainers only. |

### Pre-commit Hooks

A pre-commit configuration is checked in at [`.pre-commit-config.yaml`](.pre-commit-config.yaml). It mirrors the verification commands above — `cargo fmt`, `cargo clippy`, and a fast unit-test subset — so formatting, linting, and unit tests are enforced before a commit is created.

The dev container does not ship with `pre-commit`, so install it once per machine (or per container) and enable the hooks in your clone:

```bash
pip install pre-commit
pre-commit install
```

This registers the `cargo-fmt`, `cargo-clippy`, and `cargo-test-unit` hooks declared in `.pre-commit-config.yaml`. The hooks are declared as `repo: local` hooks, so they invoke the same `cargo` commands used by CI and require no extra toolchain downloads. They can also be run on demand against the whole tree:

```bash
pre-commit run --all-files
```

If a hook must be skipped for an exceptional case — for example a work-in-progress commit that intentionally does not compile yet — use the standard git escape hatch:

```bash
git commit --no-verify
```

`--no-verify` skips **all** hooks, so the skipped checks must be run manually before the branch is pushed.

### Understanding AUDIT FIX Comments

When reviewing code, you may see comments marked with `// AUDIT FIX:` These indicate code changes made in response to audit findings or internal reviews.

**Format:**
```rust
// AUDIT FIX: Brief description of what was changed and why.
```

**Example:**
```rust
// AUDIT FIX: Removed duplicate sme_invoice_counted event — use sme_invoice_count_incremented instead.
```

When you find an audit fix comment:
1. Read the comment to understand the issue that was addressed
2. Verify the fix is still correct and complete
3. If adding new code in response to an audit finding, use the same convention
4. Reference the audit finding ID or GitHub issue if available

### Extending AUDIT FIX Comments

If you discover a bug or security issue and fix it:

1. Add an `// AUDIT FIX:` comment immediately above or within the fixed code
2. Briefly describe what was wrong and how it was fixed
3. In your commit message, reference the GitHub issue (e.g., `Closes #XYZ`)
4. Link to or record the issue in [AUDIT_LOG.md](AUDIT_LOG.md)

### PR Expectations

Every PR must:

- **Pass all checks** — `make fmt`, `make lint`, `make build`, and `make test` with zero failures
- **Include tests** — new features need unit and integration tests; bug fixes need regression tests
- **Be clear and focused** — address one issue or feature per PR
- **Have a complete template** — fill in the PR template completely (Summary, Changes, Testing, Security Considerations, Breaking Changes)
- **Be rebaseable** — use conventional commits; avoid force-pushing after review has started

For PRs that touch storage layout, fee logic, or access control, expect longer review times and requests from two maintainers plus security sign-off.

---

## Changelog Process

We follow [Keep a Changelog](https://keepachangelog.com/en/1.0.0/) format. Every PR that affects user-facing behavior or includes an audit fix must include a CHANGELOG entry.

### Adding Changelog Entries

Edit `CHANGELOG.md` under the `## [Unreleased]` section:

```markdown
## [Unreleased]

### Added
- New features that users should know about

### Fixed
- Bug fixes and audit fixes

### Changed
- Breaking changes or significant behavior modifications

### Deprecated
- Warnings about planned removal of features

### Security
- Security vulnerabilities fixed (or new security features)
```

### Audit Fix Entries

When an audit fix is made, add an entry to the `[Unreleased]` section under **Fixed**:

```markdown
### Fixed
- **Removed duplicate sme_invoice_counted event** — use sme_invoice_count_incremented instead (see AUDIT_LOG.md)
```

Link to [AUDIT_LOG.md](AUDIT_LOG.md) where applicable to track findings across versions.

### Release Process

When cutting a new release:

1. Move all `[Unreleased]` sections to a new version header: `## [X.Y.Z] — YYYY-MM-DD`
2. Retain an empty `## [Unreleased]` section for the next cycle
3. Update all old version links at the bottom of the file
4. Create a git tag: `git tag vX.Y.Z`

---

## Pull Request Process

1. **Branch** from `develop` using the naming convention above.
2. **Write tests** for every change. New features need both unit and integration tests. Bug fixes need a regression test.
3. **Update CHANGELOG.md** if your change affects user-facing behavior or includes an audit fix (see [Changelog Process](#changelog-process)).
4. **Run the full verification suite** locally: see [Testing & Verification](#testing--verification) above.
5. **Open the PR** against `develop`. Fill in the PR template completely.
6. **Request review** from at least one core maintainer.
7. **Address feedback** — do not force-push after review has started; add new commits instead.
8. **Squash on merge** — maintainers will squash your branch into a single clean commit on `develop`.

PRs that touch contract storage layout, fee logic, or access control require review from two maintainers and a security checklist sign-off.

### PR Template

```markdown
## Summary
<!-- What does this PR do? Why? -->

## Changes
<!-- List the files/contracts changed and what changed in each -->

## Testing
<!-- What tests were added or modified? How was this tested? -->

## Security Considerations
<!-- Does this change auth logic, storage, or fee handling? If so, explain. -->

## Breaking Changes
<!-- Does this change any public function signatures or storage keys? -->
```

---

## Testing Requirements

Every PR must maintain or improve test coverage. Specifically:

- **Unit tests** — every public contract function must have at least one happy-path and one failure-path test.
- **Integration tests** — any change to cross-contract interactions must be covered in `contracts/tests/`.
- **Edge cases** — zero amounts, expired timestamps, invalid scores, unauthorized callers, double-initialization.

Run tests with:

```bash
make test          # all tests
make test-verbose  # with stdout output
```

Tests must pass with `cargo clippy -- -D warnings` clean.

---

## Security Vulnerabilities

**Do not open a public GitHub issue for security vulnerabilities.**

Report security issues privately through GitHub's [Private Vulnerability Reporting](https://github.com/OpenLedger-Foundation/Kora-Contract/security/advisories/new) form (GitHub Security Advisory). Do not use the email addresses previously listed here — they are no longer monitored.

A log of past internal audit findings and their resolutions is maintained in [AUDIT_LOG.md](AUDIT_LOG.md).

Include:
- A description of the vulnerability
- Steps to reproduce
- Potential impact
- Suggested fix (if any)

We will acknowledge within 48 hours and aim to patch within 7 days for critical issues.

See [docs/SECURITY.md](docs/SECURITY.md) for the full security policy.

---

## Style Guide

### Rust

- Follow `rustfmt` defaults (`make fmt` enforces this).
- No `unwrap()` in contract code — use `?` with typed errors from `KoraError`.
- No `panic!` in contract code — Soroban panics consume the entire transaction.
- Use `checked_add`, `checked_mul`, etc. for all arithmetic on financial values.
- All public functions must have a doc comment explaining parameters and failure modes.
- Storage keys must be defined in a `DataKey` enum using `#[contracttype]`.
- Events must be emitted via the `kora_shared::events` module — do not publish raw events inline.
- When adding a new `KoraError` variant reference from a contract crate, add the matching
  variant to `enum KoraError` in `contracts/shared/src/errors.rs` in the same change. CI runs
  a consistency check (`cargo run -p kora-xtask --bin check-error-variants`) that fails the
  build if any crate references a `KoraError::Variant` that isn't declared there — run it
  locally before opening a PR if you touch error handling:
  ```bash
  cargo run -p kora-xtask --bin check-error-variants
  ```

### Documentation

- Write in plain English. Avoid jargon where a simpler word works.
- Code examples in docs must be runnable (or clearly marked as pseudocode).
- Keep line length under 100 characters in Markdown files.

---

## Release Process

See [docs/RELEASE.md](docs/RELEASE.md) for the complete release workflow, including:
- Semantic versioning (MAJOR.MINOR.PATCH)
- Building and recording WASM hashes
- Creating git tags and GitHub releases
- Verifying deployed code matches released binaries
- Promoting from testnet to mainnet

**TL;DR:** Version bumps go in `Cargo.toml`, changelog updates go in `CHANGELOG.md`, and WASM hashes are recorded in `releases/vX.Y.Z.hashes`.

---

## Recognition

All contributors are listed in [CONTRIBUTORS.md](CONTRIBUTORS.md). Significant contributions may be recognized with a protocol grant from the Kora Foundation.

---

## Maintainers: Curating Good First Issues

The `good first issue` label is actively curated, not a one-time tag — see
[`docs/GOOD_FIRST_ISSUES.md`](docs/GOOD_FIRST_ISSUES.md) for the sizing rubric,
where candidates come from, and the weekly
[`good-first-issue-curation.yml`](.github/workflows/good-first-issue-curation.yml)
workflow that flags stale or dropped claims and an empty pipeline.

---

*Built for African trade. Open to the world.*
