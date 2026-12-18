# Contributor Onboarding Guide

This guide walks a new contributor from zero to a merged first pull request. It
was validated by actually following it end-to-end on a clean checkout (see
[Known Current Blockers](#known-current-blockers) for what that run found and
fixed, and what's still open).

If you're looking for something to work on rather than how to set up, skip to
[`GOOD_FIRST_ISSUES.md`](GOOD_FIRST_ISSUES.md).

---

## 1. Local Setup

### Prerequisites

- [Rust](https://www.rust-lang.org/tools/install) — installed via `rustup`,
  **not** your OS package manager. The repo pins an exact toolchain in
  [`rust-toolchain.toml`](../rust-toolchain.toml); `rustup` will install and
  switch to it automatically the first time you run `cargo` in this directory.
- [stellar CLI](https://developers.stellar.org/docs/tools/stellar-cli) — only
  needed for `make build-optimized` / `make deploy-testnet`. Skip it if you're
  just building and testing.
- Docker + VS Code with the Dev Containers extension — optional, but the
  fastest path if you don't want to manage Rust versions yourself. See
  [`CONTRIBUTING.md` § Development Setup](../CONTRIBUTING.md#development-setup).

### Get the code building

```bash
git clone https://github.com/<your-fork>/Kora-Contract.git
cd Kora-Contract

# rustup reads rust-toolchain.toml and installs the pinned version automatically
rustup target add wasm32-unknown-unknown

make check      # cargo check --all — fastest way to confirm your toolchain works
make build      # cargo build --target wasm32-unknown-unknown --release
make test       # cargo test --all
make lint       # cargo clippy --all --all-targets -- -D warnings
make fmt        # cargo fmt --all
```

Run these **in this order** the first time: `check` fails fast if your
toolchain is wrong, before you pay for a full `build`.

### Local deploy smoke (15-minute budget)

The onboarding path above is exercised by an automated smoke test so a broken
guide is caught in CI rather than by the next contributor. The smoke follows
the same `check → build → test` sequence documented here and enforces a
15-minute wall-clock budget.

```bash
# Run the onboarding smoke locally (same command CI uses)
./scripts/onboarding-smoke.sh
```

The smoke fails closed with a typed, non-zero exit when:

- **Missing/empty config** — required env vars (e.g. `CARGO_TARGET_DIR`,
  `RUSTUP_TOOLCHAIN`) are unset or empty; the script reports the missing key
  and exits before running any build step.
- **Paused / degraded dependency** — a required tool (`cargo`, `rustup`, or the
  `wasm32-unknown-unknown` target) is unavailable; the script reports which
  dependency is degraded and exits non-zero instead of silently skipping.
- **Budget exceeded** — the happy path exceeds the 15-minute budget; the
  script reports elapsed time and exits non-zero.

Re-running the smoke is idempotent: it reuses the existing target directory
and does not mutate tracked files, so a second run on an already-warm checkout
is safe and produces the same pass/fail result.

See [`.github/workflows/`](../.github/workflows/) for the CI job that runs this
smoke on pull requests touching `docs/ONBOARDING.md` or `scripts/`.

### Orient yourself in the codebase

Read, in order:

1. [`README.md`](../README.md) § Project Structure — one paragraph per
   contract, what it owns.
2. [`docs/ARCHITECTURE.md`](ARCHITECTURE.md) — how the contracts call each
   other (invoice_nft → marketplace → financing_pool → treasury).
3. Pick **one** contract under `contracts/<name>/src/lib.rs` relevant to the
   issue you're picking up and read it top to bottom before editing. Each
   contract crate is self-contained: storage keys (`DataKey` enum), errors
   (`<Contract>Error` enum), and entrypoints (`impl <Contract>Contract`) all
   live in that one file.
4. [`contracts/shared/src`](../contracts/shared/src) — types, errors, events,
   and validation helpers every contract crate depends on. `errors.rs`'s
   `KoraError` enum is the master error registry; `kora-xtask
   check-error-variants` (see below) keeps it honest.

### Governance and escrow contract inventory

These contracts are workspace members and participate in workspace formatting,
linting, and tests. CI also runs their unit tests separately with at most two
matrix jobs in parallel (issues #912 and #911).

| Directory | Cargo package | Typed Rust client |
| --- | --- | --- |
| `contracts/governance` | `kora-governance` | `GovernanceContractClient` |
| `contracts/governance_voting` | `kora-governance-voting` | `GovernanceVotingContractClient` |
| `contracts/parameter_registry` | `kora-parameter-registry` | `ParameterRegistryContractClient` |
| `contracts/dispute_escrow` | `kora-dispute-escrow` | `DisputeEscrowContractClient` |
| `contracts/secondary_market` | `kora-secondary-market` | `SecondaryMarketContractClient` |

The governance crates depend on shared types and (for voting and registry)
access control; they do not depend on each other. Parameter registry is an
on-chain contract even when its values are queried by off-chain services.
All four release WASM artifacts are covered by the size-budget gate. See each
contract README for address configuration and use `cargo +stable test -p
<package>` to isolate its unit tests. No compile or test results are claimed
by the #912/#911 onboarding change; verification was restricted to static review.

**`secondary_market`** (`contracts/secondary_market`, `kora-secondary-market`) is a
first-class workspace member as of issue #910. CI builds it natively and for
`wasm32-unknown-unknown`, runs its unit tests (`cargo test -p kora-secondary-market`),
and the WASM size-budget gate covers its release artifact. Add it to your local
build whenever you touch settlement or secondary-market logic.

### Governance and escrow contract inventory

These contracts are workspace members and participate in workspace formatting,
linting, and tests. CI also runs their unit tests separately with at most two
matrix jobs in parallel (issues #912 and #911).

| Directory | Cargo package | Typed Rust client |
| --- | --- | --- |
| `contracts/governance` | `kora-governance` | `GovernanceContractClient` |
| `contracts/governance_voting` | `kora-governance-voting` | `GovernanceVotingContractClient` |
| `contracts/parameter_registry` | `kora-parameter-registry` | `ParameterRegistryContractClient` |
| `contracts/dispute_escrow` | `kora-dispute-escrow` | `DisputeEscrowContractClient` |
| `contracts/secondary_market` | `kora-secondary-market` | `SecondaryMarketContractClient` |

The governance crates depend on shared types and (for voting and registry)
access control; they do not depend on each other. Parameter registry is an
on-chain contract even when its values are queried by off-chain services.
All four release WASM artifacts are covered by the size-budget gate. See each
contract README for address configuration and use `cargo +stable test -p
<package>` to isolate its unit tests. No compile or test results are claimed
by the #912/#911 onboarding change; verification was restricted to static review.

**`secondary_market`** (`contracts/secondary_market`, `kora-secondary-market`) is a
first-class workspace member as of issue #910. CI builds it natively and for
`wasm32-unknown-unknown`, runs its unit tests (`cargo test -p kora-secondary-market`),
and the WASM size-budget gate covers its release artifact. Add it to your local
build whenever you touch settlement or secondary-market logic.

### bootstrap-registry helper (issue #1082)

Deploy operators upgrading a live environment need to seed a fresh
`parameter_registry` from the existing on-chain state rather than hand-copying
values. The `bootstrap-registry` xtask binary reads all live parameters and
emits them as JSON (dry-run) or as a ready-to-run shell script (apply mode).

```bash
# Dry-run: print current on-chain params as JSON
cargo run -p kora-xtask --bin bootstrap-registry -- \
  --contract <REGISTRY_CONTRACT_ID> \
  --network testnet

# Apply mode: generate stellar CLI calls for ungoverned parameters only
# WARNING: blocked once governance multisig is configured — run before wiring signers.
cargo run -p kora-xtask --bin bootstrap-registry -- \
  --contract <REGISTRY_CONTRACT_ID> \
  --network testnet \
  --apply
```

The contract ID is in `deployments/<network>.json` under
`contracts.parameter_registry.address`. Governed parameters (updated via
governance proposals) are skipped in apply mode and labelled `SKIP` with their
current value. Parameters not present in storage (partial state after an
upgrade) are reported as zero with a warning — verify these manually before
re-applying.

See [`docs/RUNNING_A_NODE.md`](RUNNING_A_NODE.md) for the full upgrade workflow.

### Before you touch code

For incident-response work, start with the [incident response template index](incident-response-templates/README.md)
and keep internal records separate from external-safe communications.

- [`CONTRIBUTING.md`](../CONTRIBUTING.md) covers commit conventions, branching
  (`feat/<name>` off `develop`), the PR template, and the changelog process —
  read it once, it's not optional.
- If you're adding a `KoraError` variant reference from a contract crate, add
  the matching variant to `contracts/shared/src/errors.rs` in the same
  change, then run:

  ```bash
  cargo run -p kora-xtask 
