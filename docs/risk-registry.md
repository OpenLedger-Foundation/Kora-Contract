# Risk Registry

The `risk_registry` contract is the trust anchor for the Kora protocol. It manages verifier
on-boarding, SME creditworthiness scoring, debtor scoring, and the credit-limit enforcement
that prevents over-exposure. Every invoice minted by `invoice_nft` and every funding decision
in `marketplace` ultimately depends on the data held here.

---

## Overview

```
Admin
 │── add_verifier(verifier, stake) ──► Verifier registered (stake escrowed)
 │
Verifier
 │── register_sme(sme, score, compliance_attested) ──► SmeProfile created
 │── update_sme_score(sme, new_score)               ──► score + risk_tier updated
 │── set_credit_limit(sme, limit)                   ──► credit ceiling set
 │── set_debtor_score(debtor_hash, score)            ──► debtor scored
 │
invoice_nft
 │── increment_invoice_count(sme)  ──► total_invoices++
 │
Admin
 └── record_default(sme)           ──► defaults++, verifier stake slashed
```

---

## Verifier Trust Model

### Registration

A verifier is a trusted, off-chain KYC/AML provider or credit bureau. Before a verifier
can score any SME they must be registered by the admin with a staking deposit:

```
add_verifier(admin, verifier, stake_amount)
```

- `stake_amount` must be ≥ `minimum_stake` (set at initialization).
- The stake is transferred from `verifier` to the registry contract immediately.
- Initial `reputation` is set to **100**.

### Reputation & Slashing

Verifier reputation is a signal of historical accuracy. When an SME that a verifier
registered defaults on an invoice, the admin calls `record_default(admin, sme)`:

1. `SmeProfile.defaults` is incremented.
2. A fraction of the verifier's remaining stake is slashed: `slash = stake * slash_percentage_bps / 10_000`.
3. The slashed amount is burned (transferred to the zero address / left in contract).
4. The verifier's `reputation` score is decremented by 1 per default (floor: 0).

Verifiers with a depleted stake or low reputation are a signal to the admin to
call `remove_verifier`, which returns any remaining stake and purges the verifier records.

### Removal

```
remove_verifier(admin, verifier)
```

Removes all three verifier storage entries (`Verifier`, `VerifierStake`,
`VerifierReputation`) and returns the remaining (unslashed) stake to the verifier address.

### Rotation lifecycle (Issue #739)

```
Active ──suspend_verifier──► Suspended ──reinstate_verifier──► Active
  │                              │
  └─request_verifier_removal──► PendingRemoval ──finalize_verifier_removal──► Removed
         (Suspended may also request)      ▲ 7-day cooldown           │ 7-day re-add cooldown
                                           │                          ▼
                              cancel_verifier_removal               Active (re-added)
```

| Function | Transition | Effect |
|---|---|---|
| `suspend_verifier(admin, verifier)` | `Active` → `Suspended` | Blocks all new submissions (`register_sme`, `update_sme_score`, `set_credit_limit`, `set_debtor_score`, `top_up_stake`, sub-account delegation). Historical SME profiles and debtor attestations remain readable. Suspended weight **still counts** toward the `get_debtor_score` composite aggregate until formal removal. |
| `reinstate_verifier(admin, verifier)` | `Suspended` → `Active` | Restores full submission rights. |
| `request_verifier_removal(admin, verifier)` | `Active`/`Suspended` → `PendingRemoval` | Starts the 7-day removal cooldown (`VERIFIER_REMOVAL_COOLDOWN_SECS`). Submissions blocked; weight still counts pending finalization. |
| `cancel_verifier_removal(admin, verifier)` | `PendingRemoval` → `Active` | Aborts a pending removal without touching stake or reputation. |
| `finalize_verifier_removal(admin, verifier)` | `PendingRemoval` → `Removed` (after cooldown) | Returns remaining stake, clears the active flag, records `VerifierLastRemovedAt`. Per-verifier debtor attestation rows are **preserved** (never deleted) but excluded from the aggregate going forward — exclusion is prospective, not retroactive. |
| `remove_verifier(admin, verifier)` | any → `Removed` (immediate) | Backward-compatible immediate-removal escape hatch. Records the same `Removed` marker and re-add cooldown timestamp as the two-step flow. Prefer the request/finalize flow for planned rotations. |

Views: `get_verifier_status(verifier) → VerifierStatus`, `get_verifier_status_changed_at(verifier) → Option<u64>`, `get_verifier_removal_deadline(verifier) → Option<u64>` (earliest finalization timestamp).

Re-addition anti-bypass: `add_verifier` rejects a `Removed` address until `VERIFIER_READD_COOLDOWN_SECS` (7 days) has elapsed (`ReadditionCooldownNotElapsed`), preventing immediate re-registration to launder slashing/reputation history. `Suspended`/`PendingRemoval` addresses cannot be re-added at all (`AlreadyInitialized`) — use reinstate/cancel/finalize instead.

