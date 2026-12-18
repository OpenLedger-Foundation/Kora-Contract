# Kora Protocol — Reentrancy & CEI Audit Matrix

**Issue:** #808  
**Status:** Complete  
**Last updated:** 2026-11-23

This document systematically audits every cross-contract call site across all
Kora contracts for Checks-Effects-Interactions (CEI) ordering violations and
reentrancy risk. It serves as a durable artifact — updating it is required
whenever a new cross-contract call site is introduced.

---

## Background

Soroban's execution model is synchronous and deterministic. True re-entrant
callback loops (contract A → contract B → contract A mid-transaction) are
possible when contract B is adversarial or compromised. The standard defense is:

1. **CEI ordering** — complete all state writes _before_ any token transfer or
   cross-contract call.
2. **Storage-backed reentrancy guard** — `kora_shared::reentrancy::ReentrancyGuard`
   acquires an instance-storage lock on construction and releases it on drop,
   preventing any re-entrant call to the same contract while the guard is live.

Both defenses are complementary: CEI prevents exploitation even if the guard is
absent; the guard catches subtle indirect re-entrance (e.g., a callback-style
pattern through a whitelisted token contract) that pure CEI cannot.

---

## Mutual Exclusion (Mutex) for Capital-Exit and Secondary Transfers (#897)

To prevent double-spend of payout rights across concurrent early settlement, repayment, and secondary market transfers:
1. **Repayment Mutex**: `repay`, `repay_partial`, and early settlement execute with `RepaymentLock(invoice_id)`. Secondary market listing (`list_share_for_sale`) and buying (`buy_share`) explicitly check `RepaymentLock(invoice_id)` and revert with `Unauthorized` if repayment is active.
2. **Early Settlement Mutex**: Investors who have accepted an `EarlySettlementOffer` are prevented from listing their positions/shares on the secondary market.
3. **Secondary Market Mutex**: Active secondary sales prevent conflicting position exit transitions until settled or cancelled.

---

## Repayment Lock Interleavings Under Pause (#1189)

Fuzz coverage in `contracts/fuzz/` exercises `financing_pool` repayment paths
(`repay`, `repay_partial`, `net_settle`) interleaved with pause toggles and
concurrent lock acquisition. The invariant asserted after every interleaving is
that **no `RepaymentLock(invoice_id)` remains set once the call returns** —
whether the call succeeded, reverted on pause, or reverted on an already-held
lock. A stuck lock would permanently brick the pool by blocking secondary
market listing/buying and future repayments.

Key properties verified:

- **Pause during repay**: a paused pool rejects repayment with a typed pause
  error and leaves no `RepaymentLock` behind (lock is acquired only after the
  pause check, or released on the error path).
- **Lock contention**: a second concurrent `repay`/`repay_partial` on the same
  `invoice_id` fails closed with `Unauthorized` and does not clear or corrupt
  the lock held by the in-flight call.
- **Idempotent re-entry**: re-invoking repayment after a completed or reverted
  attempt observes a clean lock state and behaves deterministically.
- **Pause toggled between lock acquisition and release**: the lock is always
  released on every exit path (success, pause revert, auth revert).

---

## Audit Matrix

Each row records one cross-contract call site, whether it follows CEI ordering,
whether a reentrancy guard is present, and the fix applied (if any).

### `contracts/financing_pool/src/lib.rs`

