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

This project includes a pre-configured development container with all required dependencies (Rust, Soroban CLI, Node.js).

1. Install [Docker](https://docs.docker.com/get-docker/) and [VS Code](https://code.visualstudio.com/) with the [Dev Containers extension](https://marketplace.visualstudio.com/items?itemName=ms-vscode-remote.remote-containers).
2. Open the repository in VS Code and click "Reopen in Container" when prompted.
3. Wait for the post-create script to install `wasm32-unknown-unknown` and `stellar-cli`.
4. Verify setup: `make build && make test`
5. (Optional) Install the pre-commit hooks so the checks run automatically on every commit:

```bash
pip install pre-commit
pre-commit install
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

# 6. (Optional) Install pre-commit hooks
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

# 3. Run all unit and integration tests
cargo test --all
```

All three must pass with no errors or warnings before opening a PR.

### Pre-commit Hooks

A pre-commit configuration is checked in at [`.pre-commit-config.yaml`](.pre-commit-config.yaml). It mirrors the verification commands above — `cargo fmt`, `cargo clippy`, and a fast unit-test subset — so formatting, linting, and unit tests are enforced before a commit is created.

Enable it locally with the [pre-commit](https://pre-commit.com/) framework:

```bash
pip install pre-commit
pre-commit install
```

The hooks are declared as `repo: local` hooks, so they invoke the same `cargo` commands used by CI and require no extra toolchain downloads. They can also be run on demand against the whole tree:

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

- **Pass all checks** — `make fmt`, `make lint`, and `cargo test --all` with zero failures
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
- Breaki

/* … truncated 5792 chars — edit only what you need near the top … */