Errors: `VerifierSuspended` (submission while not `Active`), `RemovalCooldownNotElapsed`, `NoRemovalRequested`, `InvalidStatusTransition`, `ReadditionCooldownNotElapsed`.

---

## SME Registration & Scoring Lifecycle

### Registration

Only a registered verifier can introduce an SME to the protocol:

```
register_sme(verifier, sme, risk_score, compliance_attested)
```

This creates an `SmeProfile` entry:

| Field | Initial value |
|---|---|
| `address` | `sme` |
| `verified` | `true` |
| `verifier` | caller |
| `risk_score` | 0–100 |
| `total_invoices` | 0 |
| `defaults` | 0 |
| `registered_at` | current ledger timestamp |
| `compliance_attested` | caller's attestation flag |

Re-registration of an existing SME is rejected (`KoraError::AlreadyInitialized`) to
prevent silent reset of default and invoice counters.

### Score Updates

A verifier may update the risk score at any time:

```
update_sme_score(verifier, sme, new_score)
```

The `risk_score` and derived `risk_tier` (see below) in the `SmeProfile` are updated
atomically. This affects future invoice minting only — already-minted invoices retain
the score they were issued with.

### Historical Score Archive (Issue #1192)

Every score change is archived so SMEs can contest scores during appeal workflows.
The archive is append-only and lives alongside the existing `SmeProfile` storage —
no parallel subsystem is introduced.

```
update_sme_score(verifier, sme, new_score)
```

On each successful update the registry appends a `ScoreHistoryEntry` to the SME's
history and emits a `score_archived` event:

| Field | Meaning |
|---|---|
| `sme` | SME whose score changed |
| `previous_score` | Score before the update |
| `new_score` | Score after the update |
| `previous_tier` | `RiskTier` derived from `previous_score` |
| `new_tier` | `RiskTier` derived from `new_score` |
| `verifier` | Verifier-of-record that performed the update |
| `timestamp` | Ledger timestamp of the update |
| `sequence` | Monotonic per-SME index (0-based) |

Views:

- `get_score_history(sme) → Vec<ScoreHistoryEntry>` — full ordered history for an SME.
- `get_score_history_len(sme) → u32` — number of archived entries.
- `get_score_history_entry(sme, index) → Option<ScoreHistoryEntry>` — single entry by index.

Edge cases:

- **Idempotent re-entry**: updating to the same score still archives an entry (with
  `previous_score == new_score`) so appeals can prove the score was re-affirmed; the
  sequence index always advances.
- **Auth**: only the SME's verifier-of-record may update and therefore archive a score;
  unrelated verifiers fail with `NotSmeVerifier` and no history entry is written.
- **Paused / degraded**: when the registry is paused, `update_sme_score` fails closed
  with the existing pause error and no archive entry is emitted.
- **Missing config**: an unregistered SME fails closed with `SmeNotFound`; no history is
  written for unknown addresses.

### Credit Limit

A verifier sets a maximum outstanding face-value exposure for an SME:

```
set_credit_limit(verifier, sme, credit_limit)
```

- `credit_limit = 0` means **uncapped**.
- When `invoice_nft::mint_invoice` is called, it queries
  `invoice_nft::get_outstanding_exposure(sme)` and rejects the mint if
  `outstanding + new_amount > credit_limit`.

### Verifier-of-Record Model & Reassignment

To prevent unauthorized changes, both `update_sme_score` and `set_credit_limit` enforce that the calling verifier (or their resolved primary verifier address) is the designated **verifier-of-record** stored in the SME's profile (`SmeProfile.verifier`). Any attempt by an unrelated verifier to modify these parameters will fail with `RiskRegistryError::NotSmeVerifier`.

If a verifier is removed or custody needs to be transferred, the admin can reassign the verifier-of-record for an SME:

```
reassign_sme_verifier(admin, sme, new_verifier)
```
- `new_verifier` must be an active, registered verifier.
- Reassignment updates `SmeProfile.verifier` to the new address and emits the `sme_verifier_reassigned` event.

---

## Risk Tier Thresholds

The `RiskTier` is derived from the numeric `risk_score` (0–100) via
`RiskTier::from_score`:

| Tier | Score Range | Risk Profile |
|------|-------------|--------------|
| AAA  | 0–20        | Lowest risk. Blue-chip debtors, strong SME repayment history. |
| AA   | 21–40       | Low risk. Established SME, reliable debtor. |
| A    | 41–60       | Moderate risk. Standard trade finance profile. |
| B    | 61–80       | Elevated risk. Newer SME or less-known debtor. |
| C    | 81–100      | High risk. Requires higher yield to attract investors. |

The tier is stored directly on the `Invoice` struct at mint time. Marketplace
interfaces may surface tier information to investors to aid funding decisions.

---

## Debtor Scoring

Debtors are the counterparties who owe payment on the underlying invoices. To preserve
privacy, deb

/* … truncated 7500 chars — edit only what you need near the top … */
