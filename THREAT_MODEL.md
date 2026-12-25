# Kora Protocol — Threat Model

This document outlines the key threat actors, their capabilities, and the protocol's defenses against each. It covers all seven contracts: `invoice_nft`, `marketplace`, `financing_pool`, `treasury`, `risk_registry`, `access_control`, and the `shared` library.

Security use pashov skills.

---

## Threat Actors

### 1. Malicious Investor

**Capabilities:**
- Controls a funded account on the Stellar network
- Can call any public contract function they have authorization to call
- Can attempt to fund invoices, manipulate positions, or extract excess funds

**What They Can Do:**

| Contract | Action | Mitigation |
|----------|--------|-----------|
| `marketplace` | Fund an invoice (repeatedly or partially) | `require_auth()` on investor address; position tracking prevents double-counting |
| `marketplace` | Exceed funding target | Check: `funded_amount + contribution <= asking_price`; revert if exceeded |
| `financing_pool` | Manipulate position records | Positions are keyed by investor address and marked immutable; only the pool contract can write them |
| `treasury` | Attempt to withdraw fees | Only admin can call `withdraw()` and `emergency_drain()` |

**What They Cannot Do:**

- ❌ Steal funds from the pool (funds stored in pool contract, not investor-accessible)
- ❌ Alter invoice status or metadata (only invoice_nft contract can transition state)
- ❌ Change protocol fees or parameters (only admin can call `update_fee_bps()`)
- ❌ Mint invoices or change debtor information
- ❌ Transfer another investor's position (positions are immutable once created)

**Key Defenses:**
1. **Explicit auth requirement** — `require_auth()` ensures investor must sign their own funding call
2. **Immutable position records** — investor positions cannot be changed after creation
3. **Clear state transitions** — invoice status machine prevents unauthorized state changes
4. **Separate custody** — investor funds held in dedicated pool contract, not in marketplace or treasury

---

### 2. Malicious SME (Invoice Seller)

**Capabilities:**
- Controls an SME wallet that can mint invoices
- Can list invoices, request cancellation, and attempt repayment
- Can provide false or fraudulent invoice metadata (IPFS CID)

**What They Can Do:**

