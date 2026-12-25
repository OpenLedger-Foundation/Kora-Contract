# kora-fuzz

Structured fuzzing for Kora contract entry points and dispute state transitions.
Feeds randomised-but-structurally-valid call sequences through the generated
Soroban clients, hunting for panics, unchecked overflows, and unexpected
`Ok` on invalid input.

## Layout

Two crates live under `contracts/fuzz/`:

- `contracts/fuzz/Cargo.toml` — the `kora-fuzz` library crate (stable Rust).
- `contracts/fuzz/fuzz/Cargo.toml` — the `cargo-fuzz` crate (nightly), whose
  targets call the library's `run` functions.

| Path | What |
| --- | --- |
| `contracts/fuzz/src/harness.rs` | Deploys and wires the full protocol into a fresh `Env` per input |
| `contracts/fuzz/src/gen.rs` | Turns raw fuzz bytes into Soroban values, skewed toward boundaries |
| `contracts/fuzz/src/targets/<module>.rs` | `run(&[u8])` per contract: decode an op sequence, apply via `try_*` |
| `contracts/fuzz/src/targets/mod.rs` | Lists the current targets |
| `contracts/fuzz/tests/smoke.rs` | Deterministic stable-Rust harness (the CI check) |
| `contracts/fuzz/fuzz/fuzz_targets/fuzz_<target>.rs` | `cargo-fuzz` / libFuzzer targets (nightly), calling the same `run` fns |
| `contracts/fuzz/corpus/<corpus-dir>/` | Seed inputs (fixture-derived constants + edge byte patterns), one directory per *corpus name* below — not always the same as the module or target name, see the table |

## Running

### Smoke harness (stable Rust, CI)

```
make fuzz                    # 10_000 seeded iterations per contract + seed corpus
make fuzz FUZZ_ITERS=100000  # more iterations
cargo test -p kora-fuzz --test smoke -- --ignored --nocapture
```

The smoke tests are `#[ignore]`d so `cargo test --workspace` stays fast. CI runs
them through the `fuzz` job.

### Deep fuzzing (nightly + cargo-fuzz)

```
rustup toolchain install nightly
cargo install cargo-fuzz

make fuzz-deep FUZZ_TARGET=marketplace FUZZ_RUNS=5000000
# or directly, from the repo root:
cargo +nightly fuzz run --manifest-path contracts/fuzz/fuzz/Cargo.toml fuzz_marketplace
# or from the fuzz crate directory:
cd contracts/fuzz/fuzz && cargo +nightly fuzz run fuzz_marketplace
```

Targets (defined in `contracts/fuzz/fuzz/Cargo.toml`, one file per target in
`contracts/fuzz/fuzz/fuzz_targets/`): `fuzz_access_control`,
`fuzz_dispute_resolution`, `fuzz_financing_pool`, `fuzz_invoice_nft`,
`fuzz_marketplace`, `fuzz_marketplace_fee`, `fuzz_price_oracle`,
`fuzz_risk_registry`, `fuzz_secondary_market_settlement`, `fuzz_treasury`.

Seeds live in `contracts/fuzz/corpus/<target>/` (e.g.
`contracts/fuzz/corpus/dispute_resolution`).

### Targets and corpus directories

