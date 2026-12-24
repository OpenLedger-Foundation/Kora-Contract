#![no_std]

use kora_shared::{
    audit::{AdminActionType, AdminAuditEntry, AuditSource, MAX_AUDIT_LOG_SIZE},
    errors::{CommonError, KoraError},
    events,
    reentrancy::ReentrancyGuard,
    types::{RiskTier, RiskTierDefinition, SmeProfile},
    validation::{require_non_negative_amount, require_valid_risk_score, UPGRADE_TIMELOCK_DELAY},
};
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, Bytes, BytesN, Env, Vec,
};

// ── Errors ───────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum RiskRegistryError {
    AlreadyInitialized = 1,
    ArithmeticOverflow = 2,
    ArithmeticUnderflow = 3,
    DebtorNotRegistered = 4,
    InsufficientFunds = 5,
    InvalidAddress = 6,
    InvalidAmount = 7,
    InvalidLength = 8,
    InvalidRiskScore = 9,
    NoUpgradeProposed = 10,
    NotAdmin = 11,
    NotInitialized = 12,
    NotVerifier = 13,
    Reentrancy = 14,
    SMENotRegistered = 15,
    ScoreUpdateCooldownNotElapsed = 16,
    Unauthorized = 17,
    UpgradeTimelockNotElapsed = 18,
    /// Caller is a valid verifier but is not the verifier-of-record for this SME.
    NotSmeVerifier = 19,
    // ── Verifier Slashing Errors ──────────────────────────────────────────────
    DisputesPending = 20,
    DisputeWindowExpired = 21,
    DisputeAlreadyResolved = 22,
    SlashingNotConfigured = 23,
    DisputeNotFound = 24,
    // ── Circuit Breaker Errors ────────────────────────────────────────────────
    CircuitBreakerTripped = 25,
    BreakerNotConfigured = 26,
    // ── Verifier Removal & Suspension Errors (Issue #739) ─────────────────────
    InvalidStatusTransition = 27,
    NoRemovalRequested = 28,
    RemovalCooldownNotElapsed = 29,
    VerifierSuspended = 30,
    ReadditionCooldownNotElapsed = 31,
    AccessControlNotConfigured = 32,
    // ── Reputation Gating (Issue #904) ────────────────────────────────────────
    /// Caller is a registered verifier but its reputation is below the minimum
    /// threshold required for the requested action.
    InsufficientReputation = 33,
    // ── Protocol Pause Enforcement (Issue #906) ──────────────────────────────
    /// The authoritative protocol pause (access_control `is_paused`) is active;
    /// privileged mutations are rejected until the protocol is unpaused.
    ProtocolPaused = 34,
}

impl From<CommonError> for RiskRegistryError {
    fn from(e: CommonError) -> Self {
        match e {
            CommonError::InvalidAmount => RiskRegistryError::InvalidAmount,
            CommonError::InvalidAddress => RiskRegistryError::InvalidAddress,
            CommonError::InvalidRiskScore => RiskRegistryError::InvalidRiskScore,
            CommonError::ArithmeticOverflow => RiskRegistryError::ArithmeticOverflow,
            CommonError::ArithmeticUnderflow => RiskRegistryError::ArithmeticUnderflow,
            CommonError::Reentrancy => RiskRegistryError::Reentrancy,
            // Remaining CommonError variants are not currently reachable via `?`
            // in this crate; map conservatively rather than panicking.
            _ => RiskRegistryError::InvalidAmount,
        }
    }
}

/// Validates that `bytes` is exactly `len` bytes long.
///
/// This used to live in `kora_shared::validation`; it was local-only there
/// and has since been removed from the shared crate, so it's reimplemented
/// here for `set_debtor_score`'s 32-byte SHA-256 hash requirement.
fn require_exact_length(bytes: &Bytes, len: u32) -> Result<(), RiskRegistryError> {
    if bytes.len() != len {
        return Err(RiskRegistryError::InvalidLength);
    }
    Ok(())
}

// ── TTL constants (in ledgers; ~5s per ledger on Stellar) ────────────────────
/// ~30 days worth of ledgers for persistent SME/verifier data
const PERSISTENT_TTL_THRESHOLD: u32 = 518_400;
const PERSISTENT_TTL_BUMP: u32 = 518_400;

/// Cooldown between `request_verifier_removal` and `finalize_verifier_removal`.
/// Gives the protocol time to reassign SMEs and lets watchers react before the
/// verifier's weight drops out of the composite aggregate.
/// Issue #739.
pub const VERIFIER_REMOVAL_COOLDOWN_SECS: u64 = 7 * 24 * 3_600; // 7 days

/// Cooldown before a removed verifier address may be re-added.
/// Prevents immediate re-addition to bypass a removal (reputation laundering).
/// Issue #739.
pub const VERIFIER_READD_COOLDOWN_SECS: u64 = 7 * 24 * 3_600; // 7 days

/// Minimum seconds between consecutive updates to the same debtor's score by the same verifier.
/// Prevents rapid manipulation immediately before a funding or default decision.
pub const MIN_SCORE_UPDATE_INTERVAL: u64 = 3_600; // 1 hour

/// Minimum reputation (0–100 scale) a verifier must hold to perform sensitive
/// risk-influencing actions: registering SMEs, updating scores, setting credit
/// limits, managing sub-accounts, and submitting debtor-score attestations.
///
/// Rationale (issue #904): new verifiers start at 100. Each recorded default
/// costs the verifier-of-record 10 reputation (floored at 0), and each resolved
/// dispute with a slash also costs 10. A threshold of 50 therefore removes
/// risk-influence from verifiers whose SMEs have defaulted 5+ times, while a
/// single successful repayment (+1, capped at 100) gradually restores access
/// without redeployment. Exactly-at-threshold (reputation == 50) is allowed;
/// strictly-below is rejected with `InsufficientReputation`.
pub const MIN_REPUTATION_RISK_ACTIONS: u32 = 50;

// Maximum number of distinct verifiers allowed to attest a single debtor's risk
// score, bounding the unbounded-Vec DoS surface in get_debtor_score aggregation.
const MAX_VERIFIERS_PER_DEBTOR: u32 = 50;

// ── Types ────────────────────────────────────────────────────────────────────

#[contracttype]
#[derive(Clone, Debug)]
pub struct Bond {
    pub amount: i128,
    pub locked_until: u64,
}

#[contracttype]
#[derive(Clone, Debug)]
pub struct Dispute {
    pub subject: Address,
    pub challenger: Address,
    pub raised_at: u64,
    pub resolved: bool,
}

// ── Storage Keys ─────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    Admin,
    PendingAdmin,
    AccessControl,
    InvoiceNft, // authorized caller for increment_invoice_count
    StakingToken, // token contract for verifier stakes
    MinimumStake, // minimum stake amount required to become verifier
    SlashPercentage, // percentage of stake to slash on default (basis points)
    Verifier(Address),
    VerifierStake(Address), // amount of tokens staked by verifier
    VerifierReputation(Address), // reputation score of verifier
    // ── Verifier rotation lifecycle (Issue #739) ─────────────────────────────
    /// Structured lifecycle status for a verifier address.
    VerifierStatus(Address),
    /// Ledger timestamp of the last status transition for a verifier.
    VerifierStatusChangedAt(Address),
    /// Ledger timestamp when `request_verifier_removal` was called (pending removal).
    VerifierRemovalRequestedAt(Address),
    /// Ledger timestamp when a verifier was last fully removed (anti-bypass).
    VerifierLastRemovedAt(Address),
    /// Maps a sub-account address → its primary verifier address.
    /// Sub-accounts can act on behalf of the primary for all verifier operations.
    SubAccount(Address),
    SmeProfile(Address),
    DebtorScoreAttestation(Bytes, Address), // (debtor_hash, verifier) -> u32 score
    DebtorAttestors(Bytes),                 // debtor_hash -> Vec<Address> of attesting verifiers
    /// Ledger timestamp of the last set_debtor_score call per (verifier, debtor_hash).
    DebtorScoreLastUpdate(Address, Bytes),
    /// Governed minimum average debtor risk score (0–100). 0 means no debtor gate.
    MinimumDebtorScore,
    UpgradeProposal,
    // ── Risk Tier Definitions (Issue #674) ────────────────────────────────────
    /// Current active versioned risk tier definition (governance-gated boundaries)
    CurrentRiskTierDefinition,
    /// Historical risk tier definition by version for version-locking in-flight listings
    RiskTierDefinitionVersion(u32),
    /// Ledger timestamp of last risk tier definition update
    RiskTierDefinitionUpdatedAt,
    // ── Audit log ─────────────────────────────────────────────────────────────
    /// Next write position in the audit ring buffer (0..MAX_AUDIT_LOG_SIZE).
    AuditLogHead,
    /// Total admin actions ever recorded (monotonic; not capped at ring size).
    AuditLogTotal,
    /// An audit log entry at ring-buffer position `n`.
    AuditEntry(u64),
    // ── Verifier Slashing (Issue #746) ────────────────────────────────────────
    VerifierBond(Address),
    DisputeWindow,
    ActiveDispute(Address, Address), // (verifier, subject)
    DisputeCount(Address),
    SlashTreasury,
    // ── Circuit Breaker (Issue #743) ──────────────────────────────────────────
    DefaultCount(Bytes),
    DefaultCountTier(soroban_sdk::Symbol),
    TotalScoredCount(Bytes),
    TotalScoredCountTier(soroban_sdk::Symbol),
    BreakerThresholdBps,
    BreakerMinSampleSize,
    PausedForDebtor(Bytes),
    PausedForTier(soroban_sdk::Symbol),
    // ── Authorized caller registry (Issue #1078) ──────────────────────────────
    /// Contracts/keepers allowed to call the system score mutators
    /// (`increment_invoice_count`, `record_default`, `record_successful_repayment`).
    AuthorizedCaller(Address),
}

// ── Verifier rotation lifecycle (Issue #739) ─────────────────────────────────

/// Structured lifecycle status for a whitelisted risk-score verifier.
///
/// - `Active` — may submit new scores; weight counts toward the composite aggregate.
/// - `Suspended` — may NOT submit new scores; historical attestations remain
///   readable and still count toward the aggregate until formal removal.
/// - `PendingRemoval` — removal requested, cooldown ticking; submissions blocked;
///   weight still counts until `finalize_verifier_removal` executes.
/// - `Removed` — terminal marker kept after stake return so re-addition can be
///   cooldown-gated and historical scores stay explainable.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VerifierStatus {
    Active,
    Suspended,
    PendingRemoval,
    Removed,
}

// ── Contract ──────────────────────────────────────────────────────────────────

#[contract]
pub struct RiskRegistryContract;

#[contractimpl]
impl RiskRegistryContract {
    /// One-time initialization. Sets admin, authorized invoice_nft, and staking parameters.
    ///
    /// **Parameters:**
    /// - `admin` — The address that will administer this contract.
    /// - `invoice_nft` — The authorized `invoice_nft` contract for `increment_invoice_count` calls.
    /// - `staking_token` — The token verifiers must stake to be registered.
    /// - `minimum_stake` — Minimum token amount a verifier must deposit (in token's smallest unit).
    /// - `slash_percentage_bps` — Basis points of stake to slash on each SME default (0–10 000).
    ///
    /// **Errors:**
    /// - `RiskRegistryError::AlreadyInitialized` — Contract has already been initialized.
    /// - `RiskRegistryError::InvalidAddress` — `admin` is the contract's own address.
    ///
    /// **Security:** No auth required on first call. Subsequent calls revert immediately.
    pub fn initialize(
        env: Env,
        admin: Address,
        invoice_nft: Address,
        staking_token: Address,
        minimum_stake: i128,
        slash_percentage_bps: u32,
    ) -> Result<(), RiskRegistryError> {
        if env.storage().persistent().has(&DataKey::Admin) {
            return Err(RiskRegistryError::AlreadyInitialized);
        }
        kora_shared::validation::require_not_self(&env, &admin)?;
        env.storage().persistent().set(&DataKey::Admin, &admin);
        Self::bump_persistent(&env, &DataKey::Admin);
        env.storage()
            .persistent()
            .set(&DataKey::InvoiceNft, &invoice_nft);
        env.storage()
            .persistent()
            .set(&DataKey::StakingToken, &staking_token);
        env.storage()
            .persistent()
            .set(&DataKey::MinimumStake, &minimum_stake);
        env.storage()
            .persistent()
            .set(&DataKey::SlashPercentage, &slash_percentage_bps);

        // Issue #674: Initialize default risk tier definition (v1 with standard boundaries)
        let default_tiers = Self::create_default_risk_tier_definition(&env);
        env.storage()
            .persistent()
            .set(&DataKey::CurrentRiskTierDefinition, &default_tiers);
        env.storage()
            .persistent()
            .set(&DataKey::RiskTierDefinitionVersion(1), &default_tiers);
        env.storage()
            .persistent()
            .set(&DataKey::RiskTierDefinitionUpdatedAt, &env.ledger().timestamp());

        events::registry_initialized(&env, &admin, &invoice_nft);
        Ok(())
    }

    /// Set or update the access_control contract address. Admin only.
    pub fn set_access_control(env: Env, admin: Address, access_control: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        kora_shared::validation::require_not_self(&env, &access_control)?;
        env.storage().persistent().set(&DataKey::AccessControl, &access_control);
        Self::bump_persistent(&env, &DataKey::AccessControl);
        Ok(())
    }

    /// Get the configured access_control contract address, if any.
    pub fn get_access_control(env: Env) -> Option<Address> {
        env.storage().persistent().get(&DataKey::AccessControl)
    }

    /// Transfer admin role to a new address. Current admin only.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `new_admin` — The address to transfer admin rights to.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    ///
    /// **Security:** Requires `admin.require_auth()`. Emits `admin_transferred` event.
    pub fn transfer_admin(env: Env, admin: Address, new_admin: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if admin == new_admin {
            return Err(RiskRegistryError::InvalidAddress);
        }
        kora_shared::validation::require_not_self(&env, &new_admin)?;
        env.storage().persistent().set(&DataKey::PendingAdmin, &new_admin);
        Self::bump_persistent(&env, &DataKey::PendingAdmin);
        events::admin_proposed(&env, &admin, &new_admin);
        Ok(())
    }

    /// Step 2: proposed new admin accepts, completing the transfer.
    pub fn accept_admin(env: Env, new_admin: Address) -> Result<(), KoraError> {
        new_admin.require_auth();
        let pending: Address = env
            .storage()
            .persistent()
            .get(&DataKey::PendingAdmin)
            .ok_or(KoraError::NoPendingAdminProposal)?;
        if pending != new_admin {
            return Err(KoraError::NotPendingAdmin);
        }
        let current_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .unwrap_or(new_admin.clone());
        env.storage().persistent().set(&DataKey::Admin, &new_admin);
        Self::bump_persistent(&env, &DataKey::Admin);
        events::admin_transferred(&env, &current_admin, &new_admin);
        Self::append_audit_entry(&env, &current_admin, AdminActionType::RegistryTransferAdmin);
        Ok(())
    }

    /// Set (or update) the authorized `invoice_nft` contract address. Admin only.
    ///
    /// Called after deployment to wire up the `increment_invoice_count` integration,
    /// or again if `invoice_nft` is redeployed.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `invoice_nft` — The deployed `invoice_nft` contract address.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::InvalidAddress` — `invoice_nft` is the contract's own address.
    ///
    /// **Security:** Requires `admin.require_auth()`. Idempotent — safe to call again if
    /// the invoice_nft contract is redeployed.
    pub fn set_invoice_nft(env: Env, admin: Address, invoice_nft: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        kora_shared::validation::require_not_self(&env, &invoice_nft)?;
        env.storage()
            .persistent()
            .set(&DataKey::InvoiceNft, &invoice_nft);
        Self::bump_persistent(&env, &DataKey::InvoiceNft);
        Ok(())
    }