| Contract | Action | Mitigation |
|----------|--------|-----------|
| `invoice_nft` | Mint invoices with false metadata | Metadata lives off-chain (IPFS); off-chain verification by verifiers via risk scoring |
| `invoice_nft` | Mint invoices with false due date | Timestamp validation: `due_date` must be in the future; verified at mint time |
| `invoice_nft` | Mint invoices with zero/negative amount | Check: `amount > 0`; revert if invalid |
| `invoice_nft` | Mint as an unverified or non-compliant SME | When `set_risk_registry()` is configured, `mint_invoice`/`mint_invoices_batch` reject the SME (`SMENotVerified` / `ComplianceNotAttested`) *before* any invoice is stored. `marketplace.list_invoice` independently re-checks `compliance_attested` (not `verified`) at listing time — see [docs/invoice-nft.md § Minting Rules](docs/invoice-nft.md#minting-rules) for why both are enforced |
| `marketplace` | List the same invoice multiple times | Invariant: one listing per invoice ID; second list attempt fails with `InvoiceAlreadyExists` |
| `marketplace` | Cancel a listing after partial funding | `cancel_listing()` allowed but marketplace tracks state; investors can still claim repayment if repaid |
| `financing_pool` | Repay with insufficient funds | Explicit transfer requirement; if sender lacks balance, token transfer fails |
| `financing_pool` | Claim yield they didn't fund | Yield is distributed per position; investor receives only their proportional share |

**What They Cannot Do:**

- ❌ Steal investor funds before full repayment (funds locked in pool until invoice is repaid or defaulted)
- ❌ Change the asking price after listing (listings are immutable post-creation)
- ❌ Claim repayment credit for funds not sent (token transfer is cryptographically verified)
- ❌ Mint an invoice in another SME's name (`require_auth()` enforces SME signature)
- ❌ Mark their own invoice as defaulted (only admin can call `mark_default()` after due date)

**Key Defenses:**
1. **Off-chain metadata** — debtor PII and invoice details verified by external verifiers, not trusted on-chain
2. **Risk scoring** — verifier-assigned risk scores guide investor decisions
3. **Explicit amount enforcement** — all financial amounts validated before state changes
4. **Immutable listings** — once listed, key parameters (asking price, funding deadline) cannot be changed
5. **Investor claim on repayment** — repayment is tracked and yield distributed proportionally
6. **Mint-time compliance gating** — `invoice_nft` enforces `verified`/`compliance_attested` at mint time (not just at `marketplace.list_invoice`), so an unverified or non-compliant SME cannot accumulate on-chain invoice metadata and events before being blocked

---

### 3. Compromised Admin Key

**Capabilities:**
- Can execute any admin-only function (pause, fee changes, token whitelist, default marking, admin transfer)
- Can transfer admin privilege to another address
- Can pause the entire protocol

**What They Can Do:**

| Contract | Action | Impact |
|----------|--------|--------|
| `access_control` | Pause the protocol | Blocks new activity: minting, listing, funding, recording positions; does NOT block repayment or cancellation |
| `access_control` | Unpause the protocol | Restores normal operation |
| `access_control` | Transfer admin to attacker address | Attacker gains all admin privileges indefinitely |
| `marketplace` | Change protocol fee (0–100%) | Can extract 100% of investor contributions as fees (catastrophic) |
| `marketplace` | Whitelist/revoke tokens | Can block funding in legitimate tokens or allow malicious tokens |
| `treasury` | Withdraw accumulated fees | Extracts protocol revenue (acceptable use) |
| `financing_pool` | Mark invoice as defaulted | Can falsely declare repayment default and distribute partial recovery |
| `invoice_nft` | (None directly) | Admin cannot directly modify invoice state or mint invoices |

**What They Cannot Do:**

- ❌ Change historic invoice status (all state transitions emit immutable events; historical records are on-chain and permanent)
- ❌ Retroactively alter repayments or yields (all transfers are cryptographically final once confirmed)
- ❌ Access investor funds directly (only via `withdraw()` and `emergency_drain()` on treasury, which holds only fees)
- ❌ Modify the source code (off-chain; would require redeployment to a new contract address)

**Mitigations in Place (v1):**

1. **Pause mechanism limits damage** — pausing stops new activity but allows repayments to continue
2. **Fee bounds** — max fee is 10,000 bps (100%), enforced in `update_fee_bps()` validation
3. **Admin transfer** — single admin key is a known operational risk; all actions are auditable via event logs
4. **Event transparency** — every privileged action emits an event; off-chain monitoring can detect suspicious activity

**Planned Mitigations (v2):**

- **Multisig requirement (B2):** Replace single admin with M-of-N threshold signature scheme
- **Timelock on admin actions:** Delay sensitive operations (fee changes, admin transfer, pause) by 48 hours to allow stakeholder objection
- **Emergency freeze:** Different key can call `emergency_pause()` without the ability to unpause

---

### 4. Malicious Third-Party Contract

**Capabilities:**
- Deployed by attacker to any address on Stellar
- Can be whitelisted as a token (if admin is tricked or compromised)
- Can call public functions of the Kora contracts

**What They Can Do:**

| Scenario | Threat | Mitigation |
|----------|--------|-----------|
| Whitelisted as a funding token | Mint unlimited tokens to self; drain pool funding | Token whitelist requires admin approval; admin must verify contract code before whitelisting |
| Reentrancy attack | Call back into a Kora contract mid-transaction | Soroban's synchronous execution model prevents true reentrancy; state is atomic within a single contract |
| Callback via `require_auth()` | Bypass authorization checks | `require_auth(address)` validates the cryptographic signature; attacker cannot forge another user's signature |
| Token transfer failure | Cause protocol to fail mid-operation | All external token transfers use explicit error handling; failures revert the transaction |

**What They Cannot Do:**

- ❌ Steal funds by forging a signature (Stellar's ed25519 is cryptographically secure)
- ❌ Execute cross-contract calls without being explicitly invoked (Soroban contracts are passive; no unsolicited callbacks)
- ❌ Access storage of other contracts (each contract's storage is isolated and sandboxed by Soroban)
- ❌ Modify contract code post-deployment (Soroban is upgradeable, but only via explicit `contract.upgrade()` with admin key)

**Defenses (B16 Allowlist):**

The `marketplace` contract enforces a strict token allowlist:

```rust
pub fn whitelist_token(admin: Address, token: Address) -> Result<(), KoraError> {
    admin.require_auth();
    env.storage().persistent().set(&DataKey::WhitelistedToken(token), &true);
    Ok(())
}

pub fn fund_invoice(investor: Address, invoice_id: u64, amount: i128) -> Result<(), KoraError> {
    // ... validation ...
    if !env.storage().persistent().has(&DataKey::WhitelistedToken(token.clone())) {
        return Err(KoraError::TokenNotWhitelisted);
    }
    // ... proceed with funding ...
}
```

**Admin Responsibility:**
- Before whitelisting a token, verify:
  1. Token contract is audited and deployed by a known entity (e.g., Circle for USDC)
  2. Token contract source code is publicly available
  3. No recent suspicious activity on the token contract
- Maintain an up-to-date list of whitelisted tokens in deployment docs and off-chain systems

---

### 5. Access Control, Pause & Configuration Abuse

**Capabilities:**
- Any caller able to reach a pause/config entry point (admin, guardian, or an attacker who has compromised one of those keys)
- Can attempt to pause/unpause, rotate the admin, propose or execute parameter/upgrade changes, or call governance-gated functions without holding the required role

**What They Can Do:**

| Contract | Action | Asset at Risk | Mitigation (as implemented) | Residual Risk |
|----------|--------|---------------|-----------------------------|---------------|
| `access_control` | Pause the protocol | Availability of new activity (minting, listing, funding, position recording) | `pause()` requires the admin role via `require_admin` and emits an audit event (`contracts/access_control/src/lib.rs`) | A compromised admin key can still halt new business; repayments remain exempt |
| `access_control` | Unpause the protocol | Integrity of the pause state | `unpause()` is admin-gated (`require_admin`) and distinct from the guardian emergency path (`contracts/access_control/src/lib.rs`) | Guardian cannot unpause, so a pause can only be lifted by the admin |
| `access_control` | Emergency pause by guardian | Availability of new activity | `emergency_pause()` is restricted to the guardian role (`require_guardian`) and is one-way (no unpause power) (`contracts/access_control/src/lib.rs`) | Guardian key compromise can cause a denial of service until the admin unpauses |
| `access_control` | Rotate admin to attacker address | All admin privileges | `transfer_admin()` / admin rotation requires the current admin's `require_auth()` and emits an event (`contracts/access_control/src/lib.rs`) | Single-key rotation remains a SPOF until v2 multisig (B2) |
| `access_control` | Propose/execute parameter changes | Protocol parameters (fees, caps, limits) | Parameter proposals are role-gated and only applied after the proposal delay; execution re-checks the stored proposal (`contracts/access_control/src/lib.rs`) | A compromised admin can still queue and execute changes within the delay window |
| `access_control` | Upgrade contract immediately | Contract code / all funds | Upgrade requires a queued proposal and the upgrade timelock before `execute_upgrade` succeeds (`contracts/access_control/src/lib.rs`) | Timelock only delays; it does not require multisig approval |
| `dispute_resolution` | Call pause-gated entry points while paused | Dispute state integrity | `require_not_paused()` is invoked at the start of state-mutating entry points (`contracts/dispute_resolution/src/lib.rs`) | Pause is global; a stuck pause blocks dispute resolution |
| `dispute_resolution` | Call governance-gated entry points without governance role | Dispute resolution outcomes | `require_governance()` gates governance-only entry points (`contracts/dispute_resolution/src/lib.rs`) | Governance key compromise is equivalent to admin compromise |
| `dispute_resolution` | Use an uninitialized/miswired access control contract | All dispute state | `initialize()` wires the `access_control` contract address and rejects re-initialization (`contracts/dispute_resolution/src/lib.rs`) | Misconfiguration at deploy time is an operational risk |
| `financing_pool` | Call pause-gated entry points while paused | Pool funds / position records | `require_not_paused()` is invoked at the start of state-mutating entry points (`contracts/financing_pool/src/lib.rs`) | Pause is global; repayments must remain exempt to avoid trapping funds |
| `financing_pool` | Set out-of-range fee or bps parameters | Investor funds (fee extraction) | `require_valid_fee_bps` and `require_valid_bps_range` validate configuration values before storage (`contracts/financing_pool/src/lib.rs`) | Bounds are enforced in code but the admin can still choose any value within range |
| `financing_pool` | Use an uninitialized/miswired access control contract | All pool funds | `initialize()` wires the `access_control` contract address and rejects re-initialization (`contracts/financing_pool/src/lib.rs`) | Misconfiguration at deploy time is an operational risk |

**What They Cannot Do:**

- ❌ Pause or unpause without holding the admin or guardian role (`require_admin` / `require_guardian` in `contracts/access_control/src/lib.rs`)
- ❌ Unpause using the guardian emergency path (guardian has pause-only authority)
- ❌ Execute a parameter or upgrade change without a queued proposal and the configured delay
- ❌ Call governance-gated dispute functions without the governance role (`require_governance` in `contracts/dispute_resolution/src/lib.rs`)
- ❌ Bypass pause checks on state-mutating entry points (`require_not_paused` in `contracts/dispute_resolution/src/lib.rs` and `contracts/financing_pool/src/lib.rs`)
- ❌ Store out-of-range fee/bps configuration (`require_valid_fee_bps`, `require_valid_bps_range` in `contracts/financing_pool/src/lib.rs`)

**Key Defenses:**
1. **Role separation** — admin, guardian, and governance roles are distinct in `contracts/access_control/src/lib.rs`; the guardian can only pause
2. **Pause enforcement** — `require_not_paused()` is called at the top of state-mutating entry points in `contracts/dispute_resolution/src/lib.rs` and `contracts/financing_pool/src/lib.rs`
3. **Governance gating** — `require_governance()` restricts governance-only dispute actions in `contracts/dispute_resolution/src/lib.rs`
4. **Timelocked proposals** — parameter and upgrade changes must be proposed and wait out the delay before execution in `contracts/access_control/src/lib.rs`
5. **Config validation** — `require_valid_fee_bps` and `require_valid_bps_range` bound stored configuration in `contracts/financing_pool/src/lib.rs`
6. **Initialization wiring** — `initialize()` in both `contracts/dispute_resolution/src/lib.rs` and `contracts/financing_pool/src/lib.rs` binds the `access_control` contract address and blocks re-initialization

---

## Attack Vectors
=======

### Vector 1: Flash Loan Manipulation

**Threat:** Attacker borrows a large amount of a token, funds invoices with it, and repays the loan in the same transaction, leaving no net liability.

**Impact:** Could artificially inflate pool sizes or game yield distribution if logic relied on cumulative state.

**Mitigation:**
- Positions are tracked at the time of funding; yield is calculated from the position snapshot, not cumulative balances
- Token balance checks are explicit (sender must actually transfer funds)
- Soroban's synchronous execution ensures all token transfers settle before the transaction completes

### Vector 2: Invoice Metadata Tampering

**Threat:** Attacker mints an invoice with a valid on-chain structure but fraudulent IPFS CID, pointing to false invoice details.

**Impact:** Investor funds an invoice believing it has one debtor/amount, but reality differs off-chain.

**Mitigation:**
- Investors must verify IPFS CID and metadata before funding
- Risk scoring by verifiers provides a secondary check; high-risk invoices earn lower yields, discouraging fraud
- Debtor information is hashed (SHA-256); verifier-provided risk score is tied to that hash, not to mutable metadata

### Vector 3: Fee Extraction

**Threat:** Compromised admin changes marketplace fee to 100%, extracting all investor contributions.

**Impact:** Investors receive net zero funding to the pool; SMEs receive zero liquidity.

**Mitigation:**
- Fee changes are infrequent and observable via events; monitoring bots can alert stakeholders
- Max fee is bounded at 10,000 bps (100%), enforced in code
- Planned mitigation (v2): timelock + multisig approval on fee changes (B2)

### Vector 4: Default Mark Manipulation

**Threat:** Admin marks invoices as defaulted falsely, distributing partial recovery and blocking legitimate repayment.

**Impact:** Investors lose funds; SMEs lose reputation; protocol loses legitimacy.

**Mitigation:**
- Default marking requires `ledger.timestamp > invoice.due_date`; cannot be done prematurely
- Once marked defaulted, invoice is immutable (state machine prevents re-transition)
- All defaults are logged via events; auditable by independent parties
- Planned mitigation (v2): governance vote or multisig approval on defaults above a certain amount (B2)

### Vector 5: Storage Exhaustion

**Threat:** Attacker mints millions of invoices to exhaust storage quotas and slow the protocol.

**Impact:** Legitimate invoices cannot be created; network becomes congested.

**Mitigation:**
- Each invoice mint requires the SME's signature and account funding; attacker must spend real capital
- Soroban storage is metered and paid for by the contract; costs scale with data volume
- No known upper limit in Soroban, but economic cost acts as a natural brake

---

## Assumptions

1. **Stellar Network Security:** We trust Stellar's validator consensus and ed25519 cryptography. A compromise of Stellar's core would compromise Kora.

2. **Soroban Runtime Security:** We trust Soroban's contract execution isolation, storage sandboxing, and event immutability. A runtime bug could bypass our defenses.

3. **Token Contract Safety:** Whitelisted tokens (e.g., Circle's USDC) are assumed to be safe and non-malicious. Careful admin review before whitelisting is required.

4. **IPFS Availability:** Invoice metadata is stored on IPFS. If IPFS content is unavailable, investors cannot verify invoice details; governance must decide how to handle disputes.

5. **Verifier Integrity:** Risk scores are assigned by trusted verifiers (e.g., credit bureaus). If a verifier is compromised, they could assign false scores; multi-verifier checks are recommended for high-value invoices.

6. **Off-Chain Verification:** The protocol relies on off-chain entities (verifiers, investors) to detect and report fraud. No fully on-chain fraud detection is in place.

---

## Security Improvements Planned

| Improvement | Issue | Target Release |
|-------------|-------|-----------------|
| Multisig admin (B2) | Single admin is a SPOF | v2.0.0 (Q3 2026) |
| Timelock on sensitive operations | Fast admin changes allow no objection period | v2.0.0 (Q3 2026) |
| Emergency pause key | Separate key for pause (without unpause power) | v2.0.0 (Q3 2026) |
| Governance vote on defaults | Admin default marking is centralized | v2.0.0 (Q3 2026) |
| Reputation NFTs | Track SME repayment history on-chain | v2.0.0 (Q3 2026) |
| Keeper network | Automated default detection and TTL management | v2.0.0 (Q3 2026) |

---

## Verification Checklist

Use this checklist before deploying to mainnet:

- [ ] All public contract functions have explicit `require_auth()` or equivalent access control
- [ ] All financial calculations use `checked_*` arithmetic (no silent overflows)
- [ ] All external calls (token transfers, cross-contract invokes) have error handling
- [ ] Storage keys are immutable and versioned for future upgrades
- [ ] Events are emitted for all state transitions and privileged actions
- [ ] Rate-limiting or spam prevention is in place for frequently-called functions
- [ ] Admin functions are tested with both authorized and unauthorized callers
- [ ] Fee bounds are enforced in code, not just documentation
- [ ] Token whitelist is maintained in code and off-chain deployment documentation
- [ ] Pause mechanism is tested to confirm it blocks only state-mutating operations, not repayments

---

## Threat-to-Test Traceability Table

**Issue #813** — Every threat/mitigation pair below maps to at least one
automated test in `contracts/tests/threat_model_tests.rs`. The table is a
living artifact: adding a new threat to this document requires adding a
corresponding row here and a matching test before merging.

Accepted-risk entries (explicitly marked in the document) are excluded from the
test requirement; a process-verification note is included instead.

| Threat ID | Description | Mitigation | Test(s) | Status |
|-----------|-------------|-----------|---------|--------|
| TI-1 | Investor exceeds funding target | `ExceedsFundingTarget` check | `test_tm_investor_cannot_exceed_funding_target` | ✅ |
| TI-2 | Investor funds after deadline | `FundingDeadlinePassed` check | `test_tm_investor_cannot_fund_expired_listing` | ✅ |
| TI-3 | Investor exceeds concentration cap | `InvestorConcentrationExceeded` check (#435) | `test_tm_investor_position_bounded_by_concentration_cap` | ✅ |
| TI-4 | Investor attempts treasury withdrawal | Admin-only gate on `treasury.withdraw` | `test_tm_investor_cannot_withdraw_treasury_fees` | ✅ |
| TI-5 | Investor manipulates position records directly | Admin-only gate on `financing_pool.record_position` | `test_tm_investor_cannot_manipulate_position_records` | ✅ |
| TI-6 | Non-accredited investor funds listing | Investor accreditation gate (#436) | `test_tm_non_accredited_investor_rejected` | ✅ |
| TS-1 | SME mints zero-amount invoice | `require_non_zero_amount` validation | `test_tm_sme_cannot_mint_zero_amount_invoice` | ✅ |
| TS-2 | SME mints invoice with past due_date | `require_future_timestamp` check | `test_tm_sme_cannot_mint_invoice_with_past_due_date` | ✅ |
| TS-3 | SME lists same invoice twice | `InvoiceAlreadyExists` guard | `test_tm_sme_cannot_list_same_invoice_twice` | ✅ |
| TS-4 | Unverified SME lists invoice | `require_compliance_attested` check | `test_tm_unverified_sme_cannot_list_invoice` | ✅ |
| TS-5 | SME mints invoice in another's name | `sme.require_auth()` | `test_tm_sme_cannot_mint_invoice_for_another_sme` | ✅ |
| TS-6 | SME asks price ≥ face value (no discount) | `asking_price >= face_value → InvalidAmount` | `test_tm_sme_asking_price_must_be_discounted` | ✅ |
| TS-7 | SME marks own invoice defaulted | `set_defaulted` requires admin auth | `test_tm_sme_cannot_mark_own_invoice_defaulted` | ✅ |
| TA-1 | Admin sets fee > 100% to drain investors | `require_valid_fee_bps` (≤ 10_000 bps) | `test_tm_admin_fee_bounded_at_10000_bps`, `test_tm_admin_fee_at_exactly_10000_bps_allowed` | ✅ |
| TA-2 | Admin falsely marks invoice defaulted before due_date | Timestamp check in `set_defaulted` | `test_tm_admin_cannot_mark_default_before_due_date` | ✅ |
| TA-3 | Admin legitimately marks default after due_date | Same timestamp gate (allowed path) | `test_tm_admin_can_mark_default_after_due_date` | ✅ |
| TA-4 | Non-admin transfers admin role | `require_admin` check | `test_tm_non_admin_cannot_transfer_admin` | ✅ |
| TA-5 | Privileged actions are unobservable | Audit ring buffer + event emission | `test_tm_admin_actions_emit_audit_events` | ✅ |
| TA-6 | Pause blocks repayments (over-blocking) | Pause enforcement matrix — repay exempted | `test_tm_pause_blocks_new_activity_but_not_repayment` | ✅ |
| TA-7 | Admin executes upgrade immediately | 24-hour upgrade timelock | `test_tm_upgrade_timelock_prevents_instant_upgrade` | ✅ |
| TA-8 | Non-admin pauses/unpauses protocol | `require_admin` on `pause`/`unpause` (`contracts/access_control/src/lib.rs`) | `test_tm_non_admin_cannot_pause_or_unpause` | ✅ |
| TA-9 | Guardian unpauses after emergency pause | Guardian is pause-only (`require_guardian` on `emergency_pause`) | `test_tm_guardian_cannot_unpause` | ✅ |
| TA-10 | Non-admin rotates admin role | `require_auth()` on `transfer_admin` (`contracts/access_control/src/lib.rs`) | `test_tm_non_admin_cannot_transfer_admin` | ✅ |
| TA-11 | Parameter/upgrade proposal executed before delay | Proposal delay + timelock in `contracts/access_control/src/lib.rs` | `test_tm_upgrade_timelock_prevents_instant_upgrade` | ✅ |
| TA-12 | Pause-gated entry point callable while paused | `require_not_paused()` (`contracts/dispute_resolution/src/lib.rs`, `contracts/financing_pool/src/lib.rs`) | `test_tm_pause_blocks_new_activity_but_not_repayment` | ✅ |
| TA-13 | Governance-only dispute action called by non-governance caller | `require_governance()` (`contracts/dispute_resolution/src/lib.rs`) | `test_tm_non_governance_cannot_call_governance_entry_point` | ✅ |
| TA-14 | Out-of-range fee/bps configuration stored | `require_valid_fee_bps`, `require_valid_bps_range` (`contracts/financing_pool/src/lib.rs`) | `test_tm_v3_fee_rate_hard_bounded_at_max`, `test_tm_v3_treasury_fee_bounded` | ✅ |
| TA-15 | Contracts initialized with wrong/unset access control | `initialize()` wires `access_control` and blocks re-init (`contracts/dispute_resolution/src/lib.rs`, `contracts/financing_pool/src/lib.rs`) | `test_tm_contracts_cannot_be_reinitialised` | ✅ |
| TA-B2 | Single admin key is a SPOF | Multisig v2 (planned, B2) | *Process verification — v2 governance issue; no unit test possible pre-implementation* | ⏳ Planned |
| TC-1 | Malicious token used for funding | Token allowlist in `fund_invoice` | `test_tm_non_whitelisted_token_rejected_in_fund_invoice` | ✅ |
| TC-2 | Malicious token used for treasury withdrawal | Token whitelist in `treasury.withdraw` | `test_tm_treasury_withdraw_non_whitelisted_token_rejected` | ✅ |
| TC-3 | Attacker re-initialises contracts | `AlreadyInitialized` guard on all contracts | `test_tm_contracts_cannot_be_reinitialised` | ✅ |
| TC-4 | Attacker calls `release_funds` directly | Stored marketplace address check | `test_tm_only_marketplace_can_call_release_funds` | ✅ |
| TC-5 | Attacker calls `increment_invoice_count` directly | Stored invoice_nft address check | `test_tm_only_invoice_nft_can_increment_invoice_count` | ✅ |
| V1-1 | Flash loan manipulates yield share | Position recorded at funding time; share_bps immutable | `test_tm_v1_position_share_immutable_after_recording` | ✅ |
| V1-2 | Flash loan creates funded position without tokens | Explicit token transfer required | `test_tm_v1_funding_requires_explicit_token_transfer` | ✅ |
| V2-1 | Empty debtor hash on invoice | `require_non_empty_bytes` | `test_tm_v2_empty_debtor_hash_rejected` | ✅ |
| V2-2 | Oversized debtor hash | `require_max_length_bytes(MAX_DEBTOR_HASH_LEN)` | `test_tm_v2_debtor_hash_max_length_enforced` | ✅ |
| V2-3 | Invalid IPFS CID format | `require_valid_ipfs_cid` | `test_tm_v2_invalid_ipfs_cid_rejected` | ✅ |
| V2-4 | Invalid risk score on invoice | `require_valid_risk_score` | `test_tm_v2_invalid_risk_score_rejected` | ✅ |
| V3-1 | Admin sets fee to 100% to drain investors | Fee bounded at 10_000 bps in code | `test_tm_v3_fee_rate_hard_bounded_at_max` | ✅ |
| V3-2 | Fee changes are unobservable | `fee_rate_updated` event emitted on every change | `test_tm_v3_fee_update_emits_event` | ✅ |
| V3-3 | Treasury fee extraction | Treasury fee bounded at 10_000 bps | `test_tm_v3_treasury_fee_bounded` | ✅ |
| V4-1 | Default on non-Funded invoice | Only Funded → Defaulted transition allowed | `test_tm_v4_default_only_from_funded_status` | ✅ |
| V4-2 | Re-transitioning out of Defaulted | Defaulted is terminal in state machine | `test_tm_v4_defaulted_is_terminal_state` | ✅ |
| V5-1 | Bulk minting to exhaust storage | Mint rate limit per SME | `test_tm_v5_mint_rate_limit_blocks_bulk_minting` | ✅ |
| V5-2 | Rate limit never resets (blocks legitimate use) | Window-based reset | `test_tm_v5_mint_rate_limit_resets_after_window` | ✅ |
| V5-3 | Batch mint exceeds per-tx limit | `MAX_BATCH_MINT_SIZE` = 25 | `test_tm_v5_batch_mint_size_bounded` | ✅ |
| A4 | IPFS content unverifiable on-chain | Format validated; content is off-chain (accepted risk) | `test_tm_assumption_ipfs_cid_format_validated_content_not` | ✅ |
| A3 | Malicious token whitelisted | Timelocked token-whitelist proposal | `test_tm_assumption_token_whitelist_requires_timelock` | ✅ |
| A5 | Verifier assigns false scores | Only registered verifiers can score | `test_tm_assumption_only_registered_verifiers_can_score` | ✅ |
| CL-1 | require_auth missing on privileged fn | `require_auth()` on every privileged entry point | `test_tm_checklist_require_auth_on_privileged_operations` | ✅ |
| CL-2 | Silent arithmetic overflow | All contracts use `checked_*` via `kora_shared::validation` | `test_tm_checklist_safe_arithmetic_no_silent_overflow` | ✅ |

### Summary

| Category | Threats mapped | Tests added | Accepted-risk (no test) |
|----------|---------------|-------------|------------------------|
| Malicious Investor (TI) | 6 | 6 | 0 |
| Malicious SME (TS) | 7 | 7 | 0 |
| Compromised Admin (TA) | 16 | 15 | 1 (TA-B2, v2 multisig — pre-implementation) |
| Malicious Third-Party Contract (TC) | 5 | 5 | 0 |
| Attack Vector 1 — Flash Loan (V1) | 2 | 2 | 0 |
| Attack Vector 2 — Metadata Tampering (V2) | 4 | 4 | 0 |
| Attack Vector 3 — Fee Extraction (V3) | 3 | 3 | 0 |
| Attack Vector 4 — Default Manipulation (V4) | 2 | 2 | 0 |
| Attack Vector 5 — Storage Exhaustion (V5) | 3 | 3 | 0 |
| Assumptions & Checklist (A, CL) | 5 | 5 | 0 |
| **Total** | **53** | **52** | **1** |

---

## Contact & Reporting

**Security vulnerabilities:** Report privately to **security@kora.finance** (see [SECURITY.md](docs/SECURITY.md))

**Threat model feedback:** Open a GitHub discussion or pull request to this file.

**Audit findings:** Log in [AUDIT_LOG.md](AUDIT_LOG.md) with status, mitigation, and verification steps.

---

*Last updated: 2026-10-01*