| `cargo-fuzz` target | `src/targets` module | Corpus directory | Notes |
| --- | --- | --- | --- |
| `fuzz_access_control` | `access_control` | `corpus/access_control/` | |
| `fuzz_invoice_nft` | `invoice_nft` | `corpus/invoice_nft/` | |
| `fuzz_marketplace` | `marketplace` | `corpus/marketplace/` | General marketplace lifecycle |
| `fuzz_marketplace_fee` | `marketplace_fee` | `corpus/marketplace_fee/` | Dedicated INV-FEE-1..7 harness, separate corpus/seed from `fuzz_marketplace` |
| `fuzz_financing_pool` | `financing_pool` | `corpus/financing_pool/` | |
| `fuzz_treasury` | `treasury` | `corpus/treasury/` | |
| `fuzz_risk_registry` | `risk_registry` | `corpus/risk_registry/` | |
| `fuzz_price_oracle` | `price_oracle` | `corpus/price_oracle/` | |
| `fuzz_dispute_resolution` | `dispute_resolution` | `corpus/dispute_resolution/` | See [#919](#dispute-state-transitions-919) below |
| `fuzz_secondary_market_settlement` | `secondary_market` | `corpus/secondary_market_settlement/` | General smoke/CI harness for the module |
| *(no separate `cargo-fuzz` binary; CI-only, issue #918)* | `secondary_market` | `corpus/secondary_market/` | Separate seed corpus for CEI-ordering invariants, same `run` fn as the row above |

`secondary_market` is the one module fuzzed under two different corpus names —
`secondary_market_settlement` (general smoke test, `fuzz_secondary_market_settlement`
in `fuzz/fuzz_targets/`) and `secondary_market` (the CEI-ordering-specific CI test
added for #918, stable-Rust only, no separate `cargo-fuzz` binary) — because each
explores its target's input space independently with its own seed set and RNG seed.
Neither `corpus/secondary_market/` nor `corpus/secondary_market_settlement/` has any
seed files committed yet; `replay_corpus()` silently no-ops on a missing directory,
so both currently run only the randomised-RNG portion of the smoke test, with no
regression corpus. Seeding those two directories is tracked separately and out of
scope for this doc.

### Running a single target

Smoke harness, one target only:

```
cargo test -p kora-fuzz --test smoke fuzz_marketplace -- --ignored --nocapture
```

(substitute any `cargo-fuzz` target name from the table above, e.g. `fuzz_dispute_resolution`)

Deep fuzzing, one target only:

```
make fuzz-deep FUZZ_TARGET=marketplace FUZZ_RUNS=5000000
# or directly, optionally pointing at that target's corpus directory as a seed:
cd contracts/fuzz/fuzz && cargo +nightly fuzz run fuzz_marketplace ../corpus/marketplace
```

### Adding a new corpus seed

Drop the raw input bytes as a file under the target's corpus directory from the
table above, e.g. `corpus/dispute_resolution/<descriptive-name>`. Both the smoke
harness (`replay_corpus()` in `tests/smoke.rs`) and `cargo-fuzz` read every file in
that directory on the next run — no registration step beyond adding the file. See
"When a finding is reported" below for the usual source of a new seed (a
reproducing input from a fuzz finding).

### Dispute state transitions (#919)

`fuzz_dispute_resolution` compares every persisted dispute field against an
independent state model after every operation, including failed calls. It uses
a registered access-control mock with signer and pause controls, plus the real
dispute escrow and token contracts with a mock pool to check balances and
single release. The resolution and escrow APIs remain independent.

Each opcode occupies four bytes: operation (modulo 10), invoice (modulo 4),
actor/auth selector, argument. Actors 0–3 are admin, governance signer/investor,
payer/challenger, and outsider; actor bit 7 removes authentication. Operations
0–9 are open, evidence, resolve, advance time, configure fixture, open escrow,
adjudicate escrow, timeout refund, repeat initialization, and read. Up to 24
operations run per input. See [coverage and seed details](../../docs/dispute-fuzz.md).

The default test suite replays the dispute corpus and 32 deterministic random
walks; the ignored smoke entry runs `FUZZ_ITERS` iterations. For deep fuzzing,
pass the seed directory explicitly:

```sh
cd contracts/fuzz/fuzz
cargo +nightly fuzz run fuzz_dispute_resolution ../corpus/dispute_resolution
```

From the repo root, the equivalent is:

```sh
cargo +nightly fuzz run --manifest-path contracts/fuzz/fuzz/Cargo.toml \
  fuzz_dispute_resolution contracts/fuzz/corpus/dispute_resolution
```

## When a finding is reported

A panic inside any `run` is a bug: contracts must reject malformed input with a
returned `Err`, never a panic (host trap, `unwrap` on absent state, arithmetic
overflow under debug assertions).

1. The smoke harness prints the reproducing input as hex and a `cargo fuzz run`
   line. libFuzzer writes the input to `contracts/fuzz/fuzz/artifacts/`.
2. Save the input under `contracts/fuzz/corpus/<target>/` so it becomes a
   regression seed.
3. File an issue with the contract, the decoded op sequence (`RUST_LOG` / add a
   `dbg!` in the target), and the hex input.
4. Fix the contract, confirm `make fuzz` is clean, keep the seed.

## Baseline

Built against commit `67a44fa` (the last state where `main` compiles cleanly;
later merges left `main` corrupted). Entry-point signatures and the harness
wiring track that commit and need a pass once `main` is repaired.