| # | Function | Call site (line region) | Callee | CEI order? | Guard present? | Assessment | Fix applied |
|---|----------|------------------------|--------|-----------|---------------|------------|-------------|
| FP-1 | `repay_internal` | token `transfer` (payer→pool) | Token contract | ✅ Yes — `pool.repaid_amount` and `pool.is_closed` written before transfer | ✅ `RepaymentLock` persistent guard | Safe | FP-02/03 (prior audit) |
| FP-2 | `repay_internal` | `nft_client.set_repaid` | `invoice_nft` | ✅ Yes — pool closed state written before NFT call | ✅ `RepaymentLock` | Safe | — |
| FP-3 | `repay_internal` | `distribute_yield` (internal) | Same contract (private fn) | ✅ Yes — pool state fully committed before yield distribution | ✅ `RepaymentLock` | Safe | — |
| FP-4 | `distribute_yield` | token `transfer` (pool→investor) | Token contract | ✅ Yes — all accounting updated before transfers | ✅ Inherited from caller's `RepaymentLock` | Safe | — |
| FP-5 | `distribute_yield` | `treasury_client.try_collect_fee` | `treasury` | ✅ Yes — fee recorded then forwarded | ✅ Inherited lock | Safe | — |
| FP-6 | `mark_default` | `distribute_yield` (partial) | Same contract | ✅ Yes — pool closed before distribution | ✅ `RepaymentLock` checked before entry | Safe | — |
| FP-7 | `mark_default` | `nft_client.set_defaulted` | `invoice_nft` | ✅ Yes — distribution complete before NFT call | ✅ `RepaymentLock` | Safe | — |
| FP-8 | `mark_default` | `rr_client.try_record_default` | `risk_registry` | ✅ Yes — best-effort call after all state changes | ✅ `RepaymentLock` | Safe | — |
| FP-9 | `release_funds` | `nft_client.get_invoice` (read) | `invoice_nft` | N/A — read only | ✅ Pause check + `PoolAlreadyClosed` guard | Safe | — |
| FP-10 | `release_funds` | `nft_client.set_funded` | `invoice_nft` | ✅ Yes — pool record written before NFT transition | None (no token transfer in this fn) | Safe | — |
| FP-11 | `repay_partial` | token `transfer` | Token contract | ✅ Yes — `pool.repaid_amount` written before transfer | ✅ `RepaymentLock` | Safe | — |
| FP-12 | `net_settle` | token `transfer` (single batch transfer) | Token contract | ✅ Yes — all pool state + locks acquired before the single transfer | ✅ All `RepaymentLock`s set before transfer | Safe | — |
| FP-13 | `buy_position` | token `transfer` (buyer→seller) | Token contract | ✅ Yes — sale offer removed and position transferred before token call | None needed (no contract-wide state at risk) | Safe | — |
| FP-14 | `accept_early_settlement` | token `transfer` via `distribute_yield` | Token contract | ✅ Yes — `RepaymentLock` set, pool closed, offer removed before distribution | ✅ `RepaymentLock` | Safe | — |
| FP-15 | `propose_early_settlement` | token `transfer` (sme→pool escrow) | Token contract | ✅ Yes — offer stored before token transfer | None (escrow; no re-entrance risk) | Safe | — |

### `contracts/marketplace/src/lib.rs`

| # | Function | Call site | Callee | CEI order? | Guard present? | Assessment | Fix applied |
|---|----------|-----------|--------|-----------|---------------|------------|-------------|
| MP-1 | `fund_invoice_internal` | token `transfer` (investor→treasury fee) | Token contract | ✅ Yes — all local accounting written before transfers | ✅ `ReentrancyGuard` (from `fund_invoice`) | Safe | — |
| MP-2 | `fund_invoice_internal` | token `transfer` (investor→pool net) | Token contract | ✅ Yes — state committed; second transfer after first | ✅ `ReentrancyGuard` | Safe | — |
| MP-3 | `fund_invoice_internal` | `treasury_client.collect_fee` | `treasury` | ✅ Yes — after token transfer; purely additive accounting | ✅ `ReentrancyGuard` | Safe | — |
| MP-4 | `fund_invoice_internal` | `pool_client.release_funds` | `financing_pool` | ✅ Yes — called only after full funding; listing already deactivated | ✅ `ReentrancyGuard` | Safe | — |
| MP-5 | `fund_invoice_internal` | `nft_client.get_invoice` (read), `nft_client.is_invoice_frozen` (read) | `invoice_nft` | N/A — reads only, before any state change | ✅ `ReentrancyGuard` | Safe | — |
| MP-6 | `list_invoice` | `nft_client.get_invoice` (read) | `invoice_nft` | N/A — read before state writes | ✅ `ReentrancyGuard` (in `list_invoice`) | Safe | — |
| MP-7 | `list_invoice` | `nft_client.set_listed` | `invoice_nft` | ✅ Yes — listing record written before NFT call | ✅ `ReentrancyGuard` | Safe | — |
| MP-8 | `claim_refund` | `token_client.transfer` (pool→investor) | Token contract | ✅ Yes — `RefundClaimed` flag set to `true` before transfer | None (single-actor claim; guard not needed) | Safe | — |
| MP-9 | `claim_refund` | `treasury_client.refund_fee` | `treasury` | ✅ Yes — called after investor refund flag set | None | Safe | — |
| MP-10 | `withdraw_listing` | `nft_client.set_created` | `invoice_nft` | ✅ Yes — listing record removed before NFT call | None (no token transfer) | Safe | — |

### `contracts/treasury/src/lib.rs`

| # | Function | Call site | Callee | CEI order? | Guard present? | Assessment | Fix applied |
|---|----------|-----------|--------|-----------|---------------|------------|-------------|
| TR-1 | `withdraw` | token `transfer` | Token contract | ✅ Yes — collected ledger decremented and rate-limit recorded before transfer | ✅ `ReentrancyGuard` (RAII) | Safe | — |
| TR-2 | `do_emergency_withdraw` | token `transfer` | Token contract | ✅ Yes — reserve balance reduced before transfer | ✅ `ReentrancyGuard` | Safe | — |
| TR-3 | `disburse_from_reserve` | token `transfer` | Token contract | ✅ Yes — `reserve_key` balance written before transfer | ✅ `ReentrancyGuard` | Safe | — |
| TR-4 | `refund_fee` | token `transfer` (treasury→recipient) | Token contract | ✅ Yes — collected ledger decremented before transfer | None (marketplace-restricted path; single auth check) | Safe | — |
| TR-5