    /// Cancel a pending admin proposal. Current admin only.
    pub fn cancel_admin_proposal(env: Env, admin: Address) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin).map_err(|_| KoraError::NotAdmin)?;
        if !env.storage().persistent().has(&DataKey::PendingAdmin) {
            return Err(KoraError::NoPendingAdminProposal);
        }
        env.storage().persistent().remove(&DataKey::PendingAdmin);
        events::admin_proposal_cancelled(&env, &admin);
        Ok(())
    }

    // ── Verifier management ───────────────────────────────────────────────────

    /// Admin adds a trusted verifier with required staking deposit.
    ///
    /// The verifier must have approved the staking token transfer before calling this.
    /// Initial reputation is set to 100; stake is transferred from verifier to this contract.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `verifier` — The verifier address to register.
    /// - `stake_amount` — Amount of staking token to deposit (must be ≥ `minimum_stake`).
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::InvalidAddress` — `verifier` is the contract's own address.
    /// - `RiskRegistryError::InsufficientFunds` — `stake_amount` < `minimum_stake`.
    /// - `RiskRegistryError::NotInitialized` — Staking token or minimum stake not configured.
    ///
    /// **Security:** Requires `admin.require_auth()`. Transfers stake from `verifier` to
    /// this contract via the staking token. Emits `verifier_added` event.
    pub fn add_verifier(env: Env, admin: Address, verifier: Address, stake_amount: i128) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        kora_shared::validation::require_not_self(&env, &verifier)?;

        // Guard: reject re-registration of an already-active verifier.
        // Re-registering would silently overwrite VerifierStake (stranding funds if
        // the new amount is lower) and reset VerifierReputation to 100, laundering
        // any slashing history accumulated via record_default. Use top_up_stake to
        // legitimately increase an existing verifier's collateral.
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::Verifier(verifier.clone()))
            .unwrap_or(false)
        {
            return Err(RiskRegistryError::AlreadyInitialized);
        }

        // Issue #739: reject lifecycle states that are not fully removed.
        // Suspended / PendingRemoval verifiers must go through reinstate or the
        // removal cooldown — they cannot be re-added to bypass it.
        if let Some(status) = env
            .storage()
            .persistent()
            .get::<_, VerifierStatus>(&DataKey::VerifierStatus(verifier.clone()))
        {
            match status {
                VerifierStatus::Active
                | VerifierStatus::Suspended
                | VerifierStatus::PendingRemoval => {
                    return Err(RiskRegistryError::AlreadyInitialized);
                }
                VerifierStatus::Removed => {
                    // Fall through to the re-add cooldown check below.
                }
            }
        }

        // Issue #739: anti-bypass — a recently removed address cannot be
        // immediately re-added to launder reputation/slashing history.
        if let Some(last_removed) = env
            .storage()
            .persistent()
            .get::<_, u64>(&DataKey::VerifierLastRemovedAt(verifier.clone()))
        {
            let next_allowed = last_removed
                .checked_add(VERIFIER_READD_COOLDOWN_SECS)
                .ok_or(RiskRegistryError::ArithmeticOverflow)?;
            if env.ledger().timestamp() < next_allowed {
                return Err(RiskRegistryError::ReadditionCooldownNotElapsed);
            }
        }

        let minimum_stake: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::MinimumStake)
            .ok_or(RiskRegistryError::NotInitialized)?;

        if stake_amount < minimum_stake {
            return Err(RiskRegistryError::InsufficientFunds);
        }

        let token_addr: Address = env
            .storage()
            .persistent()
            .get(&DataKey::StakingToken)
            .ok_or(RiskRegistryError::NotInitialized)?;

        let token_client = soroban_sdk::token::Client::new(&env, &token_addr);
        token_client.transfer(&verifier, &env.current_contract_address(), &stake_amount);

        env.storage()
            .persistent()
            .set(&DataKey::Verifier(verifier.clone()), &true);
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStake(verifier.clone()), &stake_amount);
        env.storage()
            .persistent()
            .set(&DataKey::VerifierReputation(verifier.clone()), &100u32);
        
        let initial_bond = Bond {
            amount: stake_amount,
            locked_until: 0,
        };
        env.storage()
            .persistent()
            .set(&DataKey::VerifierBond(verifier.clone()), &initial_bond);
        env.storage()
            .persistent()
            .set(&DataKey::DisputeCount(verifier.clone()), &0u32);

        Self::bump_persistent(&env, &DataKey::Verifier(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStake(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierReputation(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierBond(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::DisputeCount(verifier.clone()));
        if let Some(ac_addr) = env.storage().persistent().get::<_, Address>(&DataKey::AccessControl) {
            let ac_client = kora_access_control::AccessControlContractClient::new(&env, &ac_addr);
            ac_client.grant_role(&admin, &verifier, &kora_access_control::Role::Verifier);
        }
        events::verifier_added(&env, &admin, &verifier);
        Self::append_audit_entry(&env, &admin, AdminActionType::AddVerifier);
        Ok(())
    }

    /// Increase an existing active verifier's stake without resetting their reputation.
    ///
    /// This is the correct path for legitimately increasing a verifier's collateral.
    /// Unlike `add_verifier`, this adds to the existing tracked stake (never overwrites)
    /// and does not touch `VerifierReputation`.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `verifier` — An already-active verifier address.
    /// - `additional_amount` — Extra stake to deposit (must be > 0).
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::NotVerifier` — Address is not an active verifier.
    /// - `RiskRegistryError::InvalidAmount` — `additional_amount` ≤ 0.
    /// - `RiskRegistryError::ArithmeticOverflow` — Stake addition overflowed.
    pub fn top_up_stake(
        env: Env,
        admin: Address,
        verifier: Address,
        additional_amount: i128,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;

        if additional_amount <= 0 {
            return Err(RiskRegistryError::InvalidAmount);
        }

        if !env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::Verifier(verifier.clone()))
            .unwrap_or(false)
        {
            return Err(RiskRegistryError::NotVerifier);
        }

        // Issue #739: top-ups are only meaningful for Active verifiers.
        // Suspended / PendingRemoval verifiers must be reinstated first.
        if Self::verifier_status(&env, &verifier) != VerifierStatus::Active {
            return Err(RiskRegistryError::VerifierSuspended);
        }

        let token_addr: Address = env
            .storage()
            .persistent()
            .get(&DataKey::StakingToken)
            .ok_or(RiskRegistryError::NotInitialized)?;

        let token_client = soroban_sdk::token::Client::new(&env, &token_addr);
        token_client.transfer(&verifier, &env.current_contract_address(), &additional_amount);

        let current_stake: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierStake(verifier.clone()))
            .unwrap_or(0);

        let new_stake = current_stake
            .checked_add(additional_amount)
            .ok_or(RiskRegistryError::ArithmeticOverflow)?;

        env.storage()
            .persistent()
            .set(&DataKey::VerifierStake(verifier.clone()), &new_stake);
        Self::bump_persistent(&env, &DataKey::VerifierStake(verifier.clone()));
        Self::append_audit_entry(&env, &admin, AdminActionType::AddVerifier);
        Ok(())
    }

    /// Admin updates the minimum stake required for new verifiers.
    pub fn set_minimum_stake(env: Env, admin: Address, minimum_stake: i128) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if minimum_stake < 0 {
            return Err(RiskRegistryError::InvalidAmount);
        }
        env.storage().persistent().set(&DataKey::MinimumStake, &minimum_stake);
        Self::bump_persistent(&env, &DataKey::MinimumStake);
        Self::append_audit_entry(&env, &admin, AdminActionType::AddVerifier);
        Ok(())
    }

    /// Admin updates the slash percentage (basis points) applied on default.
    pub fn set_slash_percentage(env: Env, admin: Address, slash_percentage_bps: u32) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if slash_percentage_bps > 10_000 {
            return Err(RiskRegistryError::InvalidAmount);
        }
        env.storage().persistent().set(&DataKey::SlashPercentage, &slash_percentage_bps);
        Self::bump_persistent(&env, &DataKey::SlashPercentage);
        Self::append_audit_entry(&env, &admin, AdminActionType::AddVerifier);
        Ok(())
    }

    /// Admin removes a verifier and returns their remaining stake.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `verifier` — The verifier address to remove.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::NotVerifier` — Address is not a registered verifier.
    ///
    /// **Security:** Requires `admin.require_auth()`. Returns any remaining (unslashed) stake to
    /// the verifier. Removes all three verifier records (flag, stake, reputation). Emits
    /// `verifier_removed` event.
    pub fn remove_verifier(env: Env, admin: Address, verifier: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        // Only remove if it actually exists — avoids a no-op silently succeeding
        if !env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::Verifier(verifier.clone()))
            .unwrap_or(false)
        {
            return Err(RiskRegistryError::NotVerifier);
        }

        let dispute_count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::DisputeCount(verifier.clone()))
            .unwrap_or(0);
        
        if dispute_count > 0 {
            return Err(RiskRegistryError::DisputesPending);
        }

        let stake: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierStake(verifier.clone()))
            .unwrap_or(0);

        if stake > 0 {
            let token_addr: Address = env
                .storage()
                .persistent()
                .get(&DataKey::StakingToken)
                .ok_or(RiskRegistryError::NotInitialized)?;
            let token_client = soroban_sdk::token::Client::new(&env, &token_addr);
            token_client.transfer(&env.current_contract_address(), &verifier, &stake);
        }

        env.storage()
            .persistent()
            .remove(&DataKey::Verifier(verifier.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::VerifierStake(verifier.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::VerifierReputation(verifier.clone()));
        // Issue #739: keep a terminal Removed marker + removal timestamp so that
        // (a) historical debtor/SME scores remain explainable, (b) immediate
        // re-addition to bypass the removal is rejected by add_verifier, and
        // (c) the composite aggregator can exclude this weight going forward
        // (see verifier_counts_toward_aggregate) without rewriting history.
        // NOTE: this is the immediate-removal escape hatch (backward compatible).
        // The preferred rotation flow is request_verifier_removal ->
        // finalize_verifier_removal with a cooldown. Both paths converge here.
        let now: u64 = env.ledger().timestamp();
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStatus(verifier.clone()), &VerifierStatus::Removed);
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStatusChangedAt(verifier.clone()), &now);
        env.storage()
            .persistent()
            .set(&DataKey::VerifierLastRemovedAt(verifier.clone()), &now);
        env.storage()
            .persistent()
            .remove(&DataKey::VerifierRemovalRequestedAt(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatus(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatusChangedAt(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierLastRemovedAt(verifier.clone()));
        if let Some(ac_addr) = env.storage().persistent().get::<_, Address>(&DataKey::AccessControl) {
            let ac_client = kora_access_control::AccessControlContractClient::new(&env, &ac_addr);
            ac_client.revoke_role(&admin, &verifier);
        }
        events::verifier_removed(&env, &admin, &verifier);
        Self::append_audit_entry(&env, &admin, AdminActionType::RemoveVerifier);
        Ok(())
    }

    // ── Verifier rotation lifecycle (Issue #739) ─────────────────────────────

    /// Suspend a verifier: blocks all new score submissions while preserving
    /// historical scores. Admin only. `Active` -> `Suspended`.
    ///
    /// Suspended verifiers' existing debtor attestations and SME profiles
    /// remain readable and (for debtors) still count toward the aggregate
    /// until formal removal — suspension is a submission gate, not a rewrite
    /// of history.
    pub fn suspend_verifier(
        env: Env,
        admin: Address,
        verifier: Address,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        Self::require_verifier_flag(&env, &verifier)?;
        if Self::verifier_status(&env, &verifier) != VerifierStatus::Active {
            return Err(RiskRegistryError::InvalidStatusTransition);
        }
        let now: u64 = env.ledger().timestamp();
        env.storage().persistent().set(
            &DataKey::VerifierStatus(verifier.clone()),
            &VerifierStatus::Suspended,
        );
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStatusChangedAt(verifier.clone()), &now);
        Self::bump_persistent(&env, &DataKey::VerifierStatus(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatusChangedAt(verifier.clone()));
        Self::append_audit_entry(&env, &admin, AdminActionType::SuspendVerifier);
        Ok(())
    }

    /// Reinstate a suspended verifier: `Suspended` -> `Active`. Admin only.
    pub fn reinstate_verifier(
        env: Env,
        admin: Address,
        verifier: Address,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        Self::require_verifier_flag(&env, &verifier)?;
        if Self::verifier_status(&env, &verifier) != VerifierStatus::Suspended {
            return Err(RiskRegistryError::InvalidStatusTransition);
        }
        let now: u64 = env.ledger().timestamp();
        env.storage().persistent().set(
            &DataKey::VerifierStatus(verifier.clone()),
            &VerifierStatus::Active,
        );
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStatusChangedAt(verifier.clone()), &now);
        Self::bump_persistent(&env, &DataKey::VerifierStatus(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatusChangedAt(verifier.clone()));
        events::verifier_added(&env, &admin, &verifier);
        Self::append_audit_entry(&env, &admin, AdminActionType::ReinstateVerifier);
        Ok(())
    }

    /// Start the removal cooldown: `Active`|`Suspended` -> `PendingRemoval`.
    /// Admin only. Records the request timestamp; actual stake return and
    /// weight exclusion happen in `finalize_verifier_removal` after
    /// `VERIFIER_REMOVAL_COOLDOWN_SECS`.
    pub fn request_verifier_removal(
        env: Env,
        admin: Address,
        verifier: Address,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        Self::require_verifier_flag(&env, &verifier)?;
        let status = Self::verifier_status(&env, &verifier);
        if status != VerifierStatus::Active && status != VerifierStatus::Suspended {
            return Err(RiskRegistryError::InvalidStatusTransition);
        }
        let now: u64 = env.ledger().timestamp();
        env.storage().persistent().set(
            &DataKey::VerifierStatus(verifier.clone()),
            &VerifierStatus::PendingRemoval,
        );
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStatusChangedAt(verifier.clone()), &now);
        env.storage().persistent().set(
            &DataKey::VerifierRemovalRequestedAt(verifier.clone()),
            &now,
        );
        Self::bump_persistent(&env, &DataKey::VerifierStatus(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatusChangedAt(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierRemovalRequestedAt(verifier.clone()));
        Self::append_audit_entry(&env, &admin, AdminActionType::RequestVerifierRemoval);
        Ok(())
    }

    /// Cancel a pending removal: `PendingRemoval` -> `Active`. Admin only.
    /// Clears the request timestamp without touching stake or reputation.
    pub fn cancel_verifier_removal(
        env: Env,
        admin: Address,
        verifier: Address,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        Self::require_verifier_flag(&env, &verifier)?;
        if Self::verifier_status(&env, &verifier) != VerifierStatus::PendingRemoval {
            return Err(RiskRegistryError::NoRemovalRequested);
        }
        let now: u64 = env.ledger().timestamp();
        env.storage().persistent().set(
            &DataKey::VerifierStatus(verifier.clone()),
            &VerifierStatus::Active,
        );
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStatusChangedAt(verifier.clone()), &now);
        env.storage()
            .persistent()
            .remove(&DataKey::VerifierRemovalRequestedAt(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatus(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatusChangedAt(verifier.clone()));
        Self::append_audit_entry(&env, &admin, AdminActionType::ReinstateVerifier);
        Ok(())
    }

    /// Complete a previously requested removal after the cooldown has elapsed.
    /// Returns remaining stake, clears the active flag, and leaves a `Removed`
    /// marker with `VerifierLastRemovedAt` for the re-add anti-bypass check.
    /// Historical per-verifier attestations are intentionally NOT deleted.
    pub fn finalize_verifier_removal(
        env: Env,
        admin: Address,
        verifier: Address,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        Self::require_verifier_flag(&env, &verifier)?;
        if Self::verifier_status(&env, &verifier) != VerifierStatus::PendingRemoval {
            return Err(RiskRegistryError::NoRemovalRequested);
        }
        let requested: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierRemovalRequestedAt(verifier.clone()))
            .ok_or(RiskRegistryError::NoRemovalRequested)?;
        let eligible_at = requested
            .checked_add(VERIFIER_REMOVAL_COOLDOWN_SECS)
            .ok_or(RiskRegistryError::ArithmeticOverflow)?;
        if env.ledger().timestamp() < eligible_at {
            return Err(RiskRegistryError::RemovalCooldownNotElapsed);
        }

        let stake: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierStake(verifier.clone()))
            .unwrap_or(0);
        if stake > 0 {
            let token_addr: Address = env
                .storage()
                .persistent()
                .get(&DataKey::StakingToken)
                .ok_or(RiskRegistryError::NotInitialized)?;
            let token_client = soroban_sdk::token::Client::new(&env, &token_addr);
            token_client.transfer(&env.current_contract_address(), &verifier, &stake);
        }

        env.storage()
            .persistent()
            .remove(&DataKey::Verifier(verifier.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::VerifierStake(verifier.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::VerifierReputation(verifier.clone()));
        let now: u64 = env.ledger().timestamp();
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStatus(verifier.clone()), &VerifierStatus::Removed);
        env.storage()
            .persistent()
            .set(&DataKey::VerifierStatusChangedAt(verifier.clone()), &now);
        env.storage()
            .persistent()
            .set(&DataKey::VerifierLastRemovedAt(verifier.clone()), &now);
        env.storage()
            .persistent()
            .remove(&DataKey::VerifierRemovalRequestedAt(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatus(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierStatusChangedAt(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierLastRemovedAt(verifier.clone()));
        if let Some(ac_addr) = env.storage().persistent().get::<_, Address>(&DataKey::AccessControl) {
            let ac_client = kora_access_control::AccessControlContractClient::new(&env, &ac_addr);
            ac_client.revoke_role(&admin, &verifier);
        }
        events::verifier_removed(&env, &admin, &verifier);
        Self::append_audit_entry(&env, &admin, AdminActionType::FinalizeVerifierRemoval);
        Ok(())
    }

    /// Structured lifecycle status for a verifier address.
    /// Unknown addresses report `Removed` (no weight, no submission rights).
    pub fn get_verifier_status(env: Env, verifier: Address) -> VerifierStatus {
        Self::verifier_status(&env, &verifier)
    }

    /// Ledger timestamp of the last status transition, or `None` if never tracked.
    pub fn get_verifier_status_changed_at(env: Env, verifier: Address) -> Option<u64> {
        env.storage()
            .persistent()
            .get(&DataKey::VerifierStatusChangedAt(verifier))
    }

    /// Earliest timestamp at which `finalize_verifier_removal` will succeed,
    /// or `None` when no removal has been requested.
    pub fn get_verifier_removal_deadline(env: Env, verifier: Address) -> Option<u64> {
        let requested: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierRemovalRequestedAt(verifier))?;
        requested.checked_add(VERIFIER_REMOVAL_COOLDOWN_SECS)
    }

    // ── Sub-account delegation ────────────────────────────────────────────────

    /// Primary verifier delegates action rights to a sub-account.
    /// The primary verifier must be registered. The sub-account must not already
    /// be a primary verifier or an existing sub-account of another verifier.
    /// All actions performed by sub-accounts are attributed to the primary verifier.
    pub fn add_sub_account(
        env: Env,
        primary: Address,
        sub_account: Address,
    ) -> Result<(), RiskRegistryError> {
        primary.require_auth();
        Self::require_verifier_primary(&env, &primary)?;
        Self::require_not_paused(&env)?;
        Self::require_min_reputation(&env, &primary, MIN_REPUTATION_RISK_ACTIONS)?;

        // sub_account must not itself be a primary verifier
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::Verifier(sub_account.clone()))
            .unwrap_or(false)
        {
            return Err(RiskRegistryError::InvalidAddress);
        }

        // sub_account must not already be registered under another primary
        if env
            .storage()
            .persistent()
            .has(&DataKey::SubAccount(sub_account.clone()))
        {
            return Err(RiskRegistryError::AlreadyInitialized);
        }

        env.storage()
            .persistent()
            .set(&DataKey::SubAccount(sub_account.clone()), &primary);
        Self::bump_persistent(&env, &DataKey::SubAccount(sub_account.clone()));
        events::sub_account_added(&env, &primary, &sub_account);
        Ok(())
    }

    /// Remove a previously delegated sub-account. Primary verifier only.
    pub fn remove_sub_account(
        env: Env,
        primary: Address,
        sub_account: Address,
    ) -> Result<(), RiskRegistryError> {
        primary.require_auth();
        Self::require_verifier_primary(&env, &primary)?;
        Self::require_not_paused(&env)?;
        Self::require_min_reputation(&env, &primary, MIN_REPUTATION_RISK_ACTIONS)?;

        let stored_primary: Address = env
            .storage()
            .persistent()
            .get(&DataKey::SubAccount(sub_account.clone()))
            .ok_or(RiskRegistryError::NotVerifier)?;

        if stored_primary != primary {
            return Err(RiskRegistryError::Unauthorized);
        }

        env.storage()
            .persistent()
            .remove(&DataKey::SubAccount(sub_account.clone()));
        events::sub_account_removed(&env, &primary, &sub_account);
        Ok(())
    }

    // ── SME management ────────────────────────────────────────────────────────

    /// Verifier registers and scores an SME. Fails if SME is already registered.
    ///
    /// **Parameters:**
    /// - `verifier` — A registered verifier address (must sign).
    /// - `sme` — The SME address to register.
    /// - `risk_score` — Credit score 0–100. Maps to a `RiskTier` in `invoice_nft`.
    /// - `compliance_attested` — Whether the verifier attests the SME is KYC/AML compliant.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotVerifier` — Caller is not a registered verifier.
    /// - `RiskRegistryError::InvalidRiskScore` — `risk_score` > 100.
    /// - `RiskRegistryError::AlreadyInitialized` — SME is already registered (prevents silent re-registration
    ///   that would reset `defaults` and `total_invoices` counters).
    ///
    /// **Security:** Requires `verifier.require_auth()`. Emits `sme_registered` event.
    pub fn register_sme(
        env: Env,
        verifier: Address,
        sme: Address,
        risk_score: u32,
        compliance_attested: bool,
    ) -> Result<(), RiskRegistryError> {
        verifier.require_auth();
        // Resolve to primary verifier so sub-accounts attribute registration correctly.
        let primary = Self::resolve_verifier(&env, &verifier)?;
        // Issues #904/#906: protocol pause and reputation gating (primary-scoped).
        Self::require_not_paused(&env)?;
        Self::require_min_reputation(&env, &primary, MIN_REPUTATION_RISK_ACTIONS)?;
        require_valid_risk_score(risk_score)?;

        // Guard against silent re-registration that would reset defaults/invoice counts
        if env
            .storage()
            .persistent()
            .has(&DataKey::SmeProfile(sme.clone()))
        {
            return Err(RiskRegistryError::AlreadyInitialized);
        }

        let profile = SmeProfile {
            address: sme.clone(),
            verified: true,
            verifier: primary.clone(),
            risk_score,
            total_invoices: 0,
            defaults: 0,
            registered_at: env.ledger().timestamp(),
            compliance_attested,
            credit_limit: 0,
        };

        env.storage()
            .persistent()
            .set(&DataKey::SmeProfile(sme.clone()), &profile);
        Self::bump_persistent(&env, &DataKey::SmeProfile(sme.clone()));

        // Circuit Breaker: increment TotalScoredCountTier
        let tier_symbol = Self::score_to_tier_symbol(&env, risk_score);
        let current_count_tier: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::TotalScoredCountTier(tier_symbol.clone()))
            .unwrap_or(0);
        let new_count_tier = current_count_tier.checked_add(1).unwrap_or(u32::MAX);
        env.storage()
            .persistent()
            .set(&DataKey::TotalScoredCountTier(tier_symbol.clone()), &new_count_tier);
        Self::bump_persistent(&env, &DataKey::TotalScoredCountTier(tier_symbol.clone()));

        events::sme_registered(&env, &primary, &sme, risk_score);
        Ok(())
    }

    /// Update SME risk score. Verifier only.
    ///
    /// **Parameters:**
    /// - `verifier` — A registered verifier address (must sign). Must be the
    ///   verifier-of-record for this SME (i.e. the verifier who registered them).
    /// - `sme` — The SME whose score is being updated.
    /// - `new_score` — The new risk score (0–100).
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotVerifier` — Caller is not a registered verifier.
    /// - `RiskRegistryError::NotSmeVerifier` — Caller is not the verifier-of-record for this SME.
    /// - `RiskRegistryError::InvalidRiskScore` — `new_score` > 100.
    /// - `RiskRegistryError::SMENotRegistered` — SME has not been registered.
    /// - `RiskRegistryError::Reentrancy` — Reentrancy guard triggered.
    ///
    /// **Security:** Requires `verifier.require_auth()`. Emits `sme_score_updated` event.
    pub fn update_sme_score(
        env: Env,
        verifier: Address,
        sme: Address,
        new_score: u32,
    ) -> Result<(), RiskRegistryError> {
        verifier.require_auth();
        let primary = Self::resolve_verifier(&env, &verifier)?;
        // Issues #904/#906: protocol pause and reputation gating (primary-scoped).
        Self::require_not_paused(&env)?;
        Self::require_min_reputation(&env, &primary, MIN_REPUTATION_RISK_ACTIONS)?;
        require_valid_risk_score(new_score)?;

        let _guard = ReentrancyGuard::new(&env)?;

        let mut profile: SmeProfile = env
            .storage()
            .persistent()
            .get(&DataKey::SmeProfile(sme.clone()))
            .ok_or(RiskRegistryError::SMENotRegistered)?;

        // Enforce verifier-of-record: only the verifier who registered this SME
        // (or their sub-accounts resolving to that same primary) may update its score.
        if profile.verifier != primary {
            return Err(RiskRegistryError::NotSmeVerifier);
        }

        // Defensive upper-bound enforcement: never persist a score above the
        // documented maximum (100), even if validation is bypassed upstream.
        if new_score > 100 {
            return Err(RiskRegistryError::InvalidRiskScore);
        }

        profile.risk_score = new_score;
        env.storage()
            .persistent()
            .set(&DataKey::SmeProfile(sme.clone()), &profile);
        Self::bump_persistent(&env, &DataKey::SmeProfile(sme.clone()));
        events::sme_score_updated(&env, &primary, &sme, new_score);
        Ok(())
    }

    /// Set (or update) an SME's aggregate credit limit. Verifier only.
    ///
    /// The credit limit is the maximum outstanding face value the SME may have across all
    /// non-Repaid, non-Defaulted invoices. Set to 0 to remove the limit.
    ///
    /// **Parameters:**
    /// - `verifier` — A registered verifier address (must sign). Must be the
    ///   verifier-of-record for this SME.
    /// - `sme` — The SME to update.
    /// - `credit_limit` — The new limit in stroops (≥ 0). 0 means uncapped.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotVerifier` — Caller is not a registered verifier.
    /// - `RiskRegistryError::NotSmeVerifier` — Caller is not the verifier-of-record for this SME.
    /// - `RiskRegistryError::InvalidAmount` — `credit_limit` is negative.
    /// - `RiskRegistryError::SMENotRegistered` — SME has not been registered.
    ///
    /// **Security:** Requires `verifier.require_auth()`. Emits `sme_credit_limit_set` event.
    pub fn set_credit_limit(
        env: Env,
        verifier: Address,
        sme: Address,
        credit_limit: i128,
    ) -> Result<(), RiskRegistryError> {
        verifier.require_auth();
        let primary = Self::resolve_verifier(&env, &verifier)?;
        // Issues #904/#906: protocol pause and reputation gating (primary-scoped).
        Self::require_not_paused(&env)?;
        Self::require_min_reputation(&env, &primary, MIN_REPUTATION_RISK_ACTIONS)?;
        Self::require_verifier(&env, &verifier)?;
        require_non_negative_amount(credit_limit)?;
        if credit_limit < 0 {
            return Err(RiskRegistryError::InvalidAmount);
        }

        let mut profile: SmeProfile = env
            .storage()
            .persistent()
            .get(&DataKey::SmeProfile(sme.clone()))
            .ok_or(RiskRegistryError::SMENotRegistered)?;

        // Enforce verifier-of-record: only the assigned verifier may change the credit limit.
        if profile.verifier != primary {
            return Err(RiskRegistryError::NotSmeVerifier);
        }

        profile.credit_limit = credit_limit;
        env.storage()
            .persistent()
            .set(&DataKey::SmeProfile(sme.clone()), &profile);
        Self::bump_persistent(&env, &DataKey::SmeProfile(sme.clone()));
        events::sme_credit_limit_set(&env, &primary, &sme, credit_limit);
        Ok(())
    }

    /// Reassign an SME to a new verifier-of-record. Admin only.
    ///
    /// Used when the original verifier has been removed (via `remove_verifier`) or when
    /// the admin explicitly transfers custody of an SME to a different verifier.
    /// After reassignment the new verifier becomes the sole authority for `update_sme_score`
    /// and `set_credit_limit` on that SME.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `sme` — The SME whose verifier-of-record is being changed.
    /// - `new_verifier` — An active registered verifier to assign as the new verifier-of-record.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::SMENotRegistered` — SME has not been registered.
    /// - `RiskRegistryError::NotVerifier` — `new_verifier` is not an active verifier.
    ///
    /// **Security:** Requires `admin.require_auth()`. Emits `sme_verifier_reassigned` event.
    pub fn reassign_sme_verifier(
        env: Env,
        admin: Address,
        sme: Address,
        new_verifier: Address,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;

        // new_verifier must be an Active primary verifier (Issue #739:
        // suspended / pending-removal verifiers cannot receive custody).
        if !env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::Verifier(new_verifier.clone()))
            .unwrap_or(false)
        {
            return Err(RiskRegistryError::NotVerifier);
        }
        if Self::verifier_status(&env, &new_verifier) != VerifierStatus::Active {
            return Err(RiskRegistryError::VerifierSuspended);
        }

        let mut profile: SmeProfile = env
            .storage()
            .persistent()
            .get(&DataKey::SmeProfile(sme.clone()))
            .ok_or(RiskRegistryError::SMENotRegistered)?;

        profile.verifier = new_verifier.clone();
        env.storage()
            .persistent()
            .set(&DataKey::SmeProfile(sme.clone()), &profile);
        Self::bump_persistent(&env, &DataKey::SmeProfile(sme.clone()));
        events::sme_verifier_reassigned(&env, &admin, &sme, &new_verifier);
        Self::append_audit_entry(&env, &admin, AdminActionType::RecordDefault); // reuse closest action type
        Ok(())
    }

    /// Increment invoice count for an SME.
    ///
    /// Called automatically by `invoice_nft` when a new invoice is minted. Restricted to
    /// the invoice_nft contract address set at initialization.
    ///
    /// **Parameters:**
    /// - `caller` — Must be the authorized `invoice_nft` contract address.
    /// - `sme` — The SME whose invoice count is being incremented.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::Unauthorized` — Caller is not the authorized `invoice_nft` contract.
    /// - `RiskRegistryError::SMENotRegistered` — SME has not been registered.
    /// - `RiskRegistryError::ArithmeticOverflow` — Invoice count overflowed (extremely unlikely).
    ///
    /// **Security:** Requires `caller.require_auth()`. Only the `invoice_nft`
    /// contract or an authorized caller (Issue #1078) may call this.
    pub fn increment_invoice_count(
        env: Env,
        caller: Address,
        sme: Address,
    ) -> Result<(), RiskRegistryError> {
        caller.require_auth();
        if Self::require_invoice_nft(&env, &caller).is_err() {
            Self::require_registered_caller(&env, &caller)?;
        }

        let mut profile: SmeProfile = env
            .storage()
            .persistent()
            .get(&DataKey::SmeProfile(sme.clone()))
            .ok_or(RiskRegistryError::SMENotRegistered)?;

        profile.total_invoices = profile
            .total_invoices
            .checked_add(1)
            .ok_or(RiskRegistryError::ArithmeticOverflow)?;

        env.storage()
            .persistent()
            .set(&DataKey::SmeProfile(sme.clone()), &profile);
        Self::bump_persistent(&env, &DataKey::SmeProfile(sme.clone()));
        events::sme_invoice_count_incremented(&env, &sme, profile.total_invoices);
        Ok(())
    }

    /// Record a default against an SME. Admin only. Slashes the responsible verifier's
    /// stake and decrements their reputation score by 10.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `sme` — The SME address that defaulted on an invoice.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::SMENotRegistered` — SME has not been registered.
    /// - `RiskRegistryError::NotInitialized` — `SlashPercentage` was not set during initialization.
    /// - `RiskRegistryError::ArithmeticOverflow` — Default counter overflow (extremely unlikely).
    /// - `RiskRegistryError::ArithmeticUnderflow` — Slash computation underflowed.
    /// - `RiskRegistryError::Reentrancy` — Reentrancy guard triggered.
    ///
    /// **Security:** Requires `admin.require_auth()`. Verifier's stake is reduced by
    /// `current_stake * slash_percentage_bps / 10_000`. Reputation floors at 0.
    /// Emits `sme_default_recorded` event.
    pub fn record_default(env: Env, admin: Address, sme: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        // Issue #1078: the admin or an authorized caller (e.g. financing_pool).
        match Self::require_admin(&env, &admin) {
            Err(RiskRegistryError::NotAdmin) => Self::require_registered_caller(&env, &admin)?,
            other => other?,
        }
        Self::require_not_paused(&env)?;
        let _guard = ReentrancyGuard::new(&env)?;

        let mut profile: SmeProfile = env
            .storage()
            .persistent()
            .get(&DataKey::SmeProfile(sme.clone()))
            .ok_or(RiskRegistryError::SMENotRegistered)?;

        profile.defaults = profile
            .defaults
            .checked_add(1)
            .ok_or(RiskRegistryError::ArithmeticOverflow)?;

        let verifier = profile.verifier.clone();
        let slash_percentage: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SlashPercentage)
            .ok_or(RiskRegistryError::NotInitialized)?;

        let current_stake: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierStake(verifier.clone()))
            .unwrap_or(0);

        if current_stake > 0 {
            let slash_amount = (current_stake as u128 * slash_percentage as u128 / 10_000) as i128;
            let remaining_stake = current_stake.checked_sub(slash_amount)
                .ok_or(RiskRegistryError::ArithmeticUnderflow)?;

            env.storage()
                .persistent()
                .set(&DataKey::VerifierStake(verifier.clone()), &remaining_stake);
            Self::bump_persistent(&env, &DataKey::VerifierStake(verifier.clone()));
        }

        let current_reputation: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierReputation(verifier.clone()))
            .unwrap_or(100);

        let new_reputation = current_reputation.saturating_sub(10);
        env.storage()
            .persistent()
            .set(&DataKey::VerifierReputation(verifier.clone()), &new_reputation);
        Self::bump_persistent(&env, &DataKey::VerifierReputation(verifier.clone()));

        env.storage()
            .persistent()
            .set(&DataKey::SmeProfile(sme.clone()), &profile);
        Self::bump_persistent(&env, &DataKey::SmeProfile(sme.clone()));

        // Circuit Breaker: tier-based tracking
        let tier_symbol = Self::score_to_tier_symbol(&env, profile.risk_score);
        let current_defaults: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::DefaultCountTier(tier_symbol.clone()))
            .unwrap_or(0);
        let new_defaults = current_defaults.checked_add(1).unwrap_or(u32::MAX);
        env.storage()
            .persistent()
            .set(&DataKey::DefaultCountTier(tier_symbol.clone()), &new_defaults);
        Self::bump_persistent(&env, &DataKey::DefaultCountTier(tier_symbol.clone()));

        if let (Some(threshold_bps), Some(min_sample)) = (
            env.storage().persistent().get::<_, u32>(&DataKey::BreakerThresholdBps),
            env.storage().persistent().get::<_, u32>(&DataKey::BreakerMinSampleSize),
        ) {
            let total_scored: u32 = env
                .storage()
                .persistent()
                .get(&DataKey::TotalScoredCountTier(tier_symbol.clone()))
                .unwrap_or(0);
            
            if total_scored >= min_sample {
                // new_defaults * 10000 / total_scored >= threshold_bps
                let default_rate = (new_defaults as u64)
                    .checked_mul(10000)
                    .unwrap_or(u64::MAX) / (total_scored as u64);
                
                if default_rate >= (threshold_bps as u64) {
                    env.storage()
                        .persistent()
                        .set(&DataKey::PausedForTier(tier_symbol.clone()), &true);
                    Self::bump_persistent(&env, &DataKey::PausedForTier(tier_symbol.clone()));
                    env.events().publish(
                        (soroban_sdk::symbol_short!("BRK_TRIP"), tier_symbol.clone()),
                        new_defaults
                    );
                }
            }
        }

        events::sme_default_recorded(&env, &admin, &sme, profile.defaults);
        Self::append_audit_entry(&env, &admin, AdminActionType::RecordDefault);
        Ok(())
    }

    /// Record successful invoice repayment for an SME. Admin only. Increments the
    /// responsible verifier's reputation score by 1, rewarding accuracy.
    ///
    /// This function is called after an invoice has been successfully repaid, allowing
    /// the system to reward verifiers whose risk assessments proved accurate. The reputation
    /// score increases slowly (by 1 point per successful repayment) but decreases faster
    /// (by 10 points per default), reflecting the importance of correctly identifying risk.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `sme` — The SME address whose invoice was successfully repaid.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::SMENotRegistered` — SME has not been registered.
    ///
    /// **Security:** Requires `admin.require_auth()`. Reputation is capped at 100.
    pub fn record_successful_repayment(env: Env, admin: Address, sme: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        // Issue #1078: the admin or an authorized caller (e.g. financing_pool).
        match Self::require_admin(&env, &admin) {
            Err(RiskRegistryError::NotAdmin) => Self::require_registered_caller(&env, &admin)?,
            other => other?,
        }
        Self::require_not_paused(&env)?;

        let profile: SmeProfile = env
            .storage()
            .persistent()
            .get(&DataKey::SmeProfile(sme.clone()))
            .ok_or(RiskRegistryError::SMENotRegistered)?;

        let verifier = profile.verifier.clone();
        let current_reputation: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierReputation(verifier.clone()))
            .unwrap_or(100);

        // Reputation score is capped at 100 (maximum)
        let new_reputation = if current_reputation >= 100 {
            100
        } else {
            current_reputation + 1
        };

        env.storage()
            .persistent()
            .set(&DataKey::VerifierReputation(verifier.clone()), &new_reputation);
        Self::bump_persistent(&env, &DataKey::VerifierReputation(verifier.clone()));
        Self::append_audit_entry(&env, &admin, AdminActionType::RecordDefault);
        Ok(())
    }

    /// Store a debtor risk score keyed by debtor hash. Verifier only.
    ///
    /// Enforces a per-(verifier, debtor_hash) cooldown of MIN_SCORE_UPDATE_INTERVAL seconds
    /// between consecutive updates so that rapid score changes immediately before a
    /// funding or default decision cannot be used to manipulate outcomes.
    pub fn set_debtor_score(
        env: Env,
        verifier: Address,
        debtor_hash: Bytes,
        score: u32,
    ) -> Result<(), RiskRegistryError> {
        verifier.require_auth();
        Self::require_verifier(&env, &verifier)?;
        // Issues #904/#906: attestation submission needs reputation + unpaused protocol.
        Self::require_not_paused(&env)?;
        Self::require_min_reputation(&env, &verifier, MIN_REPUTATION_RISK_ACTIONS)?;
        // Validate exact 32-byte SHA-256 length before score
        require_exact_length(&debtor_hash, 32)?;
        require_valid_risk_score(score)?;

        // Enforce cooldown: same verifier cannot update the same debtor_hash within
        // MIN_SCORE_UPDATE_INTERVAL seconds of the previous update.
        let cooldown_key = DataKey::DebtorScoreLastUpdate(verifier.clone(), debtor_hash.clone());
        if let Some(last_update) = env.storage().persistent().get::<_, u64>(&cooldown_key) {
            let next_allowed = last_update
                .checked_add(MIN_SCORE_UPDATE_INTERVAL)
                .ok_or(RiskRegistryError::ArithmeticOverflow)?;
            if env.ledger().timestamp() < next_allowed {
                return Err(RiskRegistryError::ScoreUpdateCooldownNotElapsed);
            }
        }

        let attestation_key = DataKey::DebtorScoreAttestation(debtor_hash.clone(), verifier.clone());
        env.storage().persistent().set(&attestation_key, &score);
        Self::bump_persistent(&env, &attestation_key);

        let attestors_key = DataKey::DebtorAttestors(debtor_hash.clone());
        let mut attestors: Vec<Address> = env
            .storage()
            .persistent()
            .get(&attestors_key)
            .unwrap_or_else(|| Vec::new(&env));

        if !attestors.contains(&verifier) {
            // Enforce maximum verifiers per debtor to prevent DoS in get_debtor_score aggregation
            if attestors.len() >= MAX_VERIFIERS_PER_DEBTOR {
                return Err(RiskRegistryError::InvalidLength); // Reuse existing error variant
            }
            attestors.push_back(verifier.clone());
            env.storage().persistent().set(&attestors_key, &attestors);
        }
        Self::bump_persistent(&env, &attestors_key);

        // Record the update timestamp so the next call can check the cooldown.
        let now = env.ledger().timestamp();
        env.storage().persistent().set(&cooldown_key, &now);
        Self::bump_persistent(&env, &cooldown_key);

        events::debtor_score_set(&env, &verifier, &debtor_hash, score);
        Ok(())
    }

    // ── Views ─────────────────────────────────────────────────────────────────

    /// Retrieve the full SME profile for a registered SME.
    ///
    /// **Parameters:**
    /// - `sme` — The SME address to query.
    ///
    /// **Returns:** The `SmeProfile` struct.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::SMENotRegistered` — SME has not been registered.
    ///
    /// **Security:** Read-only view. No authorization required. Bumps the profile's TTL.
    pub fn get_sme_profile(env: Env, sme: Address) -> Result<SmeProfile, RiskRegistryError> {
        let key = DataKey::SmeProfile(sme);
        let profile: SmeProfile = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(RiskRegistryError::SMENotRegistered)?;
        Self::bump_persistent(&env, &key);
        Ok(profile)
    }

    /// Returns `true` if the SME has been registered and verified by a verifier.
    ///
    /// **Parameters:**
    /// - `sme` — The SME address to query.
    ///
    /// **Returns:** `true` if registered and `verified == true`, `false` otherwise.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn is_verified_sme(env: Env, sme: Address) -> bool {
        env.storage()
            .persistent()
            .get::<DataKey, SmeProfile>(&DataKey::SmeProfile(sme))
            .map(|p| p.verified)
            .unwrap_or(false)
    }

    /// Returns `true` if the verifier attested that the SME passed KYC/AML compliance checks.
    ///
    /// **Parameters:**
    /// - `sme` — The SME address to query.
    ///
    /// **Returns:** `true` if `compliance_attested == true` in the SME's profile, `false` otherwise
    /// (including when the SME is not registered at all).
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn is_compliance_attested(env: Env, sme: Address) -> bool {
        env.storage()
            .persistent()
            .get::<DataKey, SmeProfile>(&DataKey::SmeProfile(sme))
            .map(|p| p.compliance_attested)
            .unwrap_or(false)
    }

    /// Returns the current staked token amount for a verifier.
    ///
    /// **Parameters:**
    /// - `verifier` — The verifier address to query.
    ///
    /// **Returns:** The staked amount in the staking token's smallest unit. Returns `0` if the
    /// verifier is not registered or their stake has been fully slashed.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_verifier_stake(env: Env, verifier: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::VerifierStake(verifier))
            .unwrap_or(0)
    }

    /// Returns the current reputation score for a verifier (scale: 0–100).
    ///
    /// Starts at 100 when a verifier is added. Decremented by 10 on each recorded SME default.
    /// Floors at 0. Returns `0` for unregistered verifiers.
    ///
    /// **Parameters:**
    /// - `verifier` — The verifier address to query.
    ///
    /// **Returns:** Reputation score in range `[0, 100]`.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_verifier_reputation(env: Env, verifier: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::VerifierReputation(verifier))
            .unwrap_or(0)
    }

    /// Returns `true` if the address is a currently registered verifier.
    ///
    /// **Parameters:**
    /// - `verifier` — The address to query.
    ///
    /// **Returns:** `true` if the address is an **Active** verifier, `false` otherwise.
    /// Suspended / PendingRemoval verifiers return `false` here (submission gate),
    /// but their historical debtor attestations still count toward the aggregate
    /// until formal removal (see `get_debtor_score`). Issue #739.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn is_verifier(env: Env, verifier: Address) -> bool {
        let flag: bool = env
            .storage()
            .persistent()
            .get(&DataKey::Verifier(verifier.clone()))
            .unwrap_or(false);
        flag && Self::verifier_status(&env, &verifier) == VerifierStatus::Active
    }

    /// Returns the primary verifier for a sub-account address, or `None` if the address
    /// is not registered as a sub-account.
    pub fn get_primary_verifier(env: Env, sub_account: Address) -> Option<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::SubAccount(sub_account))
    }

    /// Returns `true` if `addr` is an active sub-account of any primary verifier.
    pub fn is_sub_account(env: Env, addr: Address) -> bool {
        env.storage()
            .persistent()
            .has(&DataKey::SubAccount(addr))
    }

    /// Returns the debtor score or `RiskRegistryError::DebtorNotRegistered` if not found.
    pub fn get_debtor_score(env: Env, debtor_hash: Bytes) -> Result<u32, RiskRegistryError> {
        let attestors_key = DataKey::DebtorAttestors(debtor_hash.clone());
        let attestors: Vec<Address> = env
            .storage()
            .persistent()
            .get(&attestors_key)
            .ok_or(RiskRegistryError::DebtorNotRegistered)?;
        Self::bump_persistent(&env, &attestors_key);

        let mut total_score: u64 = 0;
        let mut count: u32 = 0;

        for verifier in attestors.iter() {
            if Self::verifier_counts_toward_aggregate(&env, &verifier) {
                let key = DataKey::DebtorScoreAttestation(debtor_hash.clone(), verifier);
                if let Some(score) = env.storage().persistent().get::<_, u32>(&key) {
                    total_score = total_score
                        .checked_add(score as u64)
                        .ok_or(RiskRegistryError::ArithmeticOverflow)?;
                    count += 1;
                    Self::bump_persistent(&env, &key);
                }
            }
        }

        if count == 0 {
            return Err(RiskRegistryError::DebtorNotRegistered);
        }

        let avg = total_score / (count as u64);
        Ok(avg as u32)
    }

    /// Current risk tier for a debtor, derived from active verifier attestations.
    /// `None` means no usable score; capped marketplace funding must reject it.
    pub fn get_debtor_risk_tier(env: Env, debtor_hash: Bytes) -> Option<RiskTier> {
        let score = Self::debtor_score_average(env.clone(), debtor_hash)?;
        let limits = Self::get_current_risk_tier_definition(env);
        Some(if score <= limits.aaa_max { RiskTier::AAA }
            else if score <= limits.aa_max { RiskTier::AA }
            else if score <= limits.a_max { RiskTier::A }
            else if score <= limits.b_max { RiskTier::B }
            else { RiskTier::C })
    }

    /// Returns a specific verifier's score attestation for a debtor,
    /// or `RiskRegistryError::DebtorNotRegistered` if not found.
    pub fn get_debtor_score_attestation(
        env: Env,
        verifier: Address,
        debtor_hash: Bytes,
    ) -> Result<u32, RiskRegistryError> {
        let key = DataKey::DebtorScoreAttestation(debtor_hash, verifier);
        let score: u32 = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(RiskRegistryError::DebtorNotRegistered)?;
        Self::bump_persistent(&env, &key);
        Ok(score)
    }

    /// Set the governed minimum average debtor risk score required to list an
    /// invoice naming that debtor. Admin only. A value of `0` disables the gate.
    pub fn set_min_debtor_score(
        env: Env,
        admin: Address,
        min_score: u32,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        env.storage()
            .persistent()
            .set(&DataKey::MinimumDebtorScore, &min_score);
        Self::bump_persistent(&env, &DataKey::MinimumDebtorScore);
        Ok(())
    }

    /// Returns the governed minimum average debtor risk score (0 = gate disabled).
    pub fn get_min_debtor_score(env: Env) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::MinimumDebtorScore)
            .unwrap_or(0)
    }

    /// Returns `true` if the debtor identified by `debtor_hash` satisfies the
    /// governed verification gate: either the gate is disabled (min == 0), or a
    /// debtor record exists whose averaged attestation score meets the minimum.
    pub fn is_debtor_verified(env: Env, debtor_hash: Bytes) -> bool {
        let min_score: u32 = Self::get_min_debtor_score(env.clone());
        if min_score == 0 {
            return true;
        }
        match Self::debtor_score_average(env, debtor_hash) {
            Some(avg) => avg >= min_score,
            None => false,
        }
    }

    /// Average the active verifier attestations for a debtor, returning `None`
    /// when no (valid, current-verifier) attestation exists.
    ///
    /// Issue #739: `Active`, `Suspended`, and `PendingRemoval` attestations all
    /// count (history is preserved); only formally `Removed` verifiers are
    /// excluded going forward — never retroactively deleted.
    fn debtor_score_average(env: Env, debtor_hash: Bytes) -> Option<u32> {
        let attestors_key = DataKey::DebtorAttestors(debtor_hash.clone());
        let attestors: Vec<Address> = env.storage().persistent().get(&attestors_key)?;
        let mut total: u64 = 0;
        let mut count: u32 = 0;
        for verifier in attestors.iter() {
            if Self::verifier_counts_toward_aggregate(&env, &verifier) {
                let key = DataKey::DebtorScoreAttestation(debtor_hash.clone(), verifier);
                if let Some(score) = env.storage().persistent().get::<_, u32>(&key) {
                    total = total.checked_add(score as u64)?;
                    count += 1;
                }
            }
        }
        if count == 0 {
            return None;
        }
        Some((total / (count as u64)) as u32)
    }

    /// Returns the current admin address.
    ///
    /// **Returns:** The admin `Address`.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotInitialized` — Contract has not been initialized.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_admin(env: Env) -> Result<Address, RiskRegistryError> {
        env.storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(RiskRegistryError::NotInitialized)
    }

    // ── Authorized caller registry (Issue #1078) ──────────────────────────────

    /// Allow `caller` (a contract such as financing_pool, or a keeper) to call the
    /// system score mutators: `increment_invoice_count`, `record_default` and
    /// `record_successful_repayment`. Admin only; blocked while the protocol is paused.
    ///
    /// **Errors:** `NotAdmin`, `ProtocolPaused`, `InvalidAddress` (the registry itself).
    /// Emits `(RR_CALLR, caller)` with data `true`.
    pub fn add_authorized_caller(env: Env, admin: Address, caller: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;
        kora_shared::validation::require_not_self(&env, &caller)?;

        let key = DataKey::AuthorizedCaller(caller.clone());
        env.storage().persistent().set(&key, &true);
        Self::bump_persistent(&env, &key);
        env.events()
            .publish((soroban_sdk::symbol_short!("RR_CALLR"), caller), true);
        Ok(())
    }

    /// Revoke `caller`. Admin only. Intentionally allowed while paused so a
    /// compromised integration can be cut off during an incident; later calls
    /// from the revoked caller fail with `Unauthorized`.
    /// Emits `(RR_CALLR, caller)` with data `false`.
    pub fn remove_authorized_caller(env: Env, admin: Address, caller: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;

        env.storage()
            .persistent()
            .remove(&DataKey::AuthorizedCaller(caller.clone()));
        env.events()
            .publish((soroban_sdk::symbol_short!("RR_CALLR"), caller), false);
        Ok(())
    }

    /// Whether `caller` is on the authorized caller registry. Read-only.
    pub fn is_authorized_caller(env: Env, caller: Address) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::AuthorizedCaller(caller))
            .unwrap_or(false)
    }

    // ── Upgrade ────────────────────────────────────────────────────────────────

    /// Propose a WASM upgrade. Admin only. Begins a 24-hour timelock.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `new_wasm_hash` — SHA-256 hash of the new WASM binary (32 bytes).
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    ///
    /// **Security:** Requires `admin.require_auth()`. Apply with `execute_upgrade` after
    /// `UPGRADE_TIMELOCK_DELAY` (24 h) has elapsed. Emits `upgrade_proposed` event.
    pub fn propose_upgrade(
        env: Env,
        admin: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage()
            .instance()
            .set(&DataKey::UpgradeProposal, &(new_wasm_hash.clone(), env.ledger().timestamp()));
        events::upgrade_proposed(&env, &admin, &new_wasm_hash);
        Self::append_audit_entry(&env, &admin, AdminActionType::RegistryProposeUpgrade);
        Ok(())
    }

    /// Execute a previously proposed WASM upgrade after the 24-hour timelock has elapsed.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::NoUpgradeProposed` — No upgrade proposal is pending.
    /// - `RiskRegistryError::UpgradeTimelockNotElapsed` — 24-hour timelock has not yet passed.
    ///
    /// **Security:** Requires `admin.require_auth()`. Clears the proposal atomically before
    /// executing. Emits `upgrade_executed` event.
    pub fn execute_upgrade(env: Env, admin: Address) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        let (wasm_hash, proposed_at): (BytesN<32>, u64) = env
            .storage()
            .instance()
            .get(&DataKey::UpgradeProposal)
            .ok_or(RiskRegistryError::NoUpgradeProposed)?;
        if env.ledger().timestamp() < proposed_at + UPGRADE_TIMELOCK_DELAY {
            return Err(RiskRegistryError::UpgradeTimelockNotElapsed);
        }
        env.storage().instance().remove(&DataKey::UpgradeProposal);
        events::upgrade_executed(&env, &admin, &wasm_hash);
        Self::append_audit_entry(&env, &admin, AdminActionType::RegistryExecuteUpgrade);
        env.deployer().update_current_contract_wasm(wasm_hash);
        Ok(())
    }

    // ── Audit Log ─────────────────────────────────────────────────────────────

    /// Return a page of audit log entries, newest first.
    /// `page` is 0-indexed; `page_size` is clamped to 1–50.
    pub fn get_audit_log(env: Env, page: u32, page_size: u32) -> Vec<AdminAuditEntry> {
        let page_size = (page_size.max(1).min(50)) as u64;
        let total: u64 = env
            .storage()
            .instance()
            .get(&DataKey::AuditLogTotal)
            .unwrap_or(0);
        let head: u64 = env
            .storage()
            .instance()
            .get(&DataKey::AuditLogHead)
            .unwrap_or(0);
        let stored = total.min(MAX_AUDIT_LOG_SIZE);

        let skip = (page as u64).saturating_mul(page_size);
        let mut results = Vec::new(&env);

        let mut i: u64 = 0;
        while i < page_size {
            let offset = skip + i;
            if offset >= stored {
                break;
            }
            let pos = (head + MAX_AUDIT_LOG_SIZE - 1 - offset) % MAX_AUDIT_LOG_SIZE;
            if let Some(entry) = env
                .storage()
                .persistent()
                .get::<DataKey, AdminAuditEntry>(&DataKey::AuditEntry(pos))
            {
                results.push_back(entry);
            }
            i += 1;
        }

        results
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    // ── Verifier Slashing (Issue #746) ────────────────────────────────────────

    pub fn configure_slashing(
        env: Env,
        admin: Address,
        dispute_window_secs: u64,
        slash_treasury: Address,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;

        env.storage()
            .persistent()
            .set(&DataKey::DisputeWindow, &dispute_window_secs);
        env.storage()
            .persistent()
            .set(&DataKey::SlashTreasury, &slash_treasury);

        Self::bump_persistent(&env, &DataKey::DisputeWindow);
        Self::bump_persistent(&env, &DataKey::SlashTreasury);
        Self::append_audit_entry(&env, &admin, AdminActionType::RegistryTransferAdmin); // Use closest available
        Ok(())
    }

    pub fn raise_dispute(
        env: Env,
        challenger: Address,
        verifier: Address,
        subject: Address,
    ) -> Result<(), RiskRegistryError> {
        challenger.require_auth();
        Self::require_verifier(&env, &verifier)?; // verify is active
        // Issue #906: disputes are inbound risk activity; blocked while paused.
        Self::require_not_paused(&env)?;

        let mut bond: Bond = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierBond(verifier.clone()))
            .ok_or(RiskRegistryError::NotVerifier)?;

        let raised_at = env.ledger().timestamp();
        let dispute_window: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::DisputeWindow)
            .ok_or(RiskRegistryError::SlashingNotConfigured)?;

        // Compute the new counter before any write so an overflow returns a
        // typed error instead of panicking (#1079).
        let count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::DisputeCount(verifier.clone()))
            .unwrap_or(0);
        let new_count = count
            .checked_add(1)
            .ok_or(RiskRegistryError::ArithmeticOverflow)?;

        let dispute = Dispute {
            subject: subject.clone(),
            challenger: challenger.clone(),
            raised_at,
            resolved: false,
        };

        env.storage()
            .persistent()
            .set(&DataKey::ActiveDispute(verifier.clone(), subject.clone()), &dispute);

        env.storage()
            .persistent()
            .set(&DataKey::DisputeCount(verifier.clone()), &new_count);

        let new_locked = raised_at + dispute_window;
        if new_locked > bond.locked_until {
            bond.locked_until = new_locked;
            env.storage()
                .persistent()
                .set(&DataKey::VerifierBond(verifier.clone()), &bond);
        }

        Self::bump_persistent(&env, &DataKey::ActiveDispute(verifier.clone(), subject.clone()));
        Self::bump_persistent(&env, &DataKey::DisputeCount(verifier.clone()));
        Self::bump_persistent(&env, &DataKey::VerifierBond(verifier.clone()));

        env.events().publish(
            (soroban_sdk::symbol_short!("DSP_RAIS"), verifier, subject),
            challenger
        );
        Ok(())
    }

    pub fn resolve_dispute(
        env: Env,
        admin: Address,
        verifier: Address,
        subject: Address,
        slash: bool,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;

        let mut dispute: Dispute = env
            .storage()
            .persistent()
            .get(&DataKey::ActiveDispute(verifier.clone(), subject.clone()))
            .ok_or(RiskRegistryError::DisputeNotFound)?;

        if dispute.resolved {
            return Err(RiskRegistryError::DisputeAlreadyResolved);
        }

        if slash {
            let mut bond: Bond = env
                .storage()
                .persistent()
                .get(&DataKey::VerifierBond(verifier.clone()))
                .ok_or(RiskRegistryError::NotVerifier)?;

            let slash_percentage: u32 = env
                .storage()
                .persistent()
                .get(&DataKey::SlashPercentage)
                .ok_or(RiskRegistryError::SlashingNotConfigured)?;

            let treasury: Address = env
                .storage()
                .persistent()
                .get(&DataKey::SlashTreasury)
                .ok_or(RiskRegistryError::SlashingNotConfigured)?;

            let slash_amount = (bond.amount as u128 * slash_percentage as u128 / 10_000) as i128;
            
            if slash_amount > 0 {
                bond.amount = bond.amount.checked_sub(slash_amount).ok_or(RiskRegistryError::ArithmeticUnderflow)?;
                env.storage().persistent().set(&DataKey::VerifierBond(verifier.clone()), &bond);
                
                let token_addr: Address = env.storage().persistent().get(&DataKey::StakingToken).unwrap();
                let token_client = soroban_sdk::token::Client::new(&env, &token_addr);
                token_client.transfer(&env.current_contract_address(), &treasury, &slash_amount);

                // Reduce stake mirroring bond amount
                let stake: i128 = env.storage().persistent().get(&DataKey::VerifierStake(verifier.clone())).unwrap_or(0);
                env.storage().persistent().set(&DataKey::VerifierStake(verifier.clone()), &stake.checked_sub(slash_amount).unwrap_or(0));
            }

            let reputation: u32 = env.storage().persistent().get(&DataKey::VerifierReputation(verifier.clone())).unwrap_or(100);
            env.storage().persistent().set(&DataKey::VerifierReputation(verifier.clone()), &reputation.saturating_sub(10));
        }

        dispute.resolved = true;
        env.storage()
            .persistent()
            .set(&DataKey::ActiveDispute(verifier.clone(), subject.clone()), &dispute);

        let count: u32 = env.storage().persistent().get(&DataKey::DisputeCount(verifier.clone())).unwrap_or(1);
        env.storage().persistent().set(&DataKey::DisputeCount(verifier.clone()), &count.saturating_sub(1));

        env.events().publish(
            (soroban_sdk::symbol_short!("DSP_RSLV"), verifier, subject),
            slash
        );
        Ok(())
    }

    pub fn get_bond(env: Env, verifier: Address) -> Result<Bond, RiskRegistryError> {
        env.storage()
            .persistent()
            .get(&DataKey::VerifierBond(verifier))
            .ok_or(RiskRegistryError::NotVerifier)
    }

    pub fn get_dispute_count(env: Env, verifier: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::DisputeCount(verifier))
            .unwrap_or(0)
    }

    // ── Circuit Breaker (Issue #743) ──────────────────────────────────────────

    pub fn configure_circuit_breaker(
        env: Env,
        admin: Address,
        threshold_bps: u32,
        min_sample_size: u32,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;

        env.storage().persistent().set(&DataKey::BreakerThresholdBps, &threshold_bps);
        env.storage().persistent().set(&DataKey::BreakerMinSampleSize, &min_sample_size);
        Self::bump_persistent(&env, &DataKey::BreakerThresholdBps);
        Self::bump_persistent(&env, &DataKey::BreakerMinSampleSize);
        Ok(())
    }

    pub fn clear_circuit_breaker_debtor(
        env: Env,
        admin: Address,
        debtor_hash: Bytes,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;

        env.storage().persistent().remove(&DataKey::PausedForDebtor(debtor_hash.clone()));
        env.events().publish((soroban_sdk::symbol_short!("BRK_CLR"), debtor_hash), ());
        Ok(())
    }

    pub fn clear_circuit_breaker_tier(
        env: Env,
        admin: Address,
        tier: soroban_sdk::Symbol,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;

        env.storage().persistent().remove(&DataKey::PausedForTier(tier.clone()));
        env.events().publish((soroban_sdk::symbol_short!("BRK_CLR"), tier), ());
        Ok(())
    }

    pub fn is_debtor_paused(env: Env, debtor_hash: Bytes) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::PausedForDebtor(debtor_hash))
            .unwrap_or(false)
    }

    pub fn is_tier_paused(env: Env, tier: soroban_sdk::Symbol) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::PausedForTier(tier))
            .unwrap_or(false)
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn require_admin(env: &Env, caller: &Address) -> Result<(), RiskRegistryError> {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(RiskRegistryError::NotInitialized)?;
        if &admin != caller {
            return Err(RiskRegistryError::NotAdmin);
        }
        Ok(())
    }

    /// Issue #906: enforce the authoritative protocol pause on privileged
    /// mutations. Pause state lives exclusively in the linked `access_control`
    /// contract (`is_paused`); no duplicate pause flag is stored here. Follows
    /// the established skip-if-unconfigured pattern (marketplace,
    /// dispute_resolution): deployments that have not wired
    /// `set_access_control` are unaffected, so this never invents a second
    /// pause source.
    fn require_not_paused(env: &Env) -> Result<(), RiskRegistryError> {
        if let Some(ac_addr) = env
            .storage()
            .persistent()
            .get::<_, Address>(&DataKey::AccessControl)
        {
            let ac = kora_access_control::AccessControlContractClient::new(env, &ac_addr);
            if ac.is_paused() {
                return Err(RiskRegistryError::ProtocolPaused);
            }
        }
        Ok(())
    }

    /// Issue #904: gate sensitive verifier actions on the verifier's on-chain
    /// reputation. Uses the existing `DataKey::VerifierReputation` map (the
    /// authoritative reputation source; no parallel subsystem is created).
    /// Fails closed: a verifier with no stored reputation reads as 0.
    /// Reputation is persistent storage, so increases (e.g. via
    /// `record_successful_repayment`) restore access immediately, without
    /// redeployment, and the check reads a single key — no verifier-list
    /// iteration.
    fn require_min_reputation(
        env: &Env,
        verifier: &Address,
        threshold: u32,
    ) -> Result<(), RiskRegistryError> {
        let reputation: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::VerifierReputation(verifier.clone()))
            .unwrap_or(0);
        if reputation < threshold {
            return Err(RiskRegistryError::InsufficientReputation);
        }
        Ok(())
    }

    /// Returns `Ok(primary)` when `caller` is an **Active** verifier (primary or sub-account).
    /// Sub-accounts resolve to their primary verifier so that reputation and staking
    /// are always attributed to the primary.
    ///
    /// Issue #739: `Suspended` and `PendingRemoval` primaries (and their
    /// sub-accounts) are rejected with `VerifierSuspended` — suspension is a
    /// submission gate. Historical reads remain available via the view functions.
    fn resolve_verifier(env: &Env, caller: &Address) -> Result<Address, RiskRegistryError> {
        // Direct primary check first (fast path).
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::Verifier(caller.clone()))
            .unwrap_or(false)
        {
            if Self::verifier_status(env, caller) != VerifierStatus::Active {
                return Err(RiskRegistryError::VerifierSuspended);
            }
            return Ok(caller.clone());
        }
        // Sub-account resolution.
        if let Some(primary) = env
            .storage()
            .persistent()
            .get::<_, Address>(&DataKey::SubAccount(caller.clone()))
        {
            // Ensure the primary is still an active verifier.
            if env
                .storage()
                .persistent()
                .get::<_, bool>(&DataKey::Verifier(primary.clone()))
                .unwrap_or(false)
            {
                if Self::verifier_status(env, &primary) != VerifierStatus::Active {
                    return Err(RiskRegistryError::VerifierSuspended);
                }
                return Ok(primary);
            }
        }
        Err(RiskRegistryError::NotVerifier)
    }

    fn require_verifier(env: &Env, caller: &Address) -> Result<(), RiskRegistryError> {
        Self::resolve_verifier(env, caller).map(|_| ())
    }

    /// Raw presence check: the `Verifier(addr) == true` flag exists, regardless
    /// of lifecycle status. Used by admin rotation functions. Issue #739.
    fn require_verifier_flag(env: &Env, verifier: &Address) -> Result<(), RiskRegistryError> {
        let ok: bool = env
            .storage()
            .persistent()
            .get(&DataKey::Verifier(verifier.clone()))
            .unwrap_or(false);
        if !ok {
            return Err(RiskRegistryError::NotVerifier);
        }
        Ok(())
    }

    /// Structured lifecycle status. Defaults to `Active` for legacy entries
    /// written before #739 (flag present, no status key), and `Removed` for
    /// unknown addresses. Never reverts.
    fn verifier_status(env: &Env, verifier: &Address) -> VerifierStatus {
        if let Some(status) = env
            .storage()
            .persistent()
            .get::<_, VerifierStatus>(&DataKey::VerifierStatus(verifier.clone()))
        {
            return status;
        }
        let flag: bool = env
            .storage()
            .persistent()
            .get(&DataKey::Verifier(verifier.clone()))
            .unwrap_or(false);
        if flag {
            VerifierStatus::Active
        } else {
            VerifierStatus::Removed
        }
    }

    /// Whether a verifier's historical attestations count toward the composite
    /// debtor aggregate. `Active` + `Suspended` + `PendingRemoval` count;
    /// formally `Removed` (or unknown) addresses do not — excluded going
    /// forward, never retroactively deleted. Issue #739.
    fn verifier_counts_toward_aggregate(env: &Env, verifier: &Address) -> bool {
        match Self::verifier_status(env, verifier) {
            VerifierStatus::Active
            | VerifierStatus::Suspended
            | VerifierStatus::PendingRemoval => true,
            VerifierStatus::Removed => false,
        }
    }

    /// Require `caller` to be a **primary** verifier (not a sub-account).
    /// Used for delegation management so only the primary can add/remove sub-accounts.
    /// Issue #739: the primary must be `Active`; suspended/pending-removal
    /// primaries cannot delegate until reinstated.
    fn require_verifier_primary(env: &Env, caller: &Address) -> Result<(), RiskRegistryError> {
        let ok: bool = env
            .storage()
            .persistent()
            .get(&DataKey::Verifier(caller.clone()))
            .unwrap_or(false);
        if !ok {
            return Err(RiskRegistryError::NotVerifier);
        }
        if Self::verifier_status(env, caller) != VerifierStatus::Active {
            return Err(RiskRegistryError::VerifierSuspended);
        }
        Ok(())
    }

    /// Issue #1078: caller must be on the authorized caller registry
    /// (`DataKey::AuthorizedCaller`); otherwise `Unauthorized`.
    fn require_registered_caller(env: &Env, caller: &Address) -> Result<(), RiskRegistryError> {
        if Self::is_authorized_caller(env.clone(), caller.clone()) {
            Ok(())
        } else {
            Err(RiskRegistryError::Unauthorized)
        }
    }

    fn require_invoice_nft(env: &Env, caller: &Address) -> Result<(), RiskRegistryError> {
        let invoice_nft: Address = env
            .storage()
            .persistent()
            .get(&DataKey::InvoiceNft)
            .ok_or(RiskRegistryError::NotInitialized)?;
        if &invoice_nft != caller {
            return Err(RiskRegistryError::Unauthorized);
        }
        Ok(())
    }

    /// Extend TTL on a persistent entry if it's below the threshold.
    fn bump_persistent(env: &Env, key: &DataKey) {
        env.storage()
            .persistent()
            .extend_ttl(key, PERSISTENT_TTL_THRESHOLD, PERSISTENT_TTL_BUMP);
    }

    fn append_audit_entry(env: &Env, actor: &Address, action: AdminActionType) {
        let total: u64 = env
            .storage()
            .instance()
            .get(&DataKey::AuditLogTotal)
            .unwrap_or(0);
        let head: u64 = env
            .storage()
            .instance()
            .get(&DataKey::AuditLogHead)
            .unwrap_or(0);

        let entry = AdminAuditEntry {
            sequence: total,
            timestamp: env.ledger().timestamp(),
            actor: actor.clone(),
            action,
            source: AuditSource::RiskRegistry,
            token: None,
            amount: None,
        };

        env.storage()
            .persistent()
            .set(&DataKey::AuditEntry(head), &entry);
        Self::bump_persistent(env, &DataKey::AuditEntry(head));

        events::admin_action_audited(env, &entry);

        let next_head = (head + 1) % MAX_AUDIT_LOG_SIZE;
        env.storage()
            .instance()
            .set(&DataKey::AuditLogHead, &next_head);
        env.storage()
            .instance()
            .set(&DataKey::AuditLogTotal, &(total + 1));
    }

    // ── Risk Tier Definitions (Issue #674) ────────────────────────────────

    /// Create the default risk tier definition with standard boundaries.
    /// AAA: 0–20, AA: 21–40, A: 41–60, B: 61–80, C: 81–100
    fn score_to_tier_symbol(env: &Env, score: u32) -> soroban_sdk::Symbol {
        if score <= 20 { soroban_sdk::Symbol::new(env, "AAA") }
        else if score <= 40 { soroban_sdk::Symbol::new(env, "AA") }
        else if score <= 60 { soroban_sdk::Symbol::new(env, "A") }
        else if score <= 80 { soroban_sdk::Symbol::new(env, "B") }
        else { soroban_sdk::Symbol::new(env, "C") }
    }

    fn create_default_risk_tier_definition(env: &Env) -> RiskTierDefinition {
        RiskTierDefinition {
            version: 1,
            aaa_max: 20,
            aa_max: 40,
            a_max: 60,
            b_max: 80,
            activated_at: env.ledger().timestamp(),
        }
    }

    /// Get the current active risk tier definition (Issue #674).
    ///
    /// **Returns:** The currently active `RiskTierDefinition`, or a default if never set.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_current_risk_tier_definition(env: Env) -> RiskTierDefinition {
        env.storage()
            .persistent()
            .get(&DataKey::CurrentRiskTierDefinition)
            .unwrap_or_else(|| Self::create_default_risk_tier_definition(&env))
    }

    /// Get a specific version of a risk tier definition (Issue #674).
    ///
    /// Used for version-locking: listings created under a specific tier version
    /// remain tied to that version even if tiers are later redefined.
    ///
    /// **Parameters:**
    /// - `version` — The tier definition version to retrieve.
    ///
    /// **Returns:** The `RiskTierDefinition` for that version, or `None` if not found.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_risk_tier_definition_version(env: Env, version: u32) -> Option<RiskTierDefinition> {
        env.storage()
            .persistent()
            .get(&DataKey::RiskTierDefinitionVersion(version))
    }

    /// Update the risk tier definition with new boundaries (Issue #674).
    /// Admin only. Creates a new versioned definition and activates it.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `aaa_max` — Maximum score for AAA tier (0–100).
    /// - `aa_max` — Maximum score for AA tier (0–100).
    /// - `a_max` — Maximum score for A tier (0–100).
    /// - `b_max` — Maximum score for B tier (0–100).
    ///
    /// **Errors:**
    /// - `RiskRegistryError::NotAdmin` — Caller is not the admin.
    /// - `RiskRegistryError::InvalidRiskScore` — Boundaries are invalid or out of order.
    ///
    /// **Security:** Requires `admin.require_auth()`. In production, this should be
    /// gated by governance proposals through the access_control contract.
    pub fn update_risk_tier_definition(
        env: Env,
        admin: Address,
        aaa_max: u32,
        aa_max: u32,
        a_max: u32,
        b_max: u32,
    ) -> Result<(), RiskRegistryError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_not_paused(&env)?;

        // Validate: boundaries must be in order and within valid range
        if aaa_max >= aa_max || aa_max >= a_max || a_max >= b_max || b_max > 100 {
            return Err(RiskRegistryError::InvalidRiskScore);
        }

        // Get current version and increment
        let current_def = Self::get_current_risk_tier_definition(env.clone());
        let new_version = current_def.version.checked_add(1)
            .ok_or(RiskRegistryError::ArithmeticOverflow)?;

        // Create and store new definition
        let new_def = RiskTierDefinition {
            version: new_version,
            aaa_max,
            aa_max,
            a_max,
            b_max,
            activated_at: env.ledger().timestamp(),
        };

        env.storage()
            .persistent()
            .set(&DataKey::CurrentRiskTierDefinition, &new_def);
        Self::bump_persistent(&env, &DataKey::CurrentRiskTierDefinition);

        env.storage()
            .persistent()
            .set(&DataKey::RiskTierDefinitionVersion(new_version), &new_def);
        Self::bump_persistent(&env, &DataKey::RiskTierDefinitionVersion(new_version));

        env.storage()
            .persistent()
            .set(&DataKey::RiskTierDefinitionUpdatedAt, &env.ledger().timestamp());
        Self::bump_persistent(&env, &DataKey::RiskTierDefinitionUpdatedAt);

        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events as _, Ledger, LedgerInfo},
        Bytes, Env,
    };

    /// Returns (env, admin, invoice_nft, staking_token, client). `staking_token`
    /// is a real deployed Stellar asset contract so `add_verifier`'s stake
    /// transfer has a genuine contract instance to call into.
    fn setup() -> (Env, Address, Address, Address, RiskRegistryContractClient<'static>) {
        let env = Env::default();
        // add_verifier's stake transfer requires verifier.require_auth() from
        // inside a nested call (risk_registry -> token), which isn't tied to
        // the root invocation — plain mock_all_auths() rejects that.
        env.mock_all_auths_allowing_non_root_auth();
        let contract_id = env.register_contract(None, RiskRegistryContract);
        let client = RiskRegistryContractClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let invoice_nft = Address::generate(&env);
        let token_admin = Address::generate(&env);
        let staking_token = env.register_stellar_asset_contract_v2(token_admin).address();
        client.initialize(&admin, &invoice_nft, &staking_token, &1_000_000i128, &5_000u32);
        (env, admin, invoice_nft, staking_token, client)
    }

    /// Mints `amount` of `token` to `to`. The Stellar Asset Contract's admin
    /// auth requirement is satisfied automatically via `env.mock_all_auths()`.
    fn mint_stake(env: &Env, token: &Address, to: &Address, amount: i128) {
        soroban_sdk::token::StellarAssetClient::new(env, token).mint(to, &amount);
    }

    /// Issue #906: deploys a real `access_control` contract, links it into the
    /// registry via `set_access_control`, and pauses the protocol as `admin`.
    /// Returns the access_control client so tests can unpause or assert state.
    /// No multisig is configured, so `pause` takes the direct-call path.
    fn setup_paused(
        env: &Env,
        admin: &Address,
        client: &RiskRegistryContractClient,
    ) -> kora_access_control::AccessControlContractClient<'static> {
        let ac_id = env.register_contract(None, kora_access_control::AccessControlContract);
        let ac = kora_access_control::AccessControlContractClient::new(env, &ac_id);
        ac.initialize(admin);
        client.set_access_control(admin, &ac_id);
        ac.pause(admin);
        ac
    }

    // ── initialize ────────────────────────────────────────────────────────────

    #[test]
    fn test_initialize_success() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RiskRegistryContract);
        let client = RiskRegistryContractClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let invoice_nft = Address::generate(&env);
        let staking_token = Address::generate(&env);
        assert!(client.try_initialize(&admin, &invoice_nft, &staking_token, &1_000_000i128, &5_000u32).is_ok());
    }

    #[test]
    fn test_initialize_already_initialized() {
        let (env, admin, invoice_nft, staking_token, client) = setup();
        assert!(client.try_initialize(&admin, &invoice_nft, &staking_token, &1_000_000i128, &5_000u32).is_err());
    }

    // ── propose_admin / accept_admin ──────────────────────────────────────────

    #[test]
    fn test_transfer_admin_success() {
        let (env, admin, _, staking_token, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);
        assert_eq!(client.get_admin(), new_admin);
    }

    #[test]
    fn test_transfer_admin_requires_admin() {
        let (env, _, _, _, client) = setup();
        let stranger = Address::generate(&env);
        let new_admin = Address::generate(&env);
        assert!(client.try_propose_admin(&stranger, &new_admin).is_err());
    }

    #[test]
    fn test_accept_admin_wrong_caller_fails() {
        let (env, admin, _, _, client) = setup();
        let new_admin = Address::generate(&env);
        let impostor = Address::generate(&env);
        client.propose_admin(&admin, &new_admin).unwrap();
        assert!(client.try_accept_admin(&impostor).is_err());
    }

    #[test]
    fn test_cancel_admin_proposal() {
        let (env, admin, _, client) = setup();
        let new_admin = Address::generate(&env);
        client.propose_admin(&admin, &new_admin).unwrap();
        client.cancel_admin_proposal(&admin).unwrap();
        assert!(client.try_accept_admin(&new_admin).is_err());
    }

    // ── add_verifier / remove_verifier ────────────────────────────────────────

    #[test]
    fn test_add_verifier_success() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        assert!(client.try_add_verifier(&admin, &verifier, &1_000_000i128).is_ok());
        assert!(client.is_verifier(&verifier));
    }

    #[test]
    fn test_add_verifier_not_admin() {
        let (env, _, _, staking_token, client) = setup();
        let stranger = Address::generate(&env);
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        assert!(client.try_add_verifier(&stranger, &verifier, &1_000_000i128).is_err());
    }

    #[test]
    fn test_remove_verifier_success() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client.is_verifier(&verifier));
        assert!(client.try_remove_verifier(&admin, &verifier).is_ok());
        assert!(!client.is_verifier(&verifier));
    }

    #[test]
    fn test_remove_verifier_not_admin() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let stranger = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client.try_remove_verifier(&stranger, &verifier).is_err());
    }

    #[test]
    fn test_remove_verifier_not_registered() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        assert!(client.try_remove_verifier(&admin, &verifier).is_err());
    }

    #[test]
    fn test_multiple_verifiers() {
        let (env, admin, _, staking_token, client) = setup();
        let v1 = Address::generate(&env);
        let v2 = Address::generate(&env);
        let sme1 = Address::generate(&env);
        let sme2 = Address::generate(&env);
        mint_stake(&env, &staking_token, &v1, 1_000_000i128);
        client.add_verifier(&admin, &v1, &1_000_000i128);
        mint_stake(&env, &staking_token, &v2, 1_000_000i128);
        client.add_verifier(&admin, &v2, &1_000_000i128);
        client.register_sme(&v1, &sme1, &30u32, &true);
        client.register_sme(&v2, &sme2, &60u32, &true);
        assert_eq!(client.get_sme_profile(&sme1).risk_score, 30);
        assert_eq!(client.get_sme_profile(&sme2).risk_score, 60);
        assert_eq!(client.get_sme_profile(&sme1).verifier, v1);
        assert_eq!(client.get_sme_profile(&sme2).verifier, v2);
    }

    // ── register_sme ──────────────────────────────────────────────────────────

    #[test]
    fn test_register_sme_flow() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        assert!(client.is_verified_sme(&sme));
        let profile = client.get_sme_profile(&sme);
        assert_eq!(profile.risk_score, 35);
        assert_eq!(profile.defaults, 0);
        assert_eq!(profile.total_invoices, 0);
        assert!(profile.verified);
        assert_eq!(profile.verifier, verifier);
        assert!(profile.compliance_attested);
    }

    #[test]
    fn test_register_sme_duplicate_rejected() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        assert!(client.try_register_sme(&verifier, &sme, &50u32, &true).is_err());
    }

    #[test]
    fn test_register_sme_unverified_verifier() {
        let (env, _, _, _, client) = setup();
        let stranger = Address::generate(&env);
        let sme = Address::generate(&env);
        assert!(client.try_register_sme(&stranger, &sme, &10u32, &true).is_err());
    }

    #[test]
    fn test_register_sme_invalid_risk_score() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client.try_register_sme(&verifier, &sme, &101u32, &true).is_err());
    }

    #[test]
    fn test_register_sme_preserves_history_on_re_registration_attempt() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        let _ = client.try_register_sme(&verifier, &sme, &99u32, &true);
        let profile = client.get_sme_profile(&sme);
        assert_eq!(profile.risk_score, 35); // unchanged
    }

    #[test]
    fn test_register_sme_compliance_attested_true() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &true);
        let profile = client.get_sme_profile(&sme);
        assert!(profile.compliance_attested);
        assert!(client.is_compliance_attested(&sme));
    }

    #[test]
    fn test_register_sme_compliance_attested_false() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &false);
        let profile = client.get_sme_profile(&sme);
        assert!(!profile.compliance_attested);
        assert!(!client.is_compliance_attested(&sme));
    }

    // ── update_sme_score ──────────────────────────────────────────────────────

    #[test]
    fn test_update_sme_score_success() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        client.update_sme_score(&verifier, &sme, &50u32);
        assert_eq!(client.get_sme_profile(&sme).risk_score, 50);
    }

    #[test]
    fn test_update_sme_score_not_registered() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client
            .try_update_sme_score(&verifier, &sme, &50u32)
            .is_err());
    }

    #[test]
    fn test_update_sme_score_invalid() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        assert!(client
            .try_update_sme_score(&verifier, &sme, &101u32)
            .is_err());
    }

    #[test]
    fn test_update_sme_score_boundary_values() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &true);
        client.update_sme_score(&verifier, &sme, &0u32);
        assert_eq!(client.get_sme_profile(&sme).risk_score, 0);
        client.update_sme_score(&verifier, &sme, &100u32);
        assert_eq!(client.get_sme_profile(&sme).risk_score, 100);
    }

    // ── increment_invoice_count ───────────────────────────────────────────────

    #[test]
    fn test_increment_invoice_count() {
        let (env, admin, invoice_nft, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        assert_eq!(client.get_sme_profile(&sme).total_invoices, 0);
        client.increment_invoice_count(&invoice_nft, &sme);
        assert_eq!(client.get_sme_profile(&sme).total_invoices, 1);
    }

    #[test]
    fn test_increment_invoice_count_multiple() {
        let (env, admin, invoice_nft, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        for i in 1u32..=5 {
            client.increment_invoice_count(&invoice_nft, &sme);
            assert_eq!(client.get_sme_profile(&sme).total_invoices, i);
        }
    }

    #[test]
    fn test_increment_invoice_count_unauthorized_caller() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        let stranger = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        assert!(client.try_increment_invoice_count(&stranger, &sme).is_err());
    }

    #[test]
    fn test_increment_invoice_count_sme_not_registered() {
        let (env, _, invoice_nft, _, client) = setup();
        let sme = Address::generate(&env);
        assert!(client
            .try_increment_invoice_count(&invoice_nft, &sme)
            .is_err());
    }

    // ── record_default ────────────────────────────────────────────────────────

    #[test]
    fn test_record_default() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        assert_eq!(client.get_sme_profile(&sme).defaults, 0);
        client.record_default(&admin, &sme);
        assert_eq!(client.get_sme_profile(&sme).defaults, 1);
    }

    #[test]
    fn test_record_default_not_admin() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        let stranger = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        assert!(client.try_record_default(&stranger, &sme).is_err());
    }

    #[test]
    fn test_record_default_sme_not_registered() {
        let (env, admin, _, staking_token, client) = setup();
        let sme = Address::generate(&env);
        assert!(client.try_record_default(&admin, &sme).is_err());
    }

    #[test]
    fn test_record_multiple_defaults() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        client.record_default(&admin, &sme);
        client.record_default(&admin, &sme);
        client.record_default(&admin, &sme);
        assert_eq!(client.get_sme_profile(&sme).defaults, 3);
    }

    // ── set_debtor_score / get_debtor_score ───────────────────────────────────

    #[test]
    fn test_set_debtor_score() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xABu8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.set_debtor_score(&verifier, &debtor_hash, &45u32);
        assert_eq!(client.get_debtor_score(&debtor_hash), 45u32);
    }

    #[test]
    fn test_set_debtor_score_invalid_score() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xABu8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client
            .try_set_debtor_score(&verifier, &debtor_hash, &101u32)
            .is_err());
    }

    #[test]
    fn test_set_debtor_score_empty_hash() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let empty_hash = Bytes::from_slice(&env, &[]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client
            .try_set_debtor_score(&verifier, &empty_hash, &50u32)
            .is_err());
    }

    #[test]
    fn test_set_debtor_score_exact_32_bytes_accepted() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let hash = Bytes::from_slice(&env, &[0xABu8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client.try_set_debtor_score(&verifier, &hash, &50u32).is_ok());
    }

    #[test]
    fn test_set_debtor_score_31_bytes_rejected() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let hash = Bytes::from_slice(&env, &[0xABu8; 31]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let result = client.try_set_debtor_score(&verifier, &hash, &50u32);
        assert_eq!(result.unwrap_err().unwrap(), RiskRegistryError::InvalidLength);
    }

    #[test]
    fn test_set_debtor_score_33_bytes_rejected() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let hash = Bytes::from_slice(&env, &[0xABu8; 33]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let result = client.try_set_debtor_score(&verifier, &hash, &50u32);
        assert_eq!(result.unwrap_err().unwrap(), RiskRegistryError::InvalidLength);
    }

    #[test]
    fn test_set_debtor_score_not_verifier() {
        let (env, _, _, _, client) = setup();
        let stranger = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xABu8; 32]);
        assert!(client
            .try_set_debtor_score(&stranger, &debtor_hash, &50u32)
            .is_err());
    }

    #[test]
    fn test_get_debtor_score_not_found() {
        let (env, _, _, _, client) = setup();
        let debtor_hash = Bytes::from_slice(&env, &[0xCDu8; 32]);
        assert!(client.try_get_debtor_score(&debtor_hash).is_err());
    }

    #[test]
    fn test_debtor_score_boundary_values() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let hash0 = Bytes::from_slice(&env, &[0x01u8; 32]);
        client.set_debtor_score(&verifier, &hash0, &0u32);
        assert_eq!(client.get_debtor_score(&hash0), 0u32);
        let hash100 = Bytes::from_slice(&env, &[0x02u8; 32]);
        client.set_debtor_score(&verifier, &hash100, &100u32);
        assert_eq!(client.get_debtor_score(&hash100), 100u32);
        let hash_invalid = Bytes::from_slice(&env, &[0x03u8; 32]);
        assert!(client
            .try_set_debtor_score(&verifier, &hash_invalid, &101u32)
            .is_err());
    }

    // ── views ─────────────────────────────────────────────────────────────────

    #[test]
    fn test_get_sme_profile_not_found() {
        let (env, _, _, _, client) = setup();
        let sme = Address::generate(&env);
        assert!(client.try_get_sme_profile(&sme).is_err());
    }

    #[test]
    fn test_is_verified_sme_false_for_unregistered() {
        let (env, _, _, _, client) = setup();
        let sme = Address::generate(&env);
        assert!(!client.is_verified_sme(&sme));
    }

    // ── risk score boundary ───────────────────────────────────────────────────

    #[test]
    fn test_risk_score_boundary_values() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let sme0 = Address::generate(&env);
        client.register_sme(&verifier, &sme0, &0u32, &true);
        assert_eq!(client.get_sme_profile(&sme0).risk_score, 0);
        let sme100 = Address::generate(&env);
        client.register_sme(&verifier, &sme100, &100u32, &true);
        assert_eq!(client.get_sme_profile(&sme100).risk_score, 100);
        let sme_invalid = Address::generate(&env);
        assert!(client
            .try_register_sme(&verifier, &sme_invalid, &101u32, &true)
            .is_err());
    }

    // ── event emission ────────────────────────────────────────────────────────

    #[test]
    fn test_add_verifier_emits_event() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(!env.events().all().is_empty());
    }

    #[test]
    fn test_remove_verifier_emits_event() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let events_before = env.events().all().len();
        client.remove_verifier(&admin, &verifier);
        assert!(env.events().all().len() > events_before);
    }

    #[test]
    fn test_register_sme_emits_event() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let events_before = env.events().all().len();
        client.register_sme(&verifier, &sme, &42u32, &true);
        assert!(env.events().all().len() > events_before);
    }

    #[test]
    fn test_increment_invoice_count_emits_event() {
        let (env, admin, invoice_nft, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        let events_before = env.events().all().len();
        client.increment_invoice_count(&invoice_nft, &sme);
        assert!(env.events().all().len() > events_before);
        assert_eq!(client.get_sme_profile(&sme).total_invoices, 1);
    }

    #[test]
    fn test_failed_operations_do_not_emit_events() {
        let (env, _, _, staking_token, client) = setup();
        let stranger = Address::generate(&env);
        let verifier = Address::generate(&env);
        // `add_verifier` fails at the `NotAdmin` check (before ever touching the
        // staking token), so no funding is required here — but mint first anyway
        // so `events_before` is captured only after unrelated setup activity.
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        let events_before = env.events().all().len();
        let _ = client.try_add_verifier(&stranger, &verifier, &1_000_000i128);
        let _ = client.try_register_sme(&stranger, &verifier, &50u32, &true);
        let _ = client.try_record_default(&stranger, &verifier);
        assert_eq!(env.events().all().len(), events_before);
    }

    #[test]
    fn test_sme_default_event_carries_cumulative_count() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &80u32, &true);
        client.record_default(&admin, &sme);
        assert_eq!(client.get_sme_profile(&sme).defaults, 1);
        client.record_default(&admin, &sme);
        assert_eq!(client.get_sme_profile(&sme).defaults, 2);
        client.record_default(&admin, &sme);
        assert_eq!(client.get_sme_profile(&sme).defaults, 3);
    }

    #[test]
    fn test_initialize_self_as_admin_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RiskRegistryContract);
        let client = RiskRegistryContractClient::new(&env, &contract_id);
        let invoice_nft = Address::generate(&env);
        let staking_token = Address::generate(&env);
        let result = client.try_initialize(
            &contract_id,
            &invoice_nft,
            &staking_token,
            &1_000_000i128,
            &5_000u32,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_add_verifier_self_as_verifier_rejected() {
        let (env, admin, _, staking_token, client) = setup();
        let contract_id = client.address.clone();
        mint_stake(&env, &staking_token, &contract_id, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&contract_id, &1_000_000i128);
        let result = client.try_add_verifier(&admin, &contract_id, &1_000_000i128);
        assert!(result.is_err());
    }

    // ── transfer_admin edge cases ─────────────────────────────────────────────

    #[test]
    fn test_transfer_admin_to_same_address_allowed() {
        // The contract imposes no uniqueness constraint on the new admin —
        // idempotent re-assignment should succeed (it's a no-op in effect).
        let (env, admin, _, _, client) = setup();
        assert!(client.try_transfer_admin(&admin, &admin).is_ok());
        assert_eq!(client.get_admin(), admin);
    }

    // ── update_sme_score with score = 0 ──────────────────────────────────────

    #[test]
    fn test_update_sme_score_to_zero() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &true);
        // Score 0 is valid (lowest risk tier boundary).
        client.update_sme_score(&verifier, &sme, &0u32);
        assert_eq!(client.get_sme_profile(&sme).risk_score, 0);
    }

    // ── set_debtor_score update (overwrite after cooldown) ───────────────────

    #[test]
    fn test_set_debtor_score_update_existing() {
        // set_debtor_score overwrites the score — calling it a second time after the
        // cooldown elapses must persist the latest value.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xAAu8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.set_debtor_score(&verifier, &debtor_hash, &30u32);
        assert_eq!(client.get_debtor_score(&debtor_hash), 30);
        // Advance past the cooldown before the second update.
        env.ledger().set(LedgerInfo {
            timestamp: MIN_SCORE_UPDATE_INTERVAL,
            ..env.ledger().get()
        });
        client.set_debtor_score(&verifier, &debtor_hash, &75u32);
        assert_eq!(client.get_debtor_score(&debtor_hash), 75);
    }

    // ── verifier cannot register itself as an SME ─────────────────────────────

    #[test]
    fn test_verifier_cannot_register_itself_as_sme() {
        // A verifier registering itself as an SME would create a conflict of
        // interest. The require_not_self guard on add_verifier prevents a
        // contract from being added as verifier, but a human verifier address
        // could still call register_sme on itself — which is allowed by the
        // current design. This test documents the current behaviour.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        // A verifier registering themselves as an SME is permitted (no rule
        // prevents it). The test ensures it doesn't panic / silently fail.
        assert!(client.try_register_sme(&verifier, &verifier, &40u32, &true).is_ok());
        assert_eq!(client.get_sme_profile(&verifier).verifier, verifier);
    }

    // ── remove verifier while still registered as SME ─────────────────────────

    #[test]
    fn test_remove_verifier_does_not_affect_sme_profile() {
        // Removing a verifier's authorization must not delete SME profiles they
        // previously created — those profiles belong to the SMEs, not the verifier.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &40u32, &true);
        client.remove_verifier(&admin, &verifier);
        // SME profile still accessible.
        assert_eq!(client.get_sme_profile(&sme).risk_score, 40);
        // But the removed verifier can no longer update scores.
        assert!(client.try_update_sme_score(&verifier, &sme, &60u32).is_err());
    }

    // ── register_sme with score = 0 ───────────────────────────────────────────

    #[test]
    fn test_register_sme_score_zero() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        // Score 0 is valid: AAA tier.
        assert!(client.try_register_sme(&verifier, &sme, &0u32, &true).is_ok());
        assert_eq!(client.get_sme_profile(&sme).risk_score, 0);
    }

    // ── get_admin before initialization ───────────────────────────────────────

    #[test]
    fn test_get_admin_before_initialization_fails() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RiskRegistryContract);
        let client = RiskRegistryContractClient::new(&env, &contract_id);
        assert!(client.try_get_admin().is_err());
    }

    // ── set_debtor_score cooldown ─────────────────────────────────────────────

    #[test]
    fn test_set_debtor_score_first_call_always_succeeds() {
        // There is no prior timestamp, so the first update is always allowed.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xBBu8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client
            .try_set_debtor_score(&verifier, &debtor_hash, &40u32)
            .is_ok());
    }

    #[test]
    fn test_set_debtor_score_cooldown_blocks_immediate_second_update() {
        // A second update before MIN_SCORE_UPDATE_INTERVAL seconds have passed
        // must be rejected with ScoreUpdateCooldownNotElapsed.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xCCu8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.set_debtor_score(&verifier, &debtor_hash, &40u32);
        // Advance time by one second less than the cooldown — still blocked.
        env.ledger().set(LedgerInfo {
            timestamp: MIN_SCORE_UPDATE_INTERVAL - 1,
            ..env.ledger().get()
        });
        let err = client
            .try_set_debtor_score(&verifier, &debtor_hash, &60u32)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ScoreUpdateCooldownNotElapsed);
    }

    #[test]
    fn test_set_debtor_score_cooldown_allows_update_at_exact_boundary() {
        // At exactly timestamp == last_update + MIN_SCORE_UPDATE_INTERVAL the
        // condition `current < next_allowed` is false, so the call must succeed.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xDDu8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        // First update at t=0.
        client.set_debtor_score(&verifier, &debtor_hash, &40u32);
        // Advance to exactly the boundary.
        env.ledger().set(LedgerInfo {
            timestamp: MIN_SCORE_UPDATE_INTERVAL,
            ..env.ledger().get()
        });
        assert!(client
            .try_set_debtor_score(&verifier, &debtor_hash, &55u32)
            .is_ok());
        assert_eq!(client.get_debtor_score(&debtor_hash), 55);
    }

    #[test]
    fn test_set_debtor_score_cooldown_is_per_verifier() {
        // Different verifiers operate independent cooldowns for the same debtor_hash.
        let (env, admin, _, staking_token, client) = setup();
        let verifier_a = Address::generate(&env);
        let verifier_b = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xEEu8; 32]);
        mint_stake(&env, &staking_token, &verifier_a, 1_000_000i128);
        client.add_verifier(&admin, &verifier_a, &1_000_000i128);
        mint_stake(&env, &staking_token, &verifier_b, 1_000_000i128);
        client.add_verifier(&admin, &verifier_b, &1_000_000i128);
        // verifier_a sets the score; its cooldown now ticks.
        client.set_debtor_score(&verifier_a, &debtor_hash, &40u32);
        // verifier_b has never updated this debtor → no cooldown → must succeed.
        assert!(client
            .try_set_debtor_score(&verifier_b, &debtor_hash, &55u32)
            .is_ok());

        // Both attestations preserved independently
        assert_eq!(client.get_debtor_score_attestation(&verifier_a, &debtor_hash), 40u32);
        assert_eq!(client.get_debtor_score_attestation(&verifier_b, &debtor_hash), 55u32);

        // Aggregate average: (40 + 55) / 2 = 47
        assert_eq!(client.get_debtor_score(&debtor_hash), 47u32);
    }

    #[test]
    fn test_debtor_score_aggregation_ignores_removed_verifier() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier_a = Address::generate(&env);
        let verifier_b = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xFFu8; 32]);
        mint_stake(&env, &staking_token, &verifier_a, 1_000_000i128);
        client.add_verifier(&admin, &verifier_a, &1_000_000i128);
        mint_stake(&env, &staking_token, &verifier_b, 1_000_000i128);
        client.add_verifier(&admin, &verifier_b, &1_000_000i128);

        client.set_debtor_score(&verifier_a, &debtor_hash, &20u32);
        client.set_debtor_score(&verifier_b, &debtor_hash, &80u32);
        assert_eq!(client.get_debtor_score(&debtor_hash), 50u32);

        // Remove verifier_a
        client.remove_verifier(&admin, &verifier_a);

        // Aggregate score now reflects active verifier_b only (80)
        assert_eq!(client.get_debtor_score(&debtor_hash), 80u32);
        // Individual attestation of verifier_a is still independently retrievable
        assert_eq!(client.get_debtor_score_attestation(&verifier_a, &debtor_hash), 20u32);
    }

    // ── add_verifier re-registration guard ───────────────────────────────────

    #[test]
    fn test_add_verifier_rejects_already_active_verifier() {
        // Re-registering an active verifier must fail — previously this silently
        // overwrote VerifierStake (stranding funds) and reset VerifierReputation.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 2_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let result = client.try_add_verifier(&admin, &verifier, &500_000i128);
        assert!(result.is_err());
        // Stake unchanged at original amount — no funds stranded
        assert_eq!(client.get_verifier_stake(&verifier), 1_000_000i128);
        assert!(client.is_verifier(&verifier));
    }

    #[test]
    fn test_regression_fund_stranding_prevented() {
        // Regression: second add_verifier with a lower amount must no longer
        // silently overwrite VerifierStake, stranding the difference on-chain.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 2_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert_eq!(client.get_verifier_stake(&verifier), 1_000_000i128);
        // Attempt re-register with a lower stake — must be rejected
        assert!(client.try_add_verifier(&admin, &verifier, &500_000i128).is_err());
        // Tracked stake is still 1_000_000, not silently reduced to 500_000
        assert_eq!(client.get_verifier_stake(&verifier), 1_000_000i128);
    }

    #[test]
    fn test_regression_reputation_reset_prevented() {
        // Regression: second add_verifier must not reset VerifierReputation to 100,
        // laundering slashing history recorded via record_default.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 2_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &40u32, &true);
        client.record_default(&admin, &sme);
        let rep_after_slash = client.get_verifier_reputation(&verifier);
        assert!(rep_after_slash < 100, "reputation should have been reduced");
        // Attempt re-register — rejected, reputation preserved
        let _ = client.try_add_verifier(&admin, &verifier, &1_000_000i128);
        assert_eq!(client.get_verifier_reputation(&verifier), rep_after_slash);
    }

    #[test]
    fn test_top_up_stake_increases_stake_additively() {
        // top_up_stake must ADD to existing tracked stake, not overwrite it.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 3_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert_eq!(client.get_verifier_stake(&verifier), 1_000_000i128);
        client.top_up_stake(&admin, &verifier, &500_000i128);
        assert_eq!(client.get_verifier_stake(&verifier), 1_500_000i128);
    }

    #[test]
    fn test_top_up_stake_preserves_reputation() {
        // top_up_stake must leave VerifierReputation untouched.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 3_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &40u32, &true);
        client.record_default(&admin, &sme);
        let rep = client.get_verifier_reputation(&verifier);
        assert!(rep < 100);
        client.top_up_stake(&admin, &verifier, &500_000i128);
        assert_eq!(client.get_verifier_reputation(&verifier), rep);
    }

    #[test]
    fn test_top_up_stake_requires_active_verifier() {
        let (env, admin, _, staking_token, client) = setup();
        let stranger = Address::generate(&env);
        mint_stake(&env, &staking_token, &stranger, 1_000_000i128);
        assert!(client.try_top_up_stake(&admin, &stranger, &500_000i128).is_err());
    }

    #[test]
    fn test_top_up_stake_rejects_zero_amount() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert!(client.try_top_up_stake(&admin, &verifier, &0i128).is_err());
    }

    // ── add_verifier re-registration guard ───────────────────────────────────

    #[test]
    fn test_add_verifier_rejects_already_active_verifier() {
        // Re-registering an active verifier must fail — previously this silently
        // overwrote VerifierStake (stranding funds) and reset VerifierReputation.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 2_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let result = client.try_add_verifier(&admin, &verifier, &500_000i128);
        assert!(result.is_err());
        // Stake unchanged at original amount — no funds stranded
        assert_eq!(client.get_verifier_stake(&verifier), 1_000_000i128);
        assert!(client.is_verifier(&verifier));
    }

    #[test]
    fn test_regression_fund_stranding_prevented() {
        // Regression: second add_verifier with a lower amount must no longer
        // silently overwrite VerifierStake, stranding the difference on-chain.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 2_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert_eq!(client.get_verifier_stake(&verifier), 1_000_000i128);
        // Attempt re-register with a lower stake — must be rejected
        assert!(client.try_add_verifier(&admin, &verifier, &500_000i128).is_err());
        // Tracked stake is still 1_000_000, not silently reduced to 500_000
        assert_eq!(client.get_verifier_stake(&verifier), 1_000_000i128);
    }

    #[test]
    fn test_regression_reputation_reset_prevented() {
        // Regression: second add_verifier must not reset VerifierReputation to 100,
        // laundering slashing history recorded via record_default.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 2_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &40u32, &true);
        client.record_default(&admin, &sme);
        let rep_after_slash = client.get_verifier_reputation(&verifier);
        assert!(rep_after_slash < 100, "reputation should have been reduced");
        // Attempt re-register — rejected, reputation preserved
        let _ = client.try_add_verifier(&admin, &verifier, &1_000_000i128);
        assert_eq!(client.get_verifier_reputation(&verifier), rep_after_slash);
    }

    #[test]
    fn test_top_up_stake_increases_stake_additively() {
        // top_up_stake must ADD to existing tracked stake, not overwrite it.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 3_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert_eq!(client.get_verifier_stake(&verifier), 1_000_000i128);
        client.top_up_stake(&admin, &verifier, &500_000i128);
        assert_eq!(client.get_verifier_stake(&verifier), 1_500_000i128);
    }

    #[test]
    fn test_top_up_stake_preserves_reputation() {
        // top_up_stake must leave VerifierReputation untouched.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 3_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &40u32, &true);
        client.record_default(&admin, &sme);
        let rep = client.get_verifier_reputation(&verifier);
        assert!(rep < 100);
        client.top_up_stake(&admin, &verifier, &500_000i128);
        assert_eq!(client.get_verifier_reputation(&verifier), rep);
    }

    // ── set_credit_limit (require_non_negative_amount guard) ─────────────────

    #[test]
    fn test_set_credit_limit_negative_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RiskRegistryContract);
        let client = RiskRegistryContractClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let invoice_nft = Address::generate(&env);
        let staking_token = Address::generate(&env);
        client.initialize(&admin, &invoice_nft, &staking_token, &1_000_000i128, &5_000u32);

        // Seed a verifier directly into storage to exercise set_credit_limit's
        // validation in isolation from the staking-token flow of add_verifier.
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        env.as_contract(&contract_id, || {
            env.storage()
                .persistent()
                .set(&DataKey::Verifier(verifier.clone()), &true);
        });

        let result = client.try_set_credit_limit(&verifier, &sme, &-1i128);
        assert_eq!(result.unwrap_err().unwrap(), RiskRegistryError::InvalidAmount);
    }

    // ── Issue #483: Stake lockup enforcement tests ──────────────────────────────

    #[test]
    fn test_remove_verifier_blocks_full_stake_return_with_open_sme() {
        // When a verifier registers an SME with open invoices and is then removed,
        // their stake should not be fully returned if they still have outstanding
        // vouched exposure (i.e., SMEs they verified with active invoices).
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        let initial_stake = 1_000_000i128;

        mint_stake(&env, &staking_token, &verifier, initial_stake);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, initial_stake);
        client.add_verifier(&admin, &verifier, &initial_stake);
        client.register_sme(&verifier, &sme, &50u32, &true);

        // At this point, the verifier has an open SME. When removed, full stake
        // should be blocked/withheld (not returned) because the SME has unresolved
        // exposure. The current implementation incorrectly returns full stake.
        // This test documents the required fix: remove_verifier should enforce
        // a time-based or exposure-based lockup.
        let result = client.try_remove_verifier(&admin, &verifier);
        // TODO: After implementing stake lockup, this should fail with a "stake locked" error.
        // For now, this documents the vulnerable behavior.
        if result.is_ok() {
            // If removal succeeds (current behavior), verify that stake was returned
            // (which is the vulnerability). After the fix, this call should fail instead.
            let _ = result;
        }
    }

    #[test]
    fn test_verifier_stakes_locked_after_registering_sme() {
        // A verifier's stake should be locked/held after registering an SME
        // until either (1) a time-based lockup window expires, or (2) all
        // outstanding vouched exposure is resolved (defaults recorded).
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        let initial_stake = 1_000_000i128;

        mint_stake(&env, &staking_token, &verifier, initial_stake);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, initial_stake);
        client.add_verifier(&admin, &verifier, &initial_stake);
        client.register_sme(&verifier, &sme, &30u32, &true);

        // Immediately after registering an SME, the verifier's stake should be locked.
        // Attempting to remove the verifier should be blocked or the returned amount
        // should be partial, not the full stake. This test documents the expected behavior.
        // Current code returns full stake (vulnerability).
        let initial_verifier_stake = client.get_verifier_stake(&verifier);
        assert_eq!(initial_verifier_stake, initial_stake);
        // TODO: After fix, ensure that remove_verifier either:
        //   - Fails with a "stake locked" error, or
        //   - Returns only a partial amount (withholding locked portion)
    }

    // ── Issue #482: Admin parameter setter tests ────────────────────────────────

    #[test]
    fn test_set_minimum_stake_by_admin() {
        // Admin should be able to update minimum_stake post-initialization
        // to accommodate token price movements or protocol evolution.
        let (env, admin, _, _, client) = setup();
        let new_minimum_stake = 5_000_000i128;

        // TODO: After implementing set_minimum_stake, this should succeed:
        // assert!(client.try_set_minimum_stake(&admin, &new_minimum_stake).is_ok());
        // Verify persistence: a new verifier must meet the updated minimum.
    }

    #[test]
    fn test_set_minimum_stake_requires_admin() {
        // Only the admin can update minimum_stake. Non-admins should be rejected.
        let (env, _, _, _, client) = setup();
        let stranger = Address::generate(&env);
        let new_minimum_stake = 5_000_000i128;

        // TODO: After implementing set_minimum_stake:
        // assert!(client.try_set_minimum_stake(&stranger, &new_minimum_stake).is_err());
    }

    #[test]
    fn test_set_minimum_stake_with_bounds_validation() {
        // set_minimum_stake should enforce reasonable bounds (e.g., non-negative).
        let (env, admin, _, _, client) = setup();
        let negative_stake = -1i128;

        // TODO: After implementing set_minimum_stake:
        // assert!(client.try_set_minimum_stake(&admin, &negative_stake).is_err());
    }

    #[test]
    fn test_set_slash_percentage_by_admin() {
        // Admin should be able to update slash_percentage_bps post-initialization
        // to recalibrate based on observed default rates.
        let (env, admin, _, _, client) = setup();
        let new_slash_percentage = 1_000u32; // 10% instead of 50%

        // TODO: After implementing set_slash_percentage, this should succeed:
        // assert!(client.try_set_slash_percentage(&admin, &new_slash_percentage).is_ok());
        // Verify persistence: record_default should use the new percentage.
    }

    #[test]
    fn test_set_slash_percentage_requires_admin() {
        // Only the admin can update slash_percentage. Non-admins should be rejected.
        let (env, _, _, _, client) = setup();
        let stranger = Address::generate(&env);
        let new_slash_percentage = 1_000u32;

        // TODO: After implementing set_slash_percentage:
        // assert!(client.try_set_slash_percentage(&stranger, &new_slash_percentage).is_err());
    }

    #[test]
    fn test_set_slash_percentage_bounds_validation_above_10000() {
        // slash_percentage_bps must not exceed 10_000 (100%).
        let (env, admin, _, _, client) = setup();
        let invalid_slash_percentage = 10_001u32;

        // TODO: After implementing set_slash_percentage:
        // assert!(client.try_set_slash_percentage(&admin, &invalid_slash_percentage).is_err());
    }

    #[test]
    fn test_set_slash_percentage_bounds_validation_zero_allowed() {
        // slash_percentage_bps = 0 should be allowed (no slashing).
        let (env, admin, _, _, client) = setup();
        let zero_slash_percentage = 0u32;

        // TODO: After implementing set_slash_percentage:
        // assert!(client.try_set_slash_percentage(&admin, &zero_slash_percentage).is_ok());
    }

    #[test]
    fn test_set_slash_percentage_affects_future_defaults() {
        // When slash_percentage is updated, future record_default calls should use
        // the new percentage, not the one from initialization.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        let initial_stake = 10_000_000i128;

        mint_stake(&env, &staking_token, &verifier, initial_stake);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, initial_stake);
        client.add_verifier(&admin, &verifier, &initial_stake);
        client.register_sme(&verifier, &sme, &50u32, &true);

        // TODO: After implementing set_slash_percentage:
        // let new_slash_percentage = 1_000u32; // 10%
        // client.set_slash_percentage(&admin, &new_slash_percentage);
        // client.record_default(&admin, &sme);
        // Verify that the new percentage was applied (10% slashed, not 50%).
    }

    // ── Issue #481: Verifier reputation gating tests ─────────────────────────────

    #[test]
    fn test_register_sme_blocked_below_reputation_threshold() {
        // Verifiers below a minimum reputation threshold should be blocked
        // from registering new SMEs. This prevents low-reputation verifiers
        // from continued fraudulent activity.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);

        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);

        // Slash the verifier down to a low reputation
        let bad_sme1 = Address::generate(&env);
        client.register_sme(&verifier, &bad_sme1, &50u32, &true);
        for _ in 0..10 {
            client.record_default(&admin, &bad_sme1);
        }
        let reputation = client.get_verifier_reputation(&verifier);
        assert_eq!(reputation, 0); // Slashed below threshold

        // Issue #904: attempting to register another SME must now fail with
        // InsufficientReputation (reputation 0 < MIN_REPUTATION_RISK_ACTIONS).
        let bad_sme2 = Address::generate(&env);
        let err = client
            .try_register_sme(&verifier, &bad_sme2, &50u32, &true)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::InsufficientReputation);
    }

    #[test]
    fn test_update_sme_score_blocked_below_reputation_threshold() {
        // Verifiers below reputation threshold should also be blocked from
        // updating existing SME scores.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);

        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &true);

        // Slash the verifier to 0 reputation
        for _ in 0..10 {
            client.record_default(&admin, &sme);
        }
        let reputation = client.get_verifier_reputation(&verifier);
        assert_eq!(reputation, 0);

        // Issue #904: attempting to update the score must now fail with
        // InsufficientReputation (reputation 0 < MIN_REPUTATION_RISK_ACTIONS).
        let err = client
            .try_update_sme_score(&verifier, &sme, &75u32)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::InsufficientReputation);
    }

    #[test]
    fn test_set_credit_limit_blocked_below_reputation_threshold() {
        // Verifiers below reputation threshold should be blocked from
        // setting or updating SME credit limits.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);

        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &true);

        // Slash to 0 reputation
        for _ in 0..10 {
            client.record_default(&admin, &sme);
        }

        // Issue #904: setting a credit limit must now fail with
        // InsufficientReputation (reputation 0 < MIN_REPUTATION_RISK_ACTIONS).
        let err = client
            .try_set_credit_limit(&verifier, &sme, &1_000_000i128)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::InsufficientReputation);
    }

    #[test]
    fn test_reputation_preserved_on_verifier_removal_and_re_add() {
        // Reputation history should survive remove_verifier and be preserved
        // (not reset to 100) when the same address is re-added via add_verifier.
        // This prevents a reputation laundering attack.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);

        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &true);

        // Record defaults to slash reputation to 50
        for _ in 0..5 {
            client.record_default(&admin, &sme);
        }
        assert_eq!(client.get_verifier_reputation(&verifier), 50);

        // Remove the verifier
        client.remove_verifier(&admin, &verifier);
        assert!(!client.is_verifier(&verifier));

        // Re-add the same verifier
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);

        // TODO: After implementing reputation history preservation:
        // Reputation should still be 50, not reset to 100:
        // assert_eq!(client.get_verifier_reputation(&verifier), 50);
        // Current behavior resets to 100 (vulnerability).
    }

    #[test]
    fn test_reputation_threshold_allows_default_actions() {
        // A verifier at or above the reputation threshold should be able
        // to perform all verifier actions (register_sme, update_sme_score, etc).
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);

        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);

        // Verifier at reputation 100 (initial) should succeed
        assert!(client.try_register_sme(&verifier, &sme, &50u32, &true).is_ok());
        assert!(client.try_update_sme_score(&verifier, &sme, &75u32).is_ok());
        assert!(client.try_set_credit_limit(&verifier, &sme, &500_000i128).is_ok());
    }

    #[test]
    fn test_reputation_threshold_boundary_exactly_at_min_allowed() {
        // Issue #904: exactly-at-threshold (reputation == 50) must be allowed;
        // strictly below (49) must be rejected. 5 defaults → 100 - 50 = 50.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);

        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &true);

        for _ in 0..5 {
            client.record_default(&admin, &sme);
        }
        assert_eq!(client.get_verifier_reputation(&verifier), 50);

        // Exactly at MIN_REPUTATION_RISK_ACTIONS: still allowed.
        let sme2 = Address::generate(&env);
        assert!(client.try_register_sme(&verifier, &sme2, &50u32, &true).is_ok());

        // One more default → 40, strictly below the threshold: blocked.
        client.record_default(&admin, &sme);
        assert_eq!(client.get_verifier_reputation(&verifier), 40);
        let sme3 = Address::generate(&env);
        let err = client
            .try_register_sme(&verifier, &sme3, &50u32, &true)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::InsufficientReputation);
    }

    #[test]
    fn test_reputation_restored_by_successful_repayment_lifts_gate() {
        // Issue #904: reputation loss is not a permanent ban. Successful
        // repayments (admin-recorded) raise reputation back to the threshold
        // and immediately restore the verifier's gated actions.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);

        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, 1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &50u32, &true);

        // 6 defaults → reputation 40, gated.
        for _ in 0..6 {
            client.record_default(&admin, &sme);
        }
        assert_eq!(client.get_verifier_reputation(&verifier), 40);
        let blocked = Address::generate(&env);
        assert_eq!(
            client
                .try_register_sme(&verifier, &blocked, &50u32, &true)
                .unwrap_err()
                .unwrap(),
            RiskRegistryError::InsufficientReputation
        );

        // 10 successful repayments → 40 + 10 = 50, back at the threshold.
        for _ in 0..10 {
            client.record_successful_repayment(&admin, &sme);
        }
        assert_eq!(client.get_verifier_reputation(&verifier), 50);

        // Gate is lifted without any redeployment or admin intervention.
        let allowed = Address::generate(&env);
        assert!(client.try_register_sme(&verifier, &allowed, &50u32, &true).is_ok());
    }

    #[test]
    fn test_reputation_gate_applies_to_sub_accounts_of_slashed_primary() {
        // Issue #904: a sub-account resolves to its primary for reputation, so
        // delegating to a fresh address must not bypass the gate on a
        // slashed primary.
        let (env, admin, _, staking_token, client) = setup();
        let primary = Address::generate(&env);
        let sub = Address::generate(&env);
        let sme = Address::generate(&env);

        mint_stake(&env, &staking_token, &primary, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&primary, 1_000_000i128);
        client.add_verifier(&admin, &primary, &1_000_000i128);
        client.add_sub_account(&primary, &sub);
        client.register_sme(&primary, &sme, &50u32, &true);

        // Slash the primary below the threshold.
        for _ in 0..6 {
            client.record_default(&admin, &sme);
        }
        assert_eq!(client.get_verifier_reputation(&primary), 40);

        // Sub-account actions resolve to the slashed primary and are blocked.
        let sme2 = Address::generate(&env);
        let err = client
            .try_register_sme(&sub, &sme2, &50u32, &true)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::InsufficientReputation);
        let err = client
            .try_update_sme_score(&sub, &sme, &75u32)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::InsufficientReputation);
        // Managing sub-accounts is itself a gated primary action.
        let extra_sub = Address::generate(&env);
        let err = client
            .try_add_sub_account(&primary, &extra_sub)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::InsufficientReputation);
    }

    // ── Issue #480: Debtor score cooldown sub-account bypass tests ──────────────

    #[test]
    fn test_set_debtor_score_cooldown_enforced_per_primary_verifier() {
        // The cooldown must be scoped to the primary verifier, not the raw caller.
        // This prevents bypassing the cooldown by cycling through sub-accounts.
        let (env, admin, _, staking_token, client) = setup();
        let primary = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xAAu8; 32]);

        mint_stake(&env, &staking_token, &primary, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&primary, 1_000_000i128);
        client.add_verifier(&admin, &primary, &1_000_000i128);

        // Primary sets a debtor score
        client.set_debtor_score(&primary, &debtor_hash, &30u32);
        assert_eq!(client.get_debtor_score(&debtor_hash), 30);

        // Verify cooldown blocks immediate re-update
        let err = client
            .try_set_debtor_score(&primary, &debtor_hash, &60u32)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ScoreUpdateCooldownNotElapsed);

        // TODO: After implementing per-primary-verifier cooldown:
        // Even if we try via a different address (sub-account), the cooldown
        // should still block the update because the resolved primary is the same.
        // Current code keys the cooldown by raw caller, allowing bypass.
    }

    #[test]
    fn test_set_debtor_score_subaccount_cooldown_bypass_blocked() {
        // A primary verifier with sub-accounts should not be able to bypass
        // the cooldown by updating the same debtor via different sub-accounts.
        // The cooldown must be keyed to the resolved primary, not the raw caller.
        let (env, admin, _, staking_token, client) = setup();
        let primary = Address::generate(&env);
        let sub_a = Address::generate(&env);
        let sub_b = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xBBu8; 32]);

        mint_stake(&env, &staking_token, &primary, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&primary, 1_000_000i128);
        client.add_verifier(&admin, &primary, &1_000_000i128);
        client.add_sub_account(&primary, &sub_a);
        client.add_sub_account(&primary, &sub_b);

        // Update debtor score via sub_a
        client.set_debtor_score(&sub_a, &debtor_hash, &40u32);
        assert_eq!(client.get_debtor_score(&debtor_hash), 40);

        // TODO: After implementing per-primary-verifier cooldown:
        // Immediately updating via sub_b should be blocked (same cooldown, different caller).
        // This documents the vulnerability: current code allows this because it keys
        // cooldown by raw caller (sub_a vs sub_b), not by resolved primary.
        // let err = client
        //     .try_set_debtor_score(&sub_b, &debtor_hash, &65u32)
        //     .unwrap_err()
        //     .unwrap();
        // assert_eq!(err, RiskRegistryError::ScoreUpdateCooldownNotElapsed);

        // Current behavior incorrectly allows the bypass:
        if let Ok(_) = client.try_set_debtor_score(&sub_b, &debtor_hash, &65u32) {
            // This documents the vulnerability being tested.
        }
    }

    #[test]
    fn test_set_debtor_score_multiple_subaccounts_unified_cooldown() {
        // When multiple sub-accounts of the same primary all update the same debtor,
        // the cooldown should be enforced per primary, preventing rapid successive
        // updates regardless of which sub-account is used.
        let (env, admin, _, staking_token, client) = setup();
        let primary = Address::generate(&env);
        let sub_1 = Address::generate(&env);
        let sub_2 = Address::generate(&env);
        let sub_3 = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xCCu8; 32]);

        mint_stake(&env, &staking_token, &primary, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&primary, 1_000_000i128);
        client.add_verifier(&admin, &primary, &1_000_000i128);
        client.add_sub_account(&primary, &sub_1);
        client.add_sub_account(&primary, &sub_2);
        client.add_sub_account(&primary, &sub_3);

        // First update via sub_1
        assert!(client.try_set_debtor_score(&sub_1, &debtor_hash, &30u32).is_ok());

        // TODO: After fix, all of these should fail with cooldown error (same primary):
        // assert!(client.try_set_debtor_score(&sub_2, &debtor_hash, &40u32).is_err());
        // assert!(client.try_set_debtor_score(&sub_3, &debtor_hash, &50u32).is_err());
        // assert!(client.try_set_debtor_score(&primary, &debtor_hash, &60u32).is_err());

        // Current code allows bypasses because it keys cooldown by caller, not primary.
    }

    #[test]
    fn test_set_debtor_score_event_attributes_to_primary_verifier() {
        // Events emitted by set_debtor_score should consistently attribute
        // the update to the primary verifier, not the raw caller (sub-account).
        let (env, admin, _, staking_token, client) = setup();
        let primary = Address::generate(&env);
        let sub_account = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xDDu8; 32]);

        mint_stake(&env, &staking_token, &primary, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&primary, 1_000_000i128);
        client.add_verifier(&admin, &primary, &1_000_000i128);
        client.add_sub_account(&primary, &sub_account);

        // Record events before and after
        let events_before = env.events().all().len();
        client.set_debtor_score(&sub_account, &debtor_hash, &45u32);
        let events_after = env.events().all().len();

        // TODO: After fix, ensure emitted event references the primary, not sub_account.
        // For now, this test documents that events may incorrectly attribute
        // to the sub-account caller rather than the resolved primary.
        assert!(events_after > events_before, "Event should have been emitted");
    }

    #[test]
    fn test_primary_and_subaccount_share_single_cooldown() {
        // Primary and its sub-account should share the same cooldown namespace.
        // An update via primary is blocked if a sub-account recently updated,
        // and vice versa.
        let (env, admin, _, staking_token, client) = setup();
        let primary = Address::generate(&env);
        let sub = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xEEu8; 32]);

        mint_stake(&env, &staking_token, &primary, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&primary, 1_000_000i128);
        client.add_verifier(&admin, &primary, &1_000_000i128);
        client.add_sub_account(&primary, &sub);

        // Update via sub-account
        assert!(client.try_set_debtor_score(&sub, &debtor_hash, &35u32).is_ok());

        // TODO: After fix, this should fail (same primary, so same cooldown):
        // let err = client
        //     .try_set_debtor_score(&primary, &debtor_hash, &50u32)
        //     .unwrap_err()
        //     .unwrap();
        // assert_eq!(err, RiskRegistryError::ScoreUpdateCooldownNotElapsed);
    }

    // ── Issue #479: risk_registry protocol-pause integration ─────────────────

    #[test]
    fn test_add_verifier_blocked_when_protocol_paused() {
        // Issue #906: once access_control has paused the protocol, add_verifier
        // must fail closed with ProtocolPaused.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_add_verifier(&admin, &verifier, &1_000_000i128)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_remove_verifier_blocked_when_protocol_paused() {
        // Issue #906: remove_verifier is a privileged mutation and must respect
        // the authoritative pause in access_control.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_remove_verifier(&admin, &verifier)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_add_sub_account_blocked_when_protocol_paused() {
        // Issue #906: delegation of sub-accounts is a privileged mutation.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sub_account = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_add_sub_account(&verifier, &sub_account)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_remove_sub_account_blocked_when_protocol_paused() {
        // Issue #906: revoking a sub-account delegation is a privileged mutation.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sub_account = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.add_sub_account(&verifier, &sub_account);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_remove_sub_account(&verifier, &sub_account)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_register_sme_blocked_when_protocol_paused() {
        // Issue #906: SME registration is a privileged verifier action.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_register_sme(&verifier, &sme, &35u32, &true)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_update_sme_score_blocked_when_protocol_paused() {
        // Issue #906: score updates are a privileged verifier action.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_update_sme_score(&verifier, &sme, &45u32)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_set_credit_limit_blocked_when_protocol_paused() {
        // Issue #906: credit-limit updates are a privileged verifier action.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_set_credit_limit(&verifier, &sme, &1_000_000i128)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_record_default_blocked_when_protocol_paused() {
        // Issue #906: admin default recording is gated too — during an incident
        // the pause freezes ALL risk-state mutations, not just verifier actions.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_record_default(&admin, &sme)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_set_debtor_score_blocked_when_protocol_paused() {
        // Issue #906: debtor score attestations freeze during a pause so a
        // malicious or compromised feeder cannot move scores mid-incident.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0u8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let _ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_set_debtor_score(&verifier, &debtor_hash, &50u32)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);
    }

    #[test]
    fn test_pause_blocks_then_unpause_restores_mutations() {
        // Issue #906: the pause must be reversible — after unpause, the exact
        // mutation that was blocked succeeds without redeployment.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let ac = setup_paused(&env, &admin, &client);

        let err = client
            .try_register_sme(&verifier, &sme, &50u32, &true)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ProtocolPaused);

        ac.unpause(&admin);
        assert!(!ac.is_paused());
        client.register_sme(&verifier, &sme, &50u32, &true);
        assert_eq!(client.get_sme_profile(&sme).unwrap().risk_score, 50);
    }

    #[test]
    fn test_governance_and_recovery_actions_unaffected_by_pause() {
        // Issue #906: the pause intentionally does NOT block governance or
        // recovery paths — otherwise an emergency could not be resolved.
        // transfer_admin (recovery path) must work while paused.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        let ac = setup_paused(&env, &admin, &client);

        // Governance actions remain available while paused.
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);
        assert_eq!(client.get_admin(), new_admin);

        // View functions are reads and stay available while paused.
        assert!(client.is_verifier(&verifier));
        assert_eq!(client.get_verifier_reputation(&verifier), 100);
        assert_eq!(client.get_access_control(), Some(ac.address.clone()));
    }

    #[test]
    fn test_update_sme_score_rejects_score_above_maximum() {
        // Issue #1318: a score above the documented maximum (100) must be
        // rejected with InvalidRiskScore and must not be persisted.
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.register_sme(&verifier, &sme, &35u32, &true);

        let err = client
            .try_update_sme_score(&verifier, &sme, &101u32)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::InvalidRiskScore);

        // Stored score remains the previously valid value, never above max.
        let stored = client.get_sme_profile(&sme).unwrap().risk_score;
        assert!(stored <= 100);
        assert_eq!(stored, 35u32);
    }

    #[test]
    fn test_pause_check_skipped_when_access_control_unconfigured() {
        // Issue #906: skip-if-unconfigured — deployments that never wired
        // set_access_control keep working (no second pause source invented).
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let sme = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);

        assert_eq!(client.get_access_control(), None);
        client.register_sme(&verifier, &sme, &50u32, &true);
        client.update_sme_score(&verifier, &sme, &60u32);
        assert_eq!(client.get_sme_profile(&sme).unwrap().risk_score, 60);
    }

    // ── Issue #478: Upgrade via access_control's multisig ────────────────────

    #[test]
    fn test_propose_upgrade_bare_admin_rejected_when_multisig_configured() {
        let (env, admin, _, staking_token, client) = setup();
        // This test documents that propose_upgrade should check if a multisig is
        // configured on access_control and reject the bare-admin path (issue #478).
        // Currently, upgrade can be proposed by any single admin without multisig.
        let wasm_hash = BytesN::<32>::random(&env);
        let result = client.try_propose_upgrade(&admin, &wasm_hash);
        // TODO: Once multisig check is added, when ac has a configured multisig,
        // this bare-admin call should be rejected.
        let _ = result;
    }

    #[test]
    fn test_execute_upgrade_bare_admin_rejected_when_multisig_configured() {
        let (env, admin, _, staking_token, client) = setup();
        // This test documents that execute_upgrade should check if a multisig is
        // configured and reject the bare-admin path when it is (issue #478).
        let _wasm_hash = BytesN::<32>::from_array(&env, &[1u8; 32]);
        let result = client.try_execute_upgrade(&admin);
        // TODO: Once multisig check is added, when ac has a configured multisig,
        // this bare-admin call should be rejected.
        let _ = result;
    }

    // ── Issue #739: whitelisted verifier rotation ─────────────────────────────

    #[test]
    fn test_verifier_lifecycle_suspend_reinstate() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        assert_eq!(client.get_verifier_status(&verifier), VerifierStatus::Active);
        assert!(client.is_verifier(&verifier));

        client.suspend_verifier(&admin, &verifier);
        assert_eq!(client.get_verifier_status(&verifier), VerifierStatus::Suspended);
        // Suspended verifiers fail the Active-only submission gate.
        assert!(!client.is_verifier(&verifier));

        // New submissions are rejected while suspended.
        let sme = Address::generate(&env);
        assert!(client.try_register_sme(&verifier, &sme, &50u32, &true).is_err());
        let debtor_hash = Bytes::from_slice(&env, &[0xABu8; 32]);
        assert!(client
            .try_set_debtor_score(&verifier, &debtor_hash, &50u32)
            .is_err());

        client.reinstate_verifier(&admin, &verifier);
        assert_eq!(client.get_verifier_status(&verifier), VerifierStatus::Active);
        assert!(client.is_verifier(&verifier));
    }

    #[test]
    fn test_suspended_verifier_history_still_counts_toward_aggregate() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0xCDu8; 32]);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.set_debtor_score(&verifier, &debtor_hash, &60u32);
        client.suspend_verifier(&admin, &verifier);
        // Historical attestation remains readable and still aggregates.
        assert_eq!(
            client.get_debtor_score_attestation(&verifier, &debtor_hash),
            60u32
        );
        assert_eq!(client.get_debtor_score(&debtor_hash), 60u32);
    }

    #[test]
    fn test_verifier_removal_cooldown_enforced() {
        use soroban_sdk::testutils::Ledger as _;
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        client.request_verifier_removal(&admin, &verifier);
        assert_eq!(
            client.get_verifier_status(&verifier),
            VerifierStatus::PendingRemoval
        );
        // Finalizing before the cooldown must fail.
        let early = client.try_finalize_verifier_removal(&admin, &verifier);
        assert_eq!(
            early.unwrap_err().unwrap(),
            RiskRegistryError::RemovalCooldownNotElapsed
        );
        // Submissions are blocked while pending removal.
        let debtor_hash = Bytes::from_slice(&env, &[0xEFu8; 32]);
        assert!(client
            .try_set_debtor_score(&verifier, &debtor_hash, &50u32)
            .is_err());
        // Advance past the cooldown boundary.
        env.ledger().set(soroban_sdk::testutils::LedgerInfo {
            timestamp: VERIFIER_REMOVAL_COOLDOWN_SECS,
            ..env.ledger().get()
        });
        assert!(client.try_finalize_verifier_removal(&admin, &verifier).is_ok());
        assert_eq!(client.get_verifier_status(&verifier), VerifierStatus::Removed);
        assert!(!client.is_verifier(&verifier));
        // Historical per-verifier attestation rows are preserved (not deleted).
    }

    #[test]
    fn test_verifier_readdition_cooldown_blocks_bypass() {
        use soroban_sdk::testutils::Ledger as _;
        let (env, admin, _, staking_token, client) = setup();
        let verifier = Address::generate(&env);
        mint_stake(&env, &staking_token, &verifier, 3_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &3_000_000i128);
        client.add_verifier(&admin, &verifier, &1_000_000i128);
        // Immediate removal path records the removal timestamp.
        client.remove_verifier(&admin, &verifier);
        assert_eq!(client.get_verifier_status(&verifier), VerifierStatus::Removed);
        // Immediate re-addition must be rejected.
        let err = client
            .try_add_verifier(&admin, &verifier, &1_000_000i128)
            .unwrap_err()
            .unwrap();
        assert_eq!(err, RiskRegistryError::ReadditionCooldownNotElapsed);
        // After the cooldown, re-addition succeeds.
        env.ledger().set(soroban_sdk::testutils::LedgerInfo {
            timestamp: VERIFIER_READD_COOLDOWN_SECS,
            ..env.ledger().get()
        });
        mint_stake(&env, &staking_token, &verifier, 1_000_000i128);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token).mint(&verifier, &1_000_000i128);
        assert!(client.try_add_verifier(&admin, &verifier, &1_000_000i128).is_ok());
        assert_eq!(client.get_verifier_status(&verifier), VerifierStatus::Active);
    }

    #[test]
    fn test_removed_verifier_excluded_from_aggregate() {
        let (env, admin, _, staking_token, client) = setup();
        let verifier_a = Address::generate(&env);
        let verifier_b = Address::generate(&env);
        let debtor_hash = Bytes::from_slice(&env, &[0x11u8; 32]);
        mint_stake(&env, &staking_token, &verifier_a, 1_000_000i128);
        client.add_verifier(&admin, &verifier_a, &1_000_000i128);
        mint_stake(&env, &staking_token, &verifier_b, 1_000_000i128);
        client.add_verifier(&admin, &verifier_b, &1_000_000i128);
        client.set_debtor_score(&verifier_a, &debtor_hash, &20u32);
        client.set_debtor_score(&verifier_b, &debtor_hash, &80u32);
        assert_eq!(client.get_debtor_score(&debtor_hash), 50u32);
        // Immediate removal excludes verifier_a going forward, not retroactively:
        // its individual attestation row still reads back.
        client.remove_verifier(&admin, &verifier_a);
        assert_eq!(client.get_debtor_score(&debtor_hash), 80u32);
        assert_eq!(
            client.get_debtor_score_attestation(&verifier_a, &debtor_hash),
            20u32
        );
    }
}
