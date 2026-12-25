# Wallet connection validation — issue #774

## Scope

Freighter + Rabet connection lifecycle, network identity, state persistence,
account switching, disconnect, and subscription cleanup. No signing, live funds,
wallet private keys, or real RPC calls are involved in these tests.

## Validation rules enforced by the wallet code

Each rule below is enforced by the cited file and function. Rules that the code
does not enforce are not listed here.

### Network identity (`src/wallet/network.ts`)

- `normalizeWalletNetwork` resolves a network from a passphrase first: a
  recognized passphrase wins over any network name or id supplied alongside it.
  Only when no passphrase is supplied does it fall back to matching the network
  name/id. Unknown or custom passphrases are not overridden by friendly names or
  substrings.
- `isNetworkMismatch` reports a mismatch when the wallet's reported network does
  not match the expected network; a missing/unknown wallet network is treated as
  a mismatch rather than as a match.

### Connection state (`src/wallet/types.ts`, `src/wallet/manager.ts`)

- `WalletStatus` / `WalletState` in `src/wallet/types.ts` define the observable
  connection states (disconnected, connecting, connected, error) and the
  persisted session fields (address, network, wallet id).
- `WalletManager.connect` rejects an empty or whitespace-only address before
  any session is published.
- `WalletManager.connect` rejects an unknown network (one that
  `normalizeWalletNetwork` cannot resolve) instead of connecting with an
  unverified network.
- `WalletManager.applyConnection` records a network-mismatch status when the
  connected wallet's network does not match the expected network, rather than
  silently accepting the connection.
- `WalletManager` uses an operation token so that a cancelled or superseded
  connect/disconnect cannot publish a stale result; callbacks from an older
  connection to the same wallet are rejected.
- `WalletManager.disconnect` clears the local session immediately; an older
  disconnect cannot clear a newer session.
- `WalletManager` persists the session to `localStorage` on connect and clears
  it on disconnect; each state subscriber receives its own snapshot.
- Provider cleanup errors and monitor startup failures fail closed locally, and
  disconnect failures render a local-session-cleared warning rather than
  becoming unhandled UI promises.

### Adapters (`src/wallet/adapters.ts`)

- Freighter: `isInstalled` gates availability; `connect` and `restore` request
  access and read the address/network; `subscribe` registers account/network
  listeners and returns a cleanup function. Fallback polls do not overlap and do
  not publish after cleanup.
- Rabet: `connect` and `restore` request access and read the address/network;
  `subscribe` registers account/network listeners and returns a cleanup
  function. Refresh results cannot overwrite newer account/network events or
  reuse a stale network on an error.
- Cancelled availability checks cannot start an obsolete provider request.
=======

## Reproduce from `apps/web`

```sh
npm test -- --runInBand --runTestsByPath tests/wallet.test.ts tests/wallet-lifecycle.test.ts tests/wallet-ui.test.tsx --coverage --collectCoverageFrom='src/wallet/**/*.ts'
```

```sh
npx --no-install tsc --noEmit --strict --target ES2022 --module commonjs --moduleResolution node --jsx react-jsx --esModuleInterop --skipLibCheck src/wallet/types.ts src/wallet/network.ts src/wallet/adapters.ts src/wallet/manager.ts src/context/WalletContext.tsx src/components/wallet/WalletConnection.tsx
```

## Results (September 30, 2026)

- Focused tests: **113 passed, 0 failed** across three suites.
- Wallet layer: **98.09% statements, 96.11% branches, 100% functions, 99.03% lines**.
- Isolated strict TypeScript check of wallet/context/UI integration: **pass**.
- Lifecycle model: **4,096 four-action sequences / 16,384 transitions** against the actual `WalletManager`, each checked against an independent UI-state and persistence oracle.
- Initial red phase: **26 of 27 newly introduced directed cases failed on the previous PR head `e6eb4ec`**. The fixed candidate passes those cases. These are regression cases, not 26 separate root causes.
- `git diff --check`: **pass**.

The synthetic lab drives production code with fake providers and controlled
Promise completion order. It is not millions of live-wallet operations or a
fleet of independent agents. UI tests render the actual React provider and
component; real extension prompts and browser end-to-end signing remain outside
this mock-based verification.

## Defects addressed by the follow-up

- Friendly names or substrings no longer override an unknown/custom passphrase.
- Cancelled availability checks cannot start an obsolete provider request.
- Local disconnect is immediate; an older disconnect cannot clear a newer session.
- Queued callbacks from an old connection to the same wallet are rejected.
- Provider cleanup errors and monitor startup failures fail closed locally.
- Each state subscriber receives its own snapshot.
- Rabet refresh results cannot overwrite newer account/network events or reuse a stale network on an error.
- Freighter fallback polls do not overlap or publish after cleanup.
- Disconnect failures render a local-session-cleared warning instead of becoming unhandled UI promises.

## Whole-project baseline (not a green full CI claim)

Clean `main` at `d8199b0` and the candidate were run with the same dependencies.
Both produce **55 TypeScript diagnostics / 23 distinct normalized signatures**;
there are **zero new or changed diagnostic signatures**.

Full Jest baseline: **31 passed tests, 1 failed test; 8 passed / 2 failed suites**.
Candidate: **144 passed tests, the same 1 failed test; 11 passed / the same 2 failed suites**.
The unchanged failures are `tests/invoiceWizard.test.ts` (draft storage) and
`tests/wave-dashboard.test.ts` (TypeScript constructability).

These pre-existing failures are not suppressed or rewritten by this PR. The
isolated passing suite does not imply the full project is green. Maintainer
approval of fork Actions and human review are still separate requirements.
