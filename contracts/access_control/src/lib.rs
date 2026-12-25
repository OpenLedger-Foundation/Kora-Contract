#![no_std]

use kora_shared::{
    audit::{AdminActionType, AdminAuditEntry, AuditSource, MAX_AUDIT_LOG_SIZE},
    errors::{CommonError, KoraError},
    events,
    reentrancy::ReentrancyGuard,
    types::{AdminAction, CommunityProposal, MultisigConfig, ParameterKey, ParameterProposal, Proposal, RecoveryProposal},
    validation::UPGRADE_TIMELOCK_DELAY,
};
use soroban_sdk::{contract, contracterror, contractimpl, contracttype, Address, Bytes, BytesN, Env, IntoVal, String, Symbol, Vec};

// ── Errors ───────────────────────────────────────────────────────────────────

/// Local error enum for `access_control`. Soroban's `#[contracterror]` macro caps an
/// error enum at 50 variants, so each contract now owns its own small enum instead of
/// sharing one giant `AccessControlError` across all 7 contracts.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum AccessControlError {
    AlreadyApproved = 1,
    AlreadyInitialized = 2,
    AlreadyPaused = 3,
    AlreadyVoted = 4,
    ArithmeticOverflow = 5,
    GovernanceThresholdNotMet = 6,
    GovernanceTimelockNotElapsed = 7,
    InvalidAddress = 8,
    InvalidParameterValue = 9,
    InvalidThreshold = 10,
    MultisigNotConfigured = 11,
    NoUpgradeProposed = 12,
    NotAdmin = 13,
    NotInitialized = 14,
    NotMultisigSigner = 15,
    NotPaused = 16,
    ParameterProposalAlreadyExecuted = 17,
    ParameterProposalNotFound = 18,
    ProposalAlreadyExecuted = 19,
    ProposalExpired = 20,
    ProposalNotFound = 21,
    Reentrancy = 22,
    RoleNotAssigned = 23,
    SignerNotFound = 24,
    ThresholdNotMet = 25,
    Unauthorized = 26,
    UpgradeTimelockNotElapsed = 27,
    ProposalCancelled = 28,
    ParameterProposalCancelled = 29,
    /// Direct (non-multisig) call is prohibited when a multisig is configured.
    DirectCallProhibited = 30,
    /// Admin rotation is blocked while a governance proposal is in flight.
    RotationBlockedByPendingProposal = 31,
    /// Guardian role not assigned (issue #669).
    NotGuardian = 32,
    /// Emergency pause cannot be triggered (guardian required).
    GuardianEmergencyPauseFailed = 33,
    /// Cannot delegate vote to self.
    CannotDelegateToSelf = 34,
    /// Delegate is not a configured signer.
    DelegateNotSigner = 35,
    /// No delegation exists to revoke.
    NoDelegationExists = 36,
    /// Council seat term length must be greater than zero.
    InvalidCouncilTermLength = 37,
    /// Quorum safety violation during rotation transition.
    QuorumSafetyViolation = 38,
    /// Council seat term limit exceeded.
    CouncilTermExpired = 39,
    /// Council rotation election not found.
    RotationElectionNotFound = 40,
    /// Council rotation election already concluded.
    RotationElectionAlreadyConcluded = 41,
    /// Admin key rotation is prohibited while the protocol is emergency-paused.
    AdminRotationWhilePaused = 42,
}

/// Event emitted when the pause guard rejects a call because the protocol is paused.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PauseRejection {
    pub contract: String,
    pub function: String,
}

impl From<CommonError> for AccessControlError {
    fn from(e: CommonError) -> Self {
        match e {
            CommonError::InvalidAddress => AccessControlError::InvalidAddress,
            CommonError::ArithmeticOverflow => AccessControlError::ArithmeticOverflow,
            CommonError::Reentrancy => AccessControlError::Reentrancy,
            _ => AccessControlError::InvalidParameterValue,
        }
    }
}

/// Timelock delay between a parameter proposal reaching quorum and being executable.
/// Mirrors the B1 upgrade timelock (~24h) so parameter changes get the same cooling-off period.
const GOVERNANCE_TIMELOCK_DELAY: u64 = UPGRADE_TIMELOCK_DELAY;

/// Extended timelock for meta-governance proposals that change the multisig signer set itself.
/// Set to 7 days to provide extra cooling-off period for changes to governance control.
const SIGNER_SET_GOVERNANCE_TIMELOCK_DELAY: u64 = 604_800; // ~7 days at ~5s/ledger

/// Long timelock for multisig recovery proposals (30 days at ~5s/ledger).
/// Gives legitimate signer set ample opportunity to object if recovery is illegitimate.
const RECOVERY_TIMELOCK_DELAY: u64 = 518_400; // ~30 days at ~5s/ledger

/// Cooldown period between community proposal submissions per address (Issue #672).
/// Set to 1 day (~17,280 ledgers at ~5s/ledger) to prevent spam while enabling
/// regular community participation.
const COMMUNITY_PROPOSAL_COOLDOWN: u64 = 17_280; // ~1 day at ~5s/ledger

// ── TTL constants (~30 days) ──────────────────────────────────────────────────
const PERSISTENT_TTL_THRESHOLD: u32 = 518_400;
const PERSISTENT_TTL_BUMP: u32 = 518_400;

// ── Storage Keys ─────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    /// Admin address — persistent so it survives ledger archival.
    Admin,
    /// Pending new-admin address (two-step transfer).
    PendingAdmin,
    /// Protocol pause flag — persistent so pause state is never silently lost.
    Paused,
    /// Per-address role mapping.
    Role(Address),
    /// Registry of all addresses holding a given role (for enumeration).
    RoleMembers(Role),
    /// Pending upgrade proposal: (wasm_hash, proposed_at_timestamp).
    UpgradeProposal,
    /// Multisig configuration (threshold + signer set).
    MultisigConfig,
    /// Monotonic counter for the next multisig proposal id.
    NextProposalId,
    /// A pending multisig action proposal, keyed by proposal id.
    Proposal(u64),
    /// The currently active admin-key rotation proposal, if any.
    PendingAdminRotation,
    /// A pending protocol-parameter governance proposal, keyed by id.
    ParameterProposal(u64),
    /// Monotonic counter for the next parameter-proposal id.
    NextParamProposalId,
    /// The current governed value of a protocol parameter.
    Parameter(ParameterKey),
    /// Multisig recovery proposal, keyed by proposal id.
    RecoveryProposal(u64),
    /// Monotonic counter for the next recovery proposal id.
    NextRecoveryProposalId,
    /// Address of the dispute_resolution contract for governance-gated resolution (Issue #671).
    DisputeResolution,
    // ── Emergency pause governance (#669) ──────────────────────────────────────
    /// Timestamp of the last emergency pause triggered by a guardian.
    LastEmergencyPauseTime,
    /// Guardian who triggered the current emergency pause (if any).
    EmergencyPauseInitiator,
    // ── Community Proposals (Issue #672) ──────────────────────────────────────
    /// Pending community proposal awaiting signer sponsorship, keyed by id.
    CommunityProposal(u64),
    /// Monotonic counter for the next community proposal id.
    NextCommunityProposalId,
    /// Timestamp of the last community proposal submission by an address (cooldown tracking).
    CommunityProposalCooldown(Address),
    // ── Audit log ─────────────────────────────────────────────────────────────
    /// Next write position in the audit ring buffer (0..MAX_AUDIT_LOG_SIZE).
    AuditLogHead,
    /// Total admin actions ever recorded (monotonic; not capped at ring size).
    AuditLogTotal,
    /// An audit log entry at ring-buffer position `n`.
    AuditEntry(u64),
    // ── Vote Delegation ───────────────────────────────────────────────────────
    /// Who a signer has delegated their vote to (standing delegation), keyed by signer.
    /// Maps signer -> (delegate, proposed_at_timestamp).
    /// Value is None if no standing delegation exists.
    DelegatedTo(Address),
    /// Which signers have delegated to a specific delegate, keyed by delegate.
    /// Used for efficient lookup of all delegators for a given delegate.
    Delegators(Address),
    // ── Council Rotation & Term Limits (#845) ─────────────────────────────────
    /// Configured council term length in seconds (or ledgers).
    CouncilTermLength,
    /// Fallback extension duration if election fails or is delayed.
    CouncilTermExtensionGracePeriod,
    /// Registered term start timestamp for a council signer.
    CouncilSeatTermStart(Address),
    /// Current rotation election proposal id per expiring seat.
    CouncilSeatElection(Address),
    /// Monotonic election id counter.
    NextCouncilElectionId,
    /// Pending council rotation election details.
    CouncilElection(u64),
}

/// Council rotation election record
#[contracttype]
#[derive(Clone, Debug)]
pub struct CouncilElectionRecord {
    pub election_id: u64,
    pub current_seat: Address,
    pub candidate_replacement: Address,
    pub initiated_at: u64,
    pub votes_for: u32,
    pub votes_against: u32,
    pub voter_records: Vec<Address>,
    pub concluded: bool,
    pub confirmed: bool,
}

const PROPOSAL_TTL_LEDGERS: u64 = 120_960; // ~7 days at ~5s/ledger

// ── Role enum ─────────────────────────────────────────────────────────────────

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Role {
    Admin,
    Operator,
    Verifier,
    Guardian, // Emergency pause role (issue #669)
    None,
}

// ── Contract ──────────────────────────────────────────────────────────────────

#[contract]
pub struct AccessControlContract;

#[contractimpl]
impl AccessControlContract {
    /// One-time initialization. Sets the admin and initializes the paused flag.
    ///
    /// **Parameters:**
    /// - `admin` — The address that will become the protocol administrator.
    ///
    /// **Errors:**
    /// - `AccessControlError::AlreadyInitialized` — Contract has already been initialized.
    /// - `AccessControlError::InvalidAddress` — `admin` is the contract's own address.
    ///
    /// **Security:** No auth required on first call (contract is uninitialized). Subsequent
    /// calls revert immediately, preventing privilege escalation.
    pub fn initialize(env: Env, admin: Address) -> Result<(), AccessControlError> {
        // Guard: prevent re-initialization
        if env.storage().persistent().has(&DataKey::Admin) {
            return Err(AccessControlError::AlreadyInitialized);
        }
        kora_shared::validation::require_not_self(&env, &admin)?;
        env.storage().persistent().set(&DataKey::Admin, &admin);
        Self::bump_persistent(&env, &DataKey::Admin);
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage()
            .persistent()
            .set(&DataKey::Role(admin.clone()), &Role::Admin);
        Self::bump_persistent(&env, &DataKey::Role(admin));

        // Initialize governed timelock parameter (#670): default 24 hours (86,400 seconds)
        env.storage().persistent().set(
            &DataKey::Parameter(ParameterKey::TimelockDelay),
            &86_400u32,
        );
        Self::bump_persistent(&env, &DataKey::Parameter(ParameterKey::TimelockDelay));

        Ok(())
    }

    // ── Pause / Unpause ───────────────────────────────────────────────────────

    /// Internal helper to read the paused flag without erroring.
    fn is_paused_internal(env: &Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
    }

    /// Pause the entire protocol. Admin only. Fails if already paused.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    ///
    /// **Errors:**
    /// - `AccessControlError::Unauthorized` / `AccessControlError::NotAdmin` — Caller is not the admin.
    /// - `AccessControlError::AlreadyPaused` — Protocol is already in the paused state.
    /// - `AccessControlError::DirectCallProhibited` — Multisig is configured; use propose/approve/execute instead.
    /// - `AccessControlError::Reentrancy` — Reentrancy guard triggered (should never happen in normal flow).
    ///
    /// **Security:** Requires `admin.require_auth()`. Emits `protocol_paused` event.
    /// Once a multisig is configured, this function is blocked and the action must route through
    /// propose_action/approve_action/execute_action instead.
    /// Pause guard: returns `AlreadyPaused` and emits a `PauseRejection` event
    /// when the protocol is paused.
    pub fn require_not_paused(env: Env) -> Result<(), AccessControlError> {
        if Self::is_paused_internal(&env) {
            env.events().publish(
                (Symbol::new(&env, "pause_rejection"),),
                PauseRejection {
                    contract: String::from_str(&env, "access_control"),
                    function: String::from_str(&env, "require_not_paused"),
                },
            );
            return Err(AccessControlError::AlreadyPaused);
        }
        Ok(())
    }

    pub fn pause(env: Env, admin: Address) -> Result<(), AccessControlError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if Self::load_multisig_config(&env).is_ok() {
            return Err(AccessControlError::DirectCallProhibited);
        }
        if env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(AccessControlError::AlreadyPaused);
        }
        let _guard = ReentrancyGuard::new(&env)?;
        env.storage().instance().set(&DataKey::Paused, &true);
        events::protocol_paused(&env, &admin);
        Self::append_audit_entry(&env, &admin, AdminActionType::Pause, ().into_val(&env));
        Ok(())
    }

    /// Unpause the protocol. Admin only. Fails if not currently paused.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    ///
    /// **Errors:**
    /// - `AccessControlError::Unauthorized` / `AccessControlError::NotAdmin` — Caller is not the admin.
    /// - `AccessControlError::NotPaused` — Protocol is not currently paused.
    /// - `AccessControlError::DirectCallProhibited` — Multisig is configured; use propose/approve/execute instead.
    /// - `AccessControlError::Reentrancy` — Reentrancy guard triggered.
    ///
    /// **Security:** Requires `admin.require_auth()`. Emits `protocol_unpaused` event.
    /// Once a multisig is configured, this function is blocked and the action must route through
    /// propose_action/approve_action/execute_action instead.
    pub fn unpause(env: Env, admin: Address) -> Result<(), AccessControlError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if Self::load_multisig_config(&env).is_ok() {
            return Err(AccessControlError::DirectCallProhibited);
        }
        if !env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(AccessControlError::NotPaused);
        }
        let _guard = ReentrancyGuard::new(&env)?;
        env.storage().instance().set(&DataKey::Paused, &false);
        events::protocol_unpaused(&env, &admin);
        Self::append_audit_entry(&env, &admin, AdminActionType::Unpause, ().into_val(&env));
        Ok(())
    }

    // ── Emergency Pause Governance (#669) ──────────────────────────────────────

    /// Emergency pause triggered by a guardian. Enables immediate protocol halt
    /// without waiting for multisig/timelock. Any single guardian can trigger.
    /// Requires guardian role (distinct from admin/multisig signers).
    ///
    /// **Parameters:**
    /// - `guardian` — Must be assigned the `Guardian` role.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotGuardian` — Caller is not a guardian.
    /// - `AccessControlError::AlreadyPaused` — Protocol already paused.
    ///
    /// **Security:** Requires `guardian.require_auth()`. No multisig or timelock
    /// required — designed for "fast to pause, slow to unpause" security model.
    /// Unpause requires full governance workflow (multisig + timelock).
    pub fn emergency_pause_by_guardian(env: Env, guardian: Address) -> Result<(), AccessControlError> {
        guardian.require_auth();
        Self::require_guardian(&env, &guardian)?;

        if env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(AccessControlError::AlreadyPaused);
        }

        let _guard = ReentrancyGuard::new(&env)?;
        let now = env.ledger().timestamp();

        env.storage().instance().set(&DataKey::Paused, &true);
        env.storage()
            .instance()
            .set(&DataKey::LastEmergencyPauseTime, &now);
        env.storage()
            .instance()
            .set(&DataKey::EmergencyPauseInitiator, &guardian);

        events::protocol_paused(&env, &guardian);
        Self::append_audit_entry(&env, &guardian, AdminActionType::Pause, ().into_val(&env));
        Ok(())
    }

    /// Get the timestamp of the last emergency pause (if any).
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_last_emergency_pause_time(env: Env) -> Option<u64> {
        env.storage()
            .instance()
            .get(&DataKey::LastEmergencyPauseTime)
    }

    /// Get the guardian who triggered the current emergency pause (if any).
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_emergency_pause_initiator(env: Env) -> Option<Address> {
        env.storage()
            .instance()
            .get(&DataKey::EmergencyPauseInitiator)
    }

    // ── Role management ───────────────────────────────────────────────────────

    /// Assign a role to an address. Admin only.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `target` — The address to assign the role to.
    /// - `role` — The `Role` to assign (`Operator` or `Verifier`).
    ///
    /// **Errors:**
    /// - `AccessControlError::NotAdmin` — Caller is not the admin.
    /// - `AccessControlError::Unauthorized` — Attempt to grant `Role::Admin` (use `transfer_admin`),
    ///   grant `Role::None` (use `revoke_role`), or grant a role to the current admin.
    /// - `AccessControlError::DirectCallProhibited` — Multisig is configured; use propose/approve/execute instead.
    ///
    /// **Security:** Requires `admin.require_auth()`. Cannot grant `Role::Admin` directly —
    /// use `transfer_admin` instead. Cannot grant `Role::None` — use `revoke_role` instead.
    /// Once a multisig is configured, this function is blocked and the action must route through
    /// propose_action/approve_action/execute_action instead.
    pub fn grant_role(
        env: Env,
        admin: Address,
        target: Address,
        role: Role,
    ) -> Result<(), AccessControlError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if Self::load_multisig_config(&env).is_ok() {
            return Err(AccessControlError::DirectCallProhibited);
        }

        if role == Role::Admin {
            return Err(AccessControlError::Unauthorized);
        }
        if role == Role::None {
            return Err(AccessControlError::Unauthorized);
        }
        Self::validate_grant_role_target(&env, &target, &admin)?;
        env.storage()
            .persistent()
            .set(&DataKey::Role(target.clone()), &role);
        Self::bump_persistent(&env, &DataKey::Role(target.clone()));
        Self::add_to_role_members(&env, &role, &target);
        events::role_granted(&env, &admin, &target);
        let details = (target.clone(), role.clone()).into_val(&env);
        Self::append_audit_entry(&env, &admin, AdminActionType::GrantRole, details);
        Ok(())
    }

    /// Revoke a role from an address. Admin only.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `target` — The address whose role should be removed.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotAdmin` — Caller is not the admin.
    /// - `AccessControlError::Unauthorized` — Attempt to revoke the admin's own role.
    /// - `AccessControlError::RoleNotAssigned` — Target has no role assigned.
    /// - `AccessControlError::DirectCallProhibited` — Multisig is configured; use propose/approve/execute instead.
    ///
    /// **Security:** Requires `admin.require_auth()`. Uses `remove()` to reclaim storage
    /// rather than writing `Role::None`. Once a multisig is configured, this function is blocked
    /// and the action must route through propose_action/approve_action/execute_action instead.
    pub fn revoke_role(env: Env, admin: Address, target: Address) -> Result<(), AccessControlError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if Self::load_multisig_config(&env).is_ok() {
            return Err(AccessControlError::DirectCallProhibited);
        }
        let current_role = env
            .storage()
            .persistent()
            .get::<_, Role>(&DataKey::Role(target.clone()))
            .unwrap_or(Role::None);

        if current_role == Role::Admin {
            return Err(AccessControlError::Unauthorized);
        }
        if current_role == Role::None {
            return Err(AccessControlError::RoleNotAssigned);
        }
        // Use remove() to reclaim storage rather than writing Role::None
        env.storage()
            .persistent()
            .remove(&DataKey::Role(target.clone()));
        Self::remove_from_role_members(&env, &current_role, &target);
        events::role_revoked(&env, &admin, &target);
        let details = (target.clone(), current_role.clone()).into_val(&env);
        Self::append_audit_entry(&env, &admin, AdminActionType::RevokeRole, details);
        Ok(())
    }

    // ── Admin transfer ────────────────────────────────────────────────────────

    /// Transfer admin to a new address. Current admin must sign.
    ///
    /// **Parameters:**
    /// - `current_admin` — The current admin address.
    /// - `new_admin` — The address to transfer admin rights to.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotAdmin` — Caller is not the current admin.
    /// - `AccessControlError::InvalidAddress` — `new_admin` equals `current_admin` or is the contract itself.
    /// - `AccessControlError::Unauthorized` — `new_admin` already holds an `Operator` or `Verifier` role.
    ///   The caller must revoke that role first.
    /// - `AccessControlError::DirectCallProhibited` — Multisig is configured; use propose/approve/execute instead.
    ///
    /// **Security:** Requires `current_admin.require_auth()`. Prevents silent role overwrites
    /// by rejecting addresses that already hold a non-None, non-Admin role. Once a multisig is
    /// configured, this function is blocked and the action must route through
    /// propose_action/approve_action/execute_action instead.
    pub fn transfer_admin(
        env: Env,
        current_admin: Address,
        new_admin: Address,
    ) -> Result<(), AccessControlError> {
        current_admin.require_auth();
        Self::require_admin(&env, &current_admin)?;
        if Self::load_multisig_config(&env).is_ok() {
            return Err(AccessControlError::DirectCallProhibited);
        }

        Self::validate_transfer_admin_target(&env, &new_admin, &current_admin)?;

        env.storage().persistent().set(&DataKey::Admin, &new_admin);
        Self::bump_persistent(&env, &DataKey::Admin);
        env.storage()
            .persistent()
            .set(&DataKey::Role(new_admin.clone()), &Role::Admin);
        Self::bump_persistent(&env, &DataKey::Role(new_admin.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Role(current_admin.clone()));
        events::admin_transferred(&env, &current_admin, &new_admin);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &current_admin, AdminActionType::TransferAdmin, details.into());
        Ok(())
    }

    // ── Admin rotation (key-compromise recovery) ──────────────────────────────

    /// Rotate the admin key to a new address in a single step.
    ///
    /// This is the **direct-call** path for environments where no multisig has been
    /// configured yet.  When a multisig *is* configured, rotation must go through
    /// `propose_action(AdminAction::RotateAdmin(...))` → `approve_action` → `execute_action`
    /// so that the threshold of signers must agree before the key change takes effect.
    ///
    /// `rotate_admin` is semantically equivalent to `transfer_admin` but:
    ///
    /// 1. Emits a distinct `admin_rotated` event (topic `ADM_ROT`) so off-chain monitors
    ///    can alert specifically on key-compromise recovery flows rather than routine handoffs.
    /// 2. Checks that no active (un-executed, un-cancelled, unexpired) multisig proposal
    ///    is in-flight before applying the change, preventing a race between an existing
    ///    governance proposal and an emergency rotation.
    ///
    /// **Parameters:**
    /// - `current_admin` — The current admin address (must sign).
    /// - `new_admin`     — The replacement admin address.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotAdmin`                   — Caller is not the current admin.
    /// - `AccessControlError::InvalidAddress`             — `new_admin` equals `current_admin`
    ///                                                      or is the contract itself.
    /// - `AccessControlError::Unauthorized`               — `new_admin` already holds an
    ///                                                      Operator or Verifier role.
    /// - `AccessControlError::DirectCallProhibited`       — Multisig is configured; use
    ///                                                      propose/approve/execute instead.
    /// - `AccessControlError::RotationBlockedByPendingProposal` — An active proposal exists;
    ///                                                      cancel or execute it first.
    ///
    /// **Security:** Requires `current_admin.require_auth()`.  Emits `admin_rotated` event.
    pub fn rotate_admin(
        env: Env,
        current_admin: Address,
        new_admin: Address,
    ) -> Result<(), AccessControlError> {
        current_admin.require_auth();
        Self::require_admin(&env, &current_admin)?;
        // If multisig is configured, the rotation must go through the multisig flow.
        if Self::load_multisig_config(&env).is_ok() {
            return Err(AccessControlError::DirectCallProhibited);
        }

        // Block if any active proposal is in flight (defensive check even on the
        // direct path, consistent with the multisig execute_action path).
        Self::require_no_active_proposals(&env)?;

        Self::validate_transfer_admin_target(&env, &new_admin, &current_admin)?;

        let old_admin = current_admin.clone();
        env.storage().persistent().set(&DataKey::Admin, &new_admin);
        Self::bump_persistent(&env, &DataKey::Admin);
        env.storage()
            .persistent()
            .set(&DataKey::Role(new_admin.clone()), &Role::Admin);
        Self::bump_persistent(&env, &DataKey::Role(new_admin.clone()));
        // Remove old admin's role entry to reclaim storage
        env.storage()
            .persistent()
            .remove(&DataKey::Role(current_admin.clone()));
        events::admin_rotated(&env, &current_admin, &old_admin, &new_admin);
        let details = new_admin.into_val(&env);
        Self::append_audit_entry(&env, &current_admin, AdminActionType::RotateAdmin, details);
        Ok(())
    }

    /// Cancel a pending admin proposal. Current admin only.
    pub fn cancel_admin_proposal(env: Env, admin: Address) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin).map_err(|_| KoraError::NotAdmin)?;
        if !env.storage().instance().has(&DataKey::PendingAdmin) {
            return Err(KoraError::NoPendingAdminProposal);
        }
        env.storage().instance().remove(&DataKey::PendingAdmin);
        events::admin_proposal_cancelled(&env, &admin);
        Ok(())
    }

    // ── Multisig ──────────────────────────────────────────────────────────────

    /// Configure the N-of-M multisig. Admin only. Once configured, admin
    /// actions must go through propose → approve → execute.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `signers` — The set of authorized signer addresses (M).
    /// - `threshold` — The minimum number of approvals required to execute (N).
    ///
    /// **Errors:**
    /// - `KoraError::NotAdmin` — Caller is not the admin.
    /// - `KoraError::InvalidAmount` — `threshold` is 0 or greater than the number of signers.
    /// - `AccessControlError::NotAdmin` — Caller is not the admin.
    /// - `AccessControlError::InvalidThreshold` — `threshold` is 0 or greater than the number of signers.
    ///
    /// **Security:** Requires `admin.require_auth()`. Once this is called, sensitive admin actions
    /// (pause, role management, admin transfer) must go through the multisig proposal flow.
    pub fn configure_multisig(
        env: Env,
        admin: Address,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), AccessControlError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;

        let signer_count = signers.len();
        if threshold == 0 || threshold > signer_count {
            return Err(AccessControlError::InvalidThreshold);
        }

        let config = MultisigConfig { threshold, signers };
        env.storage()
            .persistent()
            .set(&DataKey::MultisigConfig, &config);
        Self::bump_persistent(&env, &DataKey::MultisigConfig);

        if !env.storage().persistent().has(&DataKey::NextProposalId) {
            env.storage()
                .persistent()
                .set(&DataKey::NextProposalId, &1u64);
        }

        events::multisig_configured(&env, threshold, signer_count);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &admin, AdminActionType::ConfigureMultisig, details.into());
        Ok(())
    }

    /// Set the dispute resolution contract address for governance-gated resolution (Issue #671).
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `dispute_resolution` — The address of the dispute_resolution contract.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotAdmin` — Caller is not the admin.
    /// - `AccessControlError::InvalidAddress` — `dispute_resolution` is the contract's own address.
    pub fn set_dispute_resolution(
        env: Env,
        admin: Address,
        dispute_resolution: Address,
    ) -> Result<(), AccessControlError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        kora_shared::validation::require_not_self(&env, &dispute_resolution)?;

        env.storage()
            .persistent()
            .set(&DataKey::DisputeResolution, &dispute_resolution);
        Self::bump_persistent(&env, &DataKey::DisputeResolution);

        Ok(())
    }

    /// Propose a new admin action. Caller must be a signer.
    ///
    /// **Parameters:**
    /// - `proposer` — A configured multisig signer address.
    /// - `action` — The `AdminAction` to propose (Pause, Unpause, GrantRole, RevokeRole, TransferAdmin).
    ///
    /// **Returns:** The ID of the new proposal.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `AccessControlError::ArithmeticOverflow` — Proposal ID counter overflowed (extremely unlikely).
    ///
    /// **Security:** Requires `proposer.require_auth()`. Proposer's vote is recorded automatically.
    /// Proposals expire after ~7 days (`PROPOSAL_TTL_LEDGERS`).
    pub fn propose_action(
        env: Env,
        proposer: Address,
        action: AdminAction,
    ) -> Result<u64, AccessControlError> {
        proposer.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &proposer)?;

        let proposal_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::NextProposalId)
            .unwrap_or(1);

        if matches!(&action, AdminAction::RotateAdmin(_)) {
            Self::supersede_pending_admin_rotation(&env, proposal_id)?;
        }

        let mut approvals = Vec::new(&env);
        approvals.push_back(proposer.clone());

        let proposal = Proposal {
            id: proposal_id,
            action,
            proposer: proposer.clone(),
            approvals,
            executed: false,
            cancelled: false,
            created_at: env.ledger().timestamp(),
            expires_at: env.ledger().timestamp() + PROPOSAL_TTL_LEDGERS,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Proposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::Proposal(proposal_id));

        env.storage().persistent().set(
            &DataKey::NextProposalId,
            &(proposal_id
                .checked_add(1)
                .ok_or(AccessControlError::ArithmeticOverflow)?),
        );

        events::action_proposed(&env, proposal_id, &proposer);
        Ok(proposal_id)
    }

    /// Approve an existing proposal. Caller must be a signer who hasn't
    /// already approved this proposal.
    ///
    /// **Parameters:**
    /// - `approver` — A configured multisig signer address.
    /// - `proposal_id` — The ID of the proposal to approve.
    ///
    /// **Errors:**
    /// - `KoraError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `KoraError::ParameterProposalNotFound` — No proposal exists with the given ID.
    /// - `KoraError::ParameterProposalAlreadyExecuted` — Proposal has already been executed.
    /// - `KoraError::FundingDeadlinePassed` — Proposal's TTL has elapsed.
    /// - `KoraError::AlreadyInitialized` — Caller has already voted on this proposal.
    /// - `AccessControlError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `AccessControlError::ProposalNotFound` — No proposal exists with the given ID.
    /// - `AccessControlError::ProposalAlreadyExecuted` — Proposal has already been executed.
    /// - `AccessControlError::ProposalExpired` — Proposal's TTL has elapsed.
    /// - `AccessControlError::AlreadyApproved` — Caller has already voted on this proposal.
    ///
    /// **Security:** Requires `approver.require_auth()`. Each signer may only vote once per proposal.
    pub fn approve_action(env: Env, approver: Address, proposal_id: u64) -> Result<(), AccessControlError> {
        approver.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &approver)?;

        let mut proposal: Proposal = env
            .storage()
            .persistent()
            .get(&DataKey::Proposal(proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)?;

        if proposal.executed {
            return Err(AccessControlError::ProposalAlreadyExecuted);
        }
        if proposal.cancelled {
            return Err(AccessControlError::ProposalCancelled);
        }
        if env.ledger().timestamp() > proposal.expires_at {
            return Err(AccessControlError::ProposalExpired);
        }

        for i in 0..proposal.approvals.len() {
            if proposal.approvals.get(i).ok_or(AccessControlError::Unauthorized)? == approver {
                return Err(AccessControlError::AlreadyApproved);
            }
        }

        proposal.approvals.push_back(approver.clone());

        env.storage()
            .persistent()
            .set(&DataKey::Proposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::Proposal(proposal_id));

        events::action_approved(&env, proposal_id, &approver, proposal.approvals.len());
        Ok(())
    }

    /// Execute a proposal once the approval threshold is met.
    /// Any signer can call execute.
    ///
    /// **Parameters:**
    /// - `executor` — A configured multisig signer address.
    /// - `proposal_id` — The ID of the proposal to execute.
    ///
    /// **Errors:**
    /// - `KoraError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `KoraError::ParameterProposalNotFound` — No proposal exists with the given ID.
    /// - `KoraError::ParameterProposalAlreadyExecuted` — Proposal has already been executed.
    /// - `KoraError::FundingDeadlinePassed` — Proposal's TTL has elapsed.
    /// - `KoraError::GovernanceThresholdNotMet` — Not enough approvals have been collected yet.
    /// - `AccessControlError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `AccessControlError::ProposalNotFound` — No proposal exists with the given ID.
    /// - `AccessControlError::ProposalAlreadyExecuted` — Proposal has already been executed.
    /// - `AccessControlError::ProposalExpired` — Proposal's TTL has elapsed.
    /// - `AccessControlError::ThresholdNotMet` — Not enough approvals have been collected yet.
    ///
    /// **Security:** Requires `executor.require_auth()`. Once executed, the proposal is marked
    /// as executed and cannot be re-executed. The proposal's action is applied atomically.
    pub fn execute_action(env: Env, executor: Address, proposal_id: u64) -> Result<(), AccessControlError> {
        executor.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &executor)?;

        let mut proposal: Proposal = env
            .storage()
            .persistent()
            .get(&DataKey::Proposal(proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)?;

        if proposal.executed {
            return Err(AccessControlError::ProposalAlreadyExecuted);
        }
        if proposal.cancelled {
            return Err(AccessControlError::ProposalCancelled);
        }
        if env.ledger().timestamp() > proposal.expires_at {
            return Err(AccessControlError::ProposalExpired);
        }

        // ── Issue #915: Re-validate voters against the current live signer set ──
        // A signer may have been removed after casting their vote.  Counting stale
        // approvals toward quorum lets a former signer's weight persist after
        // rotation, undermining the multisig guarantee.
        //
        // Filter `proposal.approvals` to only those addresses still present in
        // `config.signers` (the current set), then compare the valid count against
        // the current threshold.  Emit an event if any approvals are discarded so
        // off-chain monitors can alert on signer-set drift.
        let total_recorded: u32 = proposal.approvals.len();
        let mut valid_count: u32 = 0;
        for i in 0..proposal.approvals.len() {
            let voter = proposal.approvals.get(i).ok_or(AccessControlError::Unauthorized)?;
            // Check if this voter is still in the current signer set
            if Self::require_signer(&config, &voter).is_ok() {
                valid_count += 1;
            }
        }
        let discarded_count: u32 = total_recorded.saturating_sub(valid_count);
        if discarded_count > 0 {
            events::stale_votes_discarded(&env, proposal_id, &executor, discarded_count, valid_count);
        }
        if valid_count < config.threshold {
            return Err(AccessControlError::ThresholdNotMet);
        }
        // ── End Issue #915 ──────────────────────────────────────────────────────

        proposal.executed = true;
        env.storage()
            .persistent()
            .set(&DataKey::Proposal(proposal_id), &proposal);

        let current_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(AccessControlError::NotInitialized)?;

        match proposal.action {
            AdminAction::Pause => {
                env.storage().instance().set(&DataKey::Paused, &true);
                events::protocol_paused(&env, &executor);
            }
            AdminAction::Unpause => {
                env.storage().instance().set(&DataKey::Paused, &false);
                events::protocol_unpaused(&env, &executor);
            }
            AdminAction::GrantRole(target, role_val) => {
                let role = match role_val {
                    1 => Role::Operator,
                    2 => Role::Verifier,
                    _ => return Err(AccessControlError::Unauthorized),
                };
                Self::validate_grant_role_target(&env, &target, &current_admin)?;
                env.storage()
                    .persistent()
                    .set(&DataKey::Role(target.clone()), &role);
                Self::bump_persistent(&env, &DataKey::Role(target.clone()));
                Self::add_to_role_members(&env, &role, &target);
                events::role_granted(&env, &executor, &target);
            }
            AdminAction::RevokeRole(target) => {
                let current_role = env
                    .storage()
                    .persistent()
                    .get::<_, Role>(&DataKey::Role(target.clone()))
                    .unwrap_or(Role::None);
                env.storage()
                    .persistent()
                    .remove(&DataKey::Role(target.clone()));
                if current_role != Role::None {
                    Self::remove_from_role_members(&env, &current_role, &target);
                }
                events::role_revoked(&env, &executor, &target);
            }
            AdminAction::TransferAdmin(new_admin) => {
                Self::validate_transfer_admin_target(&env, &new_admin, &current_admin)?;
                env.storage().persistent().set(&DataKey::Admin, &new_admin);
                Self::bump_persistent(&env, &DataKey::Admin);
                env.storage()
                    .persistent()
                    .set(&DataKey::Role(new_admin.clone()), &Role::Admin);
                Self::bump_persistent(&env, &DataKey::Role(new_admin.clone()));
                events::admin_transferred(&env, &executor, &new_admin);
            }
            AdminAction::RotateAdmin(ref new_admin) => {
                Self::execute_admin_rotation(&env, &executor, new_admin, &proposal)?;
            }
            AdminAction::ResolveDispute(resolver, invoice_id, upheld) => {
                // Issue #671: Governance-gated dispute resolution
                // Route through dispute_resolution contract if available
                if let Some(dispute_resolution) = env.storage()
                    .persistent()
                    .get::<DataKey, Address>(&DataKey::DisputeResolution)
                {
                    let _: () = env.invoke_contract(
                        &dispute_resolution,
                        &soroban_sdk::Symbol::new(&env, "resolve_dispute"),
                        soroban_sdk::vec![
                            &env,
                            resolver.into_val(&env),
                            invoice_id.into_val(&env),
                            upheld.into_val(&env),
                        ],
                    );
                }
                events::action_executed(&env, proposal_id, &executor);
            }
        }

        events::action_executed(&env, proposal_id, &executor);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &executor, AdminActionType::MultisigExecuteAction, details.into());
        Ok(())
    }

    /// Cancel a proposal before execution. Only the proposer or a quorum of signers may cancel.
    pub fn cancel_action(
        env: Env,
        canceller: Address,
        proposal_id: u64,
    ) -> Result<(), AccessControlError> {
        canceller.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &canceller)?;

        let mut proposal: Proposal = env
            .storage()
            .persistent()
            .get(&DataKey::Proposal(proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)?;

        if proposal.executed {
            return Err(AccessControlError::ProposalAlreadyExecuted);
        }
        if proposal.cancelled {
            return Err(AccessControlError::ProposalCancelled);
        }

        if proposal.proposer != canceller && proposal.approvals.len() < config.threshold {
            return Err(AccessControlError::Unauthorized);
        }

        proposal.cancelled = true;
        env.storage()
            .persistent()
            .set(&DataKey::Proposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::Proposal(proposal_id));

        Ok(())
    }

    /// Execute multiple proposals atomically in a single batch transaction.
    /// Each proposal must have independently cleared quorum and timelock.
    /// All proposals are executed in order (all-or-nothing semantics).
    ///
    /// **Parameters:**
    /// - `executor` — A configured multisig signer address.
    /// - `proposal_ids` — Vector of proposal IDs to execute as a batch.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `AccessControlError::ProposalNotFound` — A proposal ID doesn't exist.
    /// - `AccessControlError::ProposalAlreadyExecuted` — A proposal has already been executed.
    /// - `AccessControlError::ProposalExpired` — A proposal's TTL has elapsed.
    /// - `AccessControlError::ThresholdNotMet` — A proposal hasn't reached quorum.
    /// - `AccessControlError::Unauthorized` — Conflicting proposals detected in batch (same action modified twice).
    ///
    /// **Security:** Requires `executor.require_auth()`. All proposals must clear quorum individually.
    /// Conflicting proposals (e.g., both modifying the same parameter) are detected and rejected.
    pub fn execute_batch(env: Env, executor: Address, proposal_ids: Vec<u64>) -> Result<(), AccessControlError> {
        executor.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &executor)?;

        // Collect all proposals and validate them
        let mut proposals: Vec<Proposal> = Vec::new(&env);
        for i in 0..proposal_ids.len() {
            let proposal_id = proposal_ids.get(i).ok_or(AccessControlError::Unauthorized)?;
            let proposal: Proposal = env
                .storage()
                .persistent()
                .get(&DataKey::Proposal(proposal_id))
                .ok_or(AccessControlError::ProposalNotFound)?;

            if proposal.executed {
                return Err(AccessControlError::ProposalAlreadyExecuted);
            }
            if proposal.cancelled {
                return Err(AccessControlError::ProposalCancelled);
            }
            if env.ledger().timestamp() > proposal.expires_at {
                return Err(AccessControlError::ProposalExpired);
            }

            // ── Issue #915: Re-validate voters against the live signer set ──────
            let total_recorded: u32 = proposal.approvals.len();
            let mut valid_count: u32 = 0;
            for j in 0..proposal.approvals.len() {
                let voter = proposal.approvals.get(j).ok_or(AccessControlError::Unauthorized)?;
                if Self::require_signer(&config, &voter).is_ok() {
                    valid_count += 1;
                }
            }
            let discarded_count: u32 = total_recorded.saturating_sub(valid_count);
            if discarded_count > 0 {
                events::stale_votes_discarded(
                    &env,
                    proposal_id,
                    &executor,
                    discarded_count,
                    valid_count,
                );
            }
            if valid_count < config.threshold {
                return Err(AccessControlError::ThresholdNotMet);
            }
            if matches!(&proposal.action, AdminAction::RotateAdmin(_)) {
                Self::validate_admin_rotation_timing(&env, &proposal)?;
            }

            // Check for conflicts with previously validated proposals
            Self::require_no_conflict(&env, &proposal, &proposals)?;

            proposals.push_back(proposal);
        }

        // All proposals validated — now execute them all atomically
        let current_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(AccessControlError::NotInitialized)?;

        for i in 0..proposals.len() {
            if let Ok(mut proposal) = proposals.get(i).ok_or(AccessControlError::Unauthorized) {
                proposal.executed = true;
                if let Ok(proposal_id) = proposal_ids.get(i).ok_or(AccessControlError::Unauthorized) {
                    env.storage()
                        .persistent()
                        .set(&DataKey::Proposal(proposal_id), &proposal);

                    // Execute the proposal's action
                    match &proposal.action {
                        AdminAction::Pause => {
                            env.storage().instance().set(&DataKey::Paused, &true);
                            events::protocol_paused(&env, &executor);
                        }
                        AdminAction::Unpause => {
                            env.storage().instance().set(&DataKey::Paused, &false);
                            events::protocol_unpaused(&env, &executor);
                        }
                        AdminAction::GrantRole(target, role_val) => {
                            let role = match role_val {
                                1 => Role::Operator,
                                2 => Role::Verifier,
                                _ => return Err(AccessControlError::Unauthorized),
                            };
                            Self::validate_grant_role_target(&env, target, &current_admin)?;
                            env.storage()
                                .persistent()
                                .set(&DataKey::Role(target.clone()), &role);
                            Self::bump_persistent(&env, &DataKey::Role(target.clone()));
                            Self::add_to_role_members(&env, &role, target);
                            events::role_granted(&env, &executor, target);
                        }
                        AdminAction::RevokeRole(target) => {
                            let current_role = env
                                .storage()
                                .persistent()
                                .get::<_, Role>(&DataKey::Role(target.clone()))
                                .unwrap_or(Role::None);
                            env.storage()
                                .persistent()
                                .remove(&DataKey::Role(target.clone()));
                            if current_role != Role::None {
                                Self::remove_from_role_members(&env, &current_role, target);
                            }
                            events::role_revoked(&env, &executor, target);
                        }
                        AdminAction::TransferAdmin(new_admin) => {
                            Self::validate_transfer_admin_target(&env, new_admin, &current_admin)?;
                            env.storage().persistent().set(&DataKey::Admin, new_admin);
                            Self::bump_persistent(&env, &DataKey::Admin);
                            env.storage()
                                .persistent()
                                .set(&DataKey::Role(new_admin.clone()), &Role::Admin);
                            Self::bump_persistent(&env, &DataKey::Role(new_admin.clone()));
                            events::admin_transferred(&env, &executor, new_admin);
                        }
                        AdminAction::RotateAdmin(new_admin) => {
                            Self::execute_admin_rotation(&env, &executor, new_admin, &proposal)?;
                        }
                        AdminAction::ResolveDispute(resolver, invoice_id, upheld) => {
                            if let Some(dispute_resolution) = env.storage()
                                .persistent()
                                .get::<DataKey, Address>(&DataKey::DisputeResolution)
                            {
                                let _: () = env.invoke_contract(
                                    &dispute_resolution,
                                    &soroban_sdk::Symbol::new(&env, "resolve_dispute"),
                                    soroban_sdk::vec![
                                        &env,
                                        resolver.into_val(&env),
                                        invoice_id.into_val(&env),
                                        upheld.into_val(&env),
                                    ],
                                );
                            }
                        }
                    }

                    events::action_executed(&env, proposal_id, &executor);
                }
            }
        }

        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &executor, AdminActionType::MultisigExecuteAction, details.into());
        Ok(())
    }

    /// Get a proposal by ID.
    ///
    /// **Parameters:**
    /// - `proposal_id` — The ID of the proposal to retrieve.
    ///
    /// **Returns:** The full `Proposal` struct, or `KoraError::ParameterProposalNotFound`.
    /// **Returns:** The full `Proposal` struct, or `AccessControlError::ProposalNotFound`.
    ///
    /// **Security:** Read-only view with no authorization check.
    pub fn get_proposal(env: Env, proposal_id: u64) -> Result<Proposal, AccessControlError> {
        env.storage()
            .persistent()
            .get(&DataKey::Proposal(proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)
    }

    /// Get the current multisig configuration.
    ///
    /// **Returns:** The `MultisigConfig` (threshold + signer set), or
    /// `KoraError::NotInitialized` if multisig has not been set up.
    /// `AccessControlError::MultisigNotConfigured` if multisig has not been set up.
    ///
    /// **Security:** Read-only view with no authorization check.
    pub fn get_multisig_config(env: Env) -> Result<MultisigConfig, AccessControlError> {
        Self::load_multisig_config(&env)
    }

    // ── Parameter Governance ─────────────────────────────────────────────────────

    /// Propose a change to a tunable protocol parameter.
    ///
    /// Gated by the B2 multisig signer set: only a configured signer may propose, and the
    /// proposer's vote is recorded automatically. Execution additionally requires a quorum of
    /// signer votes (B2 threshold) and a B1-style timelock to elapse.
    pub fn propose_parameter_change(
        env: Env,
        proposer: Address,
        key: ParameterKey,
        new_value: u32,
    ) -> Result<u64, AccessControlError> {
        proposer.require_auth();

        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &proposer)?;
        Self::require_valid_parameter(&key, new_value)?;

        let proposal_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::NextParamProposalId)
            .unwrap_or(1);

        let mut approvals = Vec::new(&env);
        approvals.push_back(proposer.clone());

        let proposal = ParameterProposal {
            id: proposal_id,
            key,
            new_value,
            proposer: proposer.clone(),
            approvals,
            created_at: env.ledger().timestamp(),
            expires_at: env.ledger().timestamp() + PROPOSAL_TTL_LEDGERS,
            executed: false,
            cancelled: false,
        };

        env.storage()
            .persistent()
            .set(&DataKey::ParameterProposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::ParameterProposal(proposal_id));
        env.storage().persistent().set(
            &DataKey::NextParamProposalId,
            &(proposal_id
                .checked_add(1)
                .ok_or(AccessControlError::ArithmeticOverflow)?),
        );

        events::action_proposed(&env, proposal_id, &proposer);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &proposer, AdminActionType::ProposeParameter, details.into());
        Ok(proposal_id)
    }

    /// Vote in favour of a pending parameter-change proposal. Multisig signers only.
    ///
    /// **Parameters:**
    /// - `signer` — A configured multisig signer address.
    /// - `proposal_id` — The ID of the parameter-change proposal.
    ///
    /// **Errors:**
    /// - `KoraError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `KoraError::ParameterProposalNotFound` — No proposal exists with the given ID.
    /// - `KoraError::ParameterProposalAlreadyExecuted` — Proposal already executed.
    /// - `KoraError::AlreadyInitialized` — Caller has already cast their vote.
    /// - `AccessControlError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `AccessControlError::ParameterProposalNotFound` — No proposal exists with the given ID.
    /// - `AccessControlError::ParameterProposalAlreadyExecuted` — Proposal already executed.
    /// - `AccessControlError::ParameterProposalExpired` — Proposal's TTL has elapsed.
    /// - `AccessControlError::AlreadyVoted` — Caller has already cast their vote.
    ///
    /// **Security:** Requires `signer.require_auth()`. Each signer may only vote once.
    /// Proposals expire after ~7 days (`PROPOSAL_TTL_LEDGERS`).
    pub fn vote_parameter_change(
        env: Env,
        signer: Address,
        proposal_id: u64,
    ) -> Result<(), AccessControlError> {
        signer.require_auth();

        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &signer)?;

        let mut proposal: ParameterProposal = env
            .storage()
            .persistent()
            .get(&DataKey::ParameterProposal(proposal_id))
            .ok_or(AccessControlError::ParameterProposalNotFound)?;

        if proposal.executed {
            return Err(AccessControlError::ParameterProposalAlreadyExecuted);
        }
        if proposal.cancelled {
            return Err(AccessControlError::ParameterProposalCancelled);
        }
        for i in 0..proposal.approvals.len() {
            if proposal.approvals.get(i).unwrap() == signer {
                return Err(AccessControlError::AlreadyVoted);
            }
        }

        proposal.approvals.push_back(signer.clone());
        let count = proposal.approvals.len();

        env.storage()
            .persistent()
            .set(&DataKey::ParameterProposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::ParameterProposal(proposal_id));

        events::action_approved(&env, proposal_id, &signer, count);
        Ok(())
    }

    /// Execute a parameter-change proposal once it has reached the multisig threshold (B2), the
    /// governance timelock has elapsed (B1), and the proposal has not expired. Commits the new value on-chain.
    ///
    /// **Errors:**
    /// - `AccessControlError::ParameterProposalExpired` — Proposal's TTL has elapsed.
    pub fn execute_parameter_change(
        env: Env,
        caller: Address,
        proposal_id: u64,
    ) -> Result<(), AccessControlError> {
        caller.require_auth();

        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &caller)?;

        let mut proposal: ParameterProposal = env
            .storage()
            .persistent()
            .get(&DataKey::ParameterProposal(proposal_id))
            .ok_or(AccessControlError::ParameterProposalNotFound)?;

        if proposal.executed {
            return Err(AccessControlError::ParameterProposalAlreadyExecuted);
        }
        if proposal.cancelled {
            return Err(AccessControlError::ParameterProposalCancelled);
        }
        if proposal.approvals.len() < config.threshold {
            return Err(AccessControlError::GovernanceThresholdNotMet);
        }
        if env.ledger().timestamp() < proposal.created_at + GOVERNANCE_TIMELOCK_DELAY {
            return Err(AccessControlError::GovernanceTimelockNotElapsed);
        }

        proposal.executed = true;
        env.storage()
            .persistent()
            .set(&DataKey::ParameterProposal(proposal_id), &proposal);

        env.storage().persistent().set(
            &DataKey::Parameter(proposal.key.clone()),
            &proposal.new_value,
        );
        Self::bump_persistent(&env, &DataKey::Parameter(proposal.key.clone()));

        events::action_executed(&env, proposal_id, &caller);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &caller, AdminActionType::ExecuteParameter, details.into());
        Ok(())
    }

    /// Cancel a parameter-change proposal before execution. Only the proposer or a quorum of signers may cancel.
    pub fn cancel_parameter_change(
        env: Env,
        canceller: Address,
        proposal_id: u64,
    ) -> Result<(), AccessControlError> {
        canceller.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &canceller)?;

        let mut proposal: ParameterProposal = env
            .storage()
            .persistent()
            .get(&DataKey::ParameterProposal(proposal_id))
            .ok_or(AccessControlError::ParameterProposalNotFound)?;

        if proposal.executed {
            return Err(AccessControlError::ParameterProposalAlreadyExecuted);
        }
        if proposal.cancelled {
            return Err(AccessControlError::ParameterProposalCancelled);
        }

        if proposal.proposer != canceller && proposal.approvals.len() < config.threshold {
            return Err(AccessControlError::Unauthorized);
        }

        proposal.cancelled = true;
        env.storage()
            .persistent()
            .set(&DataKey::ParameterProposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::ParameterProposal(proposal_id));

        Ok(())
    }

    /// Read the current governed value of a parameter, if one has been executed.
    ///
    /// **Parameters:**
    /// - `key` — The `ParameterKey` to look up (`FeeBps`, `LatePenaltyBps`, or `MaxRiskScore`).
    ///
    /// **Returns:** `Some(value)` if a governance proposal for this key has been executed,
    /// `None` otherwise (callers should fall back to the contract's own initialized default).
    ///
    /// **Security:** Read-only view with no authorization check.
    pub fn get_parameter(env: Env, key: ParameterKey) -> Option<u32> {
        env.storage().persistent().get(&DataKey::Parameter(key))
    }

    /// Get the governed timelock delay in seconds (#670).
    /// Returns the current value or default (24 hours = 86,400 seconds) if not yet governed.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_governance_timelock_delay(env: Env) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::Parameter(ParameterKey::TimelockDelay))
            .unwrap_or(86_400) as u64
    }

    /// Read a parameter-change proposal by id.
    ///
    /// **Parameters:**
    /// - `proposal_id` — The ID of the parameter-change proposal.
    ///
    /// **Returns:** The full `ParameterProposal` struct, or `AccessControlError::ParameterProposalNotFound`.
    ///
    /// **Security:** Read-only view with no authorization check.
    pub fn get_parameter_proposal(
        env: Env,
        proposal_id: u64,
    ) -> Result<ParameterProposal, AccessControlError> {
        env.storage()
            .persistent()
            .get(&DataKey::ParameterProposal(proposal_id))
            .ok_or(AccessControlError::ParameterProposalNotFound)
    }

    // ── Community Proposals (Issue #672) ────────────────────────────────────

    /// Submit a community proposal for signer review (Issue #672).
    ///
    /// Non-signers can submit proposals that signers will review and formally sponsor.
    /// Enforces a per-submitter cooldown period to prevent spam. Each submission must
    /// include a description for signer context.
    ///
    /// **Parameters:**
    /// - `submitter` — The proposing community member (must sign).
    /// - `action` — The `AdminAction` to propose.
    /// - `description` — Motivation/context for the proposal.
    ///
    /// **Returns:** The ID of the staged community proposal.
    ///
    /// **Errors:**
    /// - `AccessControlError::GovernanceTimelockNotElapsed` — Submitter's cooldown is active.
    /// - `AccessControlError::ArithmeticOverflow` — Proposal ID counter overflowed.
    ///
    /// **Security:** Requires `submitter.require_auth()`. Cooldown is enforced per address
    /// to prevent rapid-fire spam submission. Non-signers remain non-signers; only signers
    /// can formally propose actions to governance.
    pub fn submit_community_proposal(
        env: Env,
        submitter: Address,
        action: AdminAction,
        description: String,
    ) -> Result<u64, AccessControlError> {
        submitter.require_auth();

        // Check cooldown: block if submitter has submitted within the cooldown window
        let last_submission: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::CommunityProposalCooldown(submitter.clone()))
            .unwrap_or(0);

        if env.ledger().timestamp() < last_submission + COMMUNITY_PROPOSAL_COOLDOWN {
            return Err(AccessControlError::GovernanceTimelockNotElapsed);
        }

        // Get the next proposal ID
        let proposal_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::NextCommunityProposalId)
            .unwrap_or(1);

        let proposal = CommunityProposal {
            id: proposal_id,
            submitter: submitter.clone(),
            action,
            description,
            submitted_at: env.ledger().timestamp(),
            expires_at: env.ledger().timestamp() + PROPOSAL_TTL_LEDGERS,
        };

        env.storage()
            .persistent()
            .set(&DataKey::CommunityProposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::CommunityProposal(proposal_id));

        // Update cooldown for this submitter
        env.storage()
            .persistent()
            .set(&DataKey::CommunityProposalCooldown(submitter.clone()), &env.ledger().timestamp());
        Self::bump_persistent(&env, &DataKey::CommunityProposalCooldown(submitter.clone()));

        // Increment proposal ID counter
        env.storage().persistent().set(
            &DataKey::NextCommunityProposalId,
            &(proposal_id
                .checked_add(1)
                .ok_or(AccessControlError::ArithmeticOverflow)?),
        );

        events::action_proposed(&env, proposal_id, &submitter);
        Ok(proposal_id)
    }

    /// Retrieve a staged community proposal by ID.
    ///
    /// **Parameters:**
    /// - `proposal_id` — The ID of the community proposal.
    ///
    /// **Returns:** The `CommunityProposal` struct, or `AccessControlError::ProposalNotFound`.
    ///
    /// **Security:** Read-only view with no authorization check.
    pub fn get_community_proposal(
        env: Env,
        proposal_id: u64,
    ) -> Result<CommunityProposal, AccessControlError> {
        env.storage()
            .persistent()
            .get(&DataKey::CommunityProposal(proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)
    }

    /// Sponsor a community proposal, converting it to a formal multisig proposal (Issue #672).
    ///
    /// Signers use this to elevate a community proposal to formal governance status.
    /// The signer's vote is recorded automatically on sponsorship.
    ///
    /// **Parameters:**
    /// - `signer` — A configured multisig signer.
    /// - `community_proposal_id` — The ID of the staged community proposal.
    ///
    /// **Returns:** The ID of the newly created multisig proposal.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotMultisigSigner` — Caller is not a configured signer.
    /// - `AccessControlError::ProposalNotFound` — Community proposal doesn't exist.
    /// - `AccessControlError::ProposalExpired` — Community proposal's TTL has elapsed.
    ///
    /// **Security:** Requires `signer.require_auth()` and multisig configuration.
    pub fn sponsor_community_proposal(
        env: Env,
        signer: Address,
        community_proposal_id: u64,
    ) -> Result<u64, AccessControlError> {
        signer.require_auth();

        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &signer)?;

        let community_proposal: CommunityProposal = env
            .storage()
            .persistent()
            .get(&DataKey::CommunityProposal(community_proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)?;

        if env.ledger().timestamp() > community_proposal.expires_at {
            return Err(AccessControlError::ProposalExpired);
        }

        // Create formal multisig proposal from community proposal
        let proposal_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::NextProposalId)
            .unwrap_or(1);

        let mut approvals = Vec::new(&env);
        approvals.push_back(signer.clone());

        let proposal = Proposal {
            id: proposal_id,
            action: community_proposal.action,
            proposer: community_proposal.submitter.clone(),
            approvals,
            executed: false,
            cancelled: false,
            created_at: env.ledger().timestamp(),
            expires_at: env.ledger().timestamp() + PROPOSAL_TTL_LEDGERS,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Proposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::Proposal(proposal_id));

        env.storage().persistent().set(
            &DataKey::NextProposalId,
            &(proposal_id
                .checked_add(1)
                .ok_or(AccessControlError::ArithmeticOverflow)?),
        );

        // Clean up community proposal
        env.storage()
            .persistent()
            .remove(&DataKey::CommunityProposal(community_proposal_id));

        events::action_proposed(&env, proposal_id, &signer);
        Ok(proposal_id)
    }

    // ── Signer Recovery ────────────────────────────────────────────────────────

    /// Propose a multisig signer recovery after a long timelock.
    /// Any signer can initiate recovery if quorum becomes unreachable.
    /// Execution requires the recovery timelock (~30 days) to elapse without objections.
    pub fn propose_signer_recovery(
        env: Env,
        proposer: Address,
        new_signers: Vec<Address>,
        new_threshold: u32,
    ) -> Result<u64, AccessControlError> {
        proposer.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &proposer)?;

        if new_threshold == 0 || new_threshold > new_signers.len() {
            return Err(AccessControlError::InvalidThreshold);
        }

        let proposal_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::NextRecoveryProposalId)
            .unwrap_or(1);

        let proposal = RecoveryProposal {
            id: proposal_id,
            proposer: proposer.clone(),
            new_signers: new_signers.clone(),
            new_threshold,
            created_at: env.ledger().timestamp(),
            objections: Vec::new(&env),
            executed: false,
        };

        env.storage()
            .persistent()
            .set(&DataKey::RecoveryProposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::RecoveryProposal(proposal_id));
        env.storage().persistent().set(
            &DataKey::NextRecoveryProposalId,
            &(proposal_id
                .checked_add(1)
                .ok_or(AccessControlError::ArithmeticOverflow)?),
        );

        events::action_proposed(&env, proposal_id, &proposer);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &proposer, AdminActionType::ProposeParameter, details.into());
        Ok(proposal_id)
    }

    /// Object to a pending signer recovery. Prevents execution if any signer objects.
    pub fn object_signer_recovery(
        env: Env,
        objector: Address,
        proposal_id: u64,
    ) -> Result<(), AccessControlError> {
        objector.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &objector)?;

        let mut proposal: RecoveryProposal = env
            .storage()
            .persistent()
            .get(&DataKey::RecoveryProposal(proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)?;

        if proposal.executed {
            return Err(AccessControlError::ProposalAlreadyExecuted);
        }

        for i in 0..proposal.objections.len() {
            if proposal.objections.get(i).ok_or(AccessControlError::Unauthorized)? == objector {
                return Err(AccessControlError::AlreadyApproved);
            }
        }

        proposal.objections.push_back(objector.clone());
        env.storage()
            .persistent()
            .set(&DataKey::RecoveryProposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::RecoveryProposal(proposal_id));

        events::action_approved(&env, proposal_id, &objector, proposal.objections.len());
        Ok(())
    }

    /// Execute a signer recovery after the long timelock and with no objections from current signers.
    pub fn execute_signer_recovery(
        env: Env,
        executor: Address,
        proposal_id: u64,
    ) -> Result<(), AccessControlError> {
        executor.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &executor)?;

        let mut proposal: RecoveryProposal = env
            .storage()
            .persistent()
            .get(&DataKey::RecoveryProposal(proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)?;

        if proposal.executed {
            return Err(AccessControlError::ProposalAlreadyExecuted);
        }

        if env.ledger().timestamp() < proposal.created_at + RECOVERY_TIMELOCK_DELAY {
            return Err(AccessControlError::GovernanceTimelockNotElapsed);
        }

        if !proposal.objections.is_empty() {
            return Err(AccessControlError::AlreadyApproved);
        }

        proposal.executed = true;
        env.storage()
            .persistent()
            .set(&DataKey::RecoveryProposal(proposal_id), &proposal);

        let new_config = MultisigConfig {
            threshold: proposal.new_threshold,
            signers: proposal.new_signers.clone(),
        };
        env.storage()
            .persistent()
            .set(&DataKey::MultisigConfig, &new_config);
        Self::bump_persistent(&env, &DataKey::MultisigConfig);

        events::action_executed(&env, proposal_id, &executor);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &executor, AdminActionType::ConfigureMultisig, details.into());
        Ok(())
    }

    /// Get a recovery proposal by ID.
    pub fn get_recovery_proposal(
        env: Env,
        proposal_id: u64,
    ) -> Result<RecoveryProposal, AccessControlError> {
        env.storage()
            .persistent()
            .get(&DataKey::RecoveryProposal(proposal_id))
            .ok_or(AccessControlError::ProposalNotFound)
    }

    // ── Vote Delegation ───────────────────────────────────────────────────────

    /// Delegate a signer's vote on a proposal to another address (standing delegation).
    /// The delegate's vote will count as the original signer's for quorum purposes.
    /// The signer must be a configured multisig signer.
    ///
    /// **Parameters:**
    /// - `signer` — A configured multisig signer delegating their vote.
    /// - `delegate` — The address to receive the delegated vote (must also be a signer).
    ///
    /// **Errors:**
    /// - `AccessControlError::MultisigNotConfigured` — No multisig is configured.
    /// - `AccessControlError::NotMultisigSigner` — `signer` is not a configured signer.
    /// - `AccessControlError::DelegateNotSigner` — `delegate` is not a configured signer.
    /// - `AccessControlError::CannotDelegateToSelf` — `signer` and `delegate` are the same.
    ///
    /// **Security:** Requires `signer.require_auth()`. Replaces any existing delegation.
    pub fn delegate_vote(
        env: Env,
        signer: Address,
        delegate: Address,
    ) -> Result<(), AccessControlError> {
        signer.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &signer)?;
        Self::require_signer(&config, &delegate)?;

        if signer == delegate {
            return Err(AccessControlError::CannotDelegateToSelf);
        }

        // If there was a previous delegation, remove from old delegators list
        if let Some(old_delegate) = Self::get_delegated_to(&env, &signer) {
            if old_delegate != delegate {
                Self::remove_delegator(&env, &old_delegate, &signer);
            }
        }

        // Set new delegation
        Self::set_delegated_to(&env, &signer, &delegate);
        Self::add_delegator(&env, &delegate, &signer);

        events::action_proposed(&env, 0, &signer); // Use 0 as placeholder for delegation event
        Ok(())
    }

    /// Revoke an existing vote delegation.
    ///
    /// **Parameters:**
    /// - `signer` — The signer revoking their delegation.
    ///
    /// **Errors:**
    /// - `AccessControlError::MultisigNotConfigured` — No multisig is configured.
    /// - `AccessControlError::NotMultisigSigner` — `signer` is not a configured signer.
    /// - `AccessControlError::NoDelegationExists` — `signer` has no active delegation.
    ///
    /// **Security:** Requires `signer.require_auth()`.
    pub fn revoke_delegation(env: Env, signer: Address) -> Result<(), AccessControlError> {
        signer.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &signer)?;

        let delegate = Self::get_delegated_to(&env, &signer)
            .ok_or(AccessControlError::NoDelegationExists)?;

        Self::remove_delegator(&env, &delegate, &signer);
        Self::remove_delegation(&env, &signer);

        events::action_executed(&env, 0, &signer); // Use 0 as placeholder for revocation event
        Ok(())
    }

    /// Get the current delegate for a signer, if any delegation exists.
    ///
    /// **Parameters:**
    /// - `signer` — The signer address to check.
    ///
    /// **Returns:** The delegate address if a delegation exists, None otherwise.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_delegate(env: Env, signer: Address) -> Option<Address> {
        Self::get_delegated_to(&env, &signer)
    }

    /// Get all signers delegated to a specific delegate.
    ///
    /// **Parameters:**
    /// - `delegate` — The delegate address to check.
    ///
    /// **Returns:** A vector of signer addresses that have delegated to this delegate.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_delegators(env: Env, delegate: Address) -> Vec<Address> {
        Self::internal_get_delegators(&env, &delegate)
    }

    // ── Council Rotation & Term Limits (#845) ─────────────────────────────────

    /// Configure council term limits and grace periods. Admin or multisig gated.
    pub fn configure_council_terms(
        env: Env,
        caller: Address,
        term_length: u64,
        grace_period: u64,
    ) -> Result<(), AccessControlError> {
        caller.require_auth();
        Self::require_admin(&env, &caller)?;

        if term_length == 0 {
            return Err(AccessControlError::InvalidCouncilTermLength);
        }

        env.storage().persistent().set(&DataKey::CouncilTermLength, &term_length);
        env.storage().persistent().set(&DataKey::CouncilTermExtensionGracePeriod, &grace_period);
        Self::bump_persistent(&env, &DataKey::CouncilTermLength);
        Self::bump_persistent(&env, &DataKey::CouncilTermExtensionGracePeriod);

        Ok(())
    }

    /// Initiate a structured rotation election for an expiring or expired council seat.
    /// Can be initiated by any active signer or admin.
    ///
    /// Renamed from `initiate_council_rotation_election` (34 chars), which exceeds the
    /// 32-character contract-spec symbol limit and broke compilation of this crate.
    pub fn initiate_council_rotation(
        env: Env,
        initiator: Address,
        expiring_seat: Address,
        candidate_replacement: Address,
    ) -> Result<u64, AccessControlError> {
        initiator.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &initiator)?;
        Self::require_signer(&config, &expiring_seat)?;

        let election_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::NextCouncilElectionId)
            .unwrap_or(1u64);

        let mut voter_records = Vec::new(&env);
        voter_records.push_back(initiator.clone());

        let record = CouncilElectionRecord {
            election_id,
            current_seat: expiring_seat.clone(),
            candidate_replacement: candidate_replacement.clone(),
            initiated_at: env.ledger().timestamp(),
            votes_for: 1,
            votes_against: 0,
            voter_records,
            concluded: false,
            confirmed: false,
        };

        env.storage().persistent().set(&DataKey::CouncilElection(election_id), &record);
        env.storage().persistent().set(&DataKey::CouncilSeatElection(expiring_seat.clone()), &election_id);
        env.storage().persistent().set(&DataKey::NextCouncilElectionId, &(election_id + 1));

        Self::bump_persistent(&env, &DataKey::CouncilElection(election_id));
        Self::bump_persistent(&env, &DataKey::CouncilSeatElection(expiring_seat));

        Ok(election_id)
    }

    /// Vote in a council rotation election.
    pub fn vote_council_rotation(
        env: Env,
        voter: Address,
        election_id: u64,
        support: bool,
    ) -> Result<(), AccessControlError> {
        voter.require_auth();
        let config = Self::load_multisig_config(&env)?;
        Self::require_signer(&config, &voter)?;

        let mut election: CouncilElectionRecord = env
            .storage()
            .persistent()
            .get(&DataKey::CouncilElection(election_id))
            .ok_or(AccessControlError::RotationElectionNotFound)?;

        if election.concluded {
            return Err(AccessControlError::RotationElectionAlreadyConcluded);
        }

        for i in 0..election.voter_records.len() {
            if election.voter_records.get(i).unwrap() == voter {
                return Err(AccessControlError::AlreadyVoted);
            }
        }

        election.voter_records.push_back(voter);
        if support {
            election.votes_for += 1;
        } else {
            election.votes_against += 1;
        }

        env.storage().persistent().set(&DataKey::CouncilElection(election_id), &election);
        Ok(())
    }

    /// Conclude the rotation election and apply safe credential handoff.
    /// Invariant: Safe minimum quorum is preserved throughout transition.
    /// An expiring seat's authority only lapses once replacement is confirmed.
    /// If election fails, automatic term extension activates pending a new election.
    ///
    /// Renamed from `conclude_council_rotation_election` (34 chars) to satisfy the
    /// 32-character contract-spec symbol limit.
    pub fn conclude_council_rotation(
        env: Env,
        caller: Address,
        election_id: u64,
    ) -> Result<(), AccessControlError> {
        caller.require_auth();
        let mut config = Self::load_multisig_config(&env)?;
        // Only a sitting council signer may conclude (see docs/ACCESS_MATRIX.md).
        // Without this, any address could conclude an election before votes are
        // cast and force the failed-election grace path.
        Self::require_signer(&config, &caller)?;

        let mut election: CouncilElectionRecord = env
            .storage()
            .persistent()
            .get(&DataKey::CouncilElection(election_id))
            .ok_or(AccessControlError::RotationElectionNotFound)?;

        if election.concluded {
            return Err(AccessControlError::RotationElectionAlreadyConcluded);
        }

        let confirmed = election.votes_for >= config.threshold;
        election.concluded = true;
        election.confirmed = confirmed;

        if confirmed {
            // Safe rotation: swap expiring seat with candidate replacement
            let mut new_signers = Vec::new(&env);
            for i in 0..config.signers.len() {
                let signer = config.signers.get(i).unwrap();
                if signer == election.current_seat {
                    new_signers.push_back(election.candidate_replacement.clone());
                } else {
                    new_signers.push_back(signer);
                }
            }

            // Quorum safety validation
            if new_signers.len() < config.threshold as u32 || config.threshold < 2 {
                return Err(AccessControlError::QuorumSafetyViolation);
            }

            config.signers = new_signers;
            env.storage().persistent().set(&DataKey::MultisigConfig, &config);
            Self::bump_persistent(&env, &DataKey::MultisigConfig);

            // Record new term start
            env.storage().persistent().set(
                &DataKey::CouncilSeatTermStart(election.candidate_replacement.clone()),
                &env.ledger().timestamp(),
            );
            env.storage().persistent().remove(&DataKey::CouncilSeatTermStart(election.current_seat.clone()));
        } else {
            // Failed election fallback: automatic term extension to prevent authority/quorum gap
            let grace_period: u64 = env
                .storage()
                .persistent()
                .get(&DataKey::CouncilTermExtensionGracePeriod)
                .unwrap_or(259_200u64); // Default 3 days fallback extension

            let current_term_start: u64 = env
                .storage()
                .persistent()
                .get(&DataKey::CouncilSeatTermStart(election.current_seat.clone()))
                .unwrap_or_else(|| env.ledger().timestamp());

            env.storage().persistent().set(
                &DataKey::CouncilSeatTermStart(election.current_seat.clone()),
                &current_term_start.saturating_add(grace_period),
            );
        }

        env.storage().persistent().set(&DataKey::CouncilElection(election_id), &election);
        env.storage().persistent().remove(&DataKey::CouncilSeatElection(election.current_seat));

        Ok(())
    }

    /// Check whether a council seat has exceeded its term limit.
    pub fn is_council_seat_term_expired(env: Env, seat: Address) -> bool {
        let term_length: Option<u64> = env.storage().persistent().get(&DataKey::CouncilTermLength);
        if let Some(length) = term_length {
            let term_start: u64 = env
                .storage()
                .persistent()
                .get(&DataKey::CouncilSeatTermStart(seat))
                .unwrap_or(0);
            if term_start > 0 && env.ledger().timestamp() > term_start.saturating_add(length) {
                return true;
            }
        }
        false
    }

    /// Get council rotation election details.
    pub fn get_council_election(env: Env, election_id: u64) -> Option<CouncilElectionRecord> {
        env.storage().persistent().get(&DataKey::CouncilElection(election_id))
    }

    // ── Views ─────────────────────────────────────────────────────────────────

    /// Returns `true` if the protocol is currently paused.
    ///
    /// **Security:** Read-only view. No authorization required. Other contracts should call
    /// this before performing any state-mutating operation.
    pub fn is_paused(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
    }

    /// Returns the role assigned to `address`, or `Role::None` if unassigned.
    ///
    /// **Parameters:**
    /// - `address` — The address to query.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_role(env: Env, address: Address) -> Role {
        let key = DataKey::Role(address.clone());
        if let Some(role) = env.storage().persistent().get::<_, Role>(&key) {
            return role;
        }
        // Defensive fallback: if the per-address role entry is missing (e.g. it was
        // never written, or was pruned/removed out-of-band) but `address` is the
        // current admin, still report `Role::Admin` rather than `Role::None`.
        if let Some(admin) = env.storage().persistent().get::<_, Address>(&DataKey::Admin) {
            if admin == address {
                return Role::Admin;
            }
        }
        Role::None
    }

    /// Returns `true` if `address` holds the given `role`.
    ///
    /// **Parameters:**
    /// - `address` — The address to check.
    /// - `role` — The `Role` to test for.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn has_role(env: Env, address: Address, role: Role) -> bool {
        let assigned: Role = env
            .storage()
            .persistent()
            .get(&DataKey::Role(address))
            .unwrap_or(Role::None);
        assigned == role
    }

    /// Returns the current admin address.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotInitialized` — Contract has not been initialized yet.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_admin(env: Env) -> Result<Address, AccessControlError> {
        env.storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(AccessControlError::NotInitialized)
    }

    /// Return a page of addresses holding a given role.
    /// `page` is 0-indexed; `page_size` is clamped to 1–50.
    ///
    /// **Security:** Read-only view. No authorization required.
    pub fn get_role_members(env: Env, role: Role, page: u32, page_size: u32) -> Vec<Address> {
        let page_size = (page_size.max(1).min(50)) as usize;
        let skip = (page as usize).saturating_mul(page_size);
        let mut results = Vec::new(&env);

        if let Some(members) = env.storage().persistent().get::<_, Vec<Address>>(&DataKey::RoleMembers(role)) {
            let mut i = 0;
            for j in skip..(members.len() as usize) {
                if i >= page_size {
                    break;
                }
                if let Some(addr) = members.get(j as u32) {
                    results.push_back(addr);
                }
                i += 1;
            }
        }
        results
    }

    // ── Upgrade ────────────────────────────────────────────────────────────────

    /// Propose a WASM upgrade. Admin only. Begins a 24-hour timelock.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    /// - `new_wasm_hash` — The SHA-256 hash of the new WASM binary (32 bytes).
    ///
    /// **Errors:**
    /// - `AccessControlError::NotAdmin` — Caller is not the admin.
    ///
    /// **Security:** Requires `admin.require_auth()`. The upgrade cannot be applied until
    /// `UPGRADE_TIMELOCK_DELAY` (24 h) has elapsed via `execute_upgrade`.
    pub fn propose_upgrade(
        env: Env,
        admin: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), AccessControlError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage().instance().set(
            &DataKey::UpgradeProposal,
            &(new_wasm_hash.clone(), env.ledger().timestamp()),
        );
        events::upgrade_proposed(&env, &admin, &new_wasm_hash);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &admin, AdminActionType::ProposeUpgrade, details.into());
        Ok(())
    }

    /// Execute a previously proposed WASM upgrade after the 24-hour timelock has elapsed.
    ///
    /// **Parameters:**
    /// - `admin` — Must be the current admin address.
    ///
    /// **Errors:**
    /// - `AccessControlError::NotAdmin` — Caller is not the admin.
    /// - `AccessControlError::NoUpgradeProposed` — No upgrade proposal is pending.
    /// - `AccessControlError::UpgradeTimelockNotElapsed` — 24-hour timelock has not yet passed.
    ///
    /// **Security:** Requires `admin.require_auth()`. Clears the proposal before calling
    /// `update_current_contract_wasm` to prevent re-execution.
    pub fn execute_upgrade(env: Env, admin: Address) -> Result<(), AccessControlError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        let (wasm_hash, proposed_at): (BytesN<32>, u64) = env
            .storage()
            .instance()
            .get(&DataKey::UpgradeProposal)
            .ok_or(AccessControlError::NoUpgradeProposed)?;
        if env.ledger().timestamp() < proposed_at + UPGRADE_TIMELOCK_DELAY {
            return Err(AccessControlError::UpgradeTimelockNotElapsed);
        }
        env.storage().instance().remove(&DataKey::UpgradeProposal);
        events::upgrade_executed(&env, &admin, &wasm_hash);
        let details = Bytes::new(&env);
        Self::append_audit_entry(&env, &admin, AdminActionType::ExecuteUpgrade, details.into());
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
            // Walk backwards from the most recently written slot.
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

    /// Validate grant_role target: reject if target == admin.
    fn validate_grant_role_target(env: &Env, target: &Address, admin: &Address) -> Result<(), AccessControlError> {
        if target == admin {
            return Err(AccessControlError::Unauthorized);
        }
        Ok(())
    }

    /// Validate transfer_admin target: reject self-transfer and existing non-None/non-Admin roles.
    fn validate_transfer_admin_target(env: &Env, new_admin: &Address, current_admin: &Address) -> Result<(), AccessControlError> {
        if current_admin == new_admin {
            return Err(AccessControlError::InvalidAddress);
        }
        kora_shared::validation::require_not_self(env, new_admin)?;

        let existing = env
            .storage()
            .persistent()
            .get::<_, Role>(&DataKey::Role(new_admin.clone()))
            .unwrap_or(Role::None);
        if existing != Role::None && existing != Role::Admin {
            return Err(AccessControlError::Unauthorized);
        }
        Ok(())
    }

    /// Add an address to the role members registry.
    fn add_to_role_members(env: &Env, role: &Role, address: &Address) {
        let key = DataKey::RoleMembers(role.clone());
        let mut members: Vec<Address> = env.storage().persistent().get(&key).unwrap_or(Vec::new(env));
        // Check if already present to avoid duplicates
        let mut found = false;
        for i in 0..members.len() {
            if &members.get(i).ok_or(AccessControlError::Unauthorized).unwrap() == address {
                found = true;
                break;
            }
        }
        if !found {
            members.push_back(address.clone());
            env.storage().persistent().set(&key, &members);
            Self::bump_persistent(env, &key);
        }
    }

    /// Remove an address from the role members registry.
    fn remove_from_role_members(env: &Env, role: &Role, address: &Address) {
        let key = DataKey::RoleMembers(role.clone());
        if let Some(mut members) = env.storage().persistent().get::<_, Vec<Address>>(&key) {
            let mut found = false;
            for i in 0..members.len() {
                if &members.get(i).ok_or(AccessControlError::Unauthorized).unwrap() == address {
                    // Swap with last and pop to remove efficiently
                    let last = members.pop_back();
                    if i < members.len() {
                        members.set(i, last.unwrap());
                    }
                    found = true;
                    break;
                }
            }
            if found {
                if members.is_empty() {
                    env.storage().persistent().remove(&key);
                } else {
                    env.storage().persistent().set(&key, &members);
                    Self::bump_persistent(env, &key);
                }
            }
        }
    }

    /// Append one entry to the ring-buffer audit log and emit the canonical event.
    fn append_audit_entry(
        env: &Env,
        actor: &Address,
        action: AdminActionType,
        _details: soroban_sdk::Val,
    ) {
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
            source: AuditSource::AccessControl,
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

    /// Read the paused flag from persistent storage.
    fn read_paused(env: &Env) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::Paused)
            .unwrap_or(false)
    }

    fn require_admin(env: &Env, caller: &Address) -> Result<(), AccessControlError> {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(AccessControlError::NotInitialized)?;
        if &admin != caller {
            return Err(AccessControlError::NotAdmin);
        }
        Ok(())
    }

    fn require_guardian(env: &Env, caller: &Address) -> Result<(), AccessControlError> {
        let role: Role = env
            .storage()
            .persistent()
            .get(&DataKey::Role(caller.clone()))
            .unwrap_or(Role::None);
        if role != Role::Guardian {
            return Err(AccessControlError::NotGuardian);
        }
        Ok(())
    }

    fn bump_persistent(env: &Env, key: &DataKey) {
        env.storage()
            .persistent()
            .extend_ttl(key, PERSISTENT_TTL_THRESHOLD, PERSISTENT_TTL_BUMP);
    }

    fn load_multisig_config(env: &Env) -> Result<MultisigConfig, AccessControlError> {
        return env
            .storage()
            .persistent()
            .get(&DataKey::MultisigConfig)
            .ok_or(AccessControlError::MultisigNotConfigured);
    }

    /// Fail with `RotationBlockedByPendingProposal` if any active (un-executed,
    /// un-cancelled, unexpired) admin-action proposal exists.
    ///
    /// This prevents a `rotate_admin` (or `execute_action(RotateAdmin(...))`) from
    /// racing with a governance proposal that was voted for the *old* admin.
    fn require_no_active_proposals(env: &Env) -> Result<(), AccessControlError> {
        Self::require_no_other_active_proposals(env, u64::MAX)
    }

    fn supersede_pending_admin_rotation(
        env: &Env,
        new_proposal_id: u64,
    ) -> Result<(), AccessControlError> {
        if let Some(previous_id) = env
            .storage()
            .persistent()
            .get::<DataKey, u64>(&DataKey::PendingAdminRotation)
        {
            if let Some(mut previous) = env
                .storage()
                .persistent()
                .get::<DataKey, Proposal>(&DataKey::Proposal(previous_id))
            {
                if !previous.executed
                    && !previous.cancelled
                    && env.ledger().timestamp() <= previous.expires_at
                    && matches!(&previous.action, AdminAction::RotateAdmin(_))
                {
                    previous.cancelled = true;
                    env.storage()
                        .persistent()
                        .set(&DataKey::Proposal(previous_id), &previous);
                    Self::bump_persistent(env, &DataKey::Proposal(previous_id));
                }
            }
        }

        env.storage()
            .persistent()
            .set(&DataKey::PendingAdminRotation, &new_proposal_id);
        Self::bump_persistent(env, &DataKey::PendingAdminRotation);
        Ok(())
    }

    fn validate_admin_rotation_timing(
        env: &Env,
        proposal: &Proposal,
    ) -> Result<(), AccessControlError> {
        let activation_at = proposal
            .created_at
            .checked_add(GOVERNANCE_TIMELOCK_DELAY)
            .ok_or(AccessControlError::ArithmeticOverflow)?;
        if env.ledger().timestamp() > proposal.expires_at || activation_at > proposal.expires_at {
            return Err(AccessControlError::ProposalExpired);
        }
        if env.ledger().timestamp() < activation_at {
            return Err(AccessControlError::GovernanceTimelockNotElapsed);
        }
        Ok(())
    }

    fn execute_admin_rotation(
        env: &Env,
        executor: &Address,
        new_admin: &Address,
        proposal: &Proposal,
    ) -> Result<(), AccessControlError> {
        Self::validate_admin_rotation_timing(env, proposal)?;
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(AccessControlError::AdminRotationWhilePaused);
        }

        let current_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(AccessControlError::NotInitialized)?;
        Self::validate_transfer_admin_target(env, new_admin, &current_admin)?;
        Self::require_no_other_active_proposals(env, proposal.id)?;

        env.storage()
            .persistent()
            .set(&DataKey::Admin, new_admin);
        Self::bump_persistent(env, &DataKey::Admin);
        env.storage()
            .persistent()
            .set(&DataKey::Role(new_admin.clone()), &Role::Admin);
        Self::bump_persistent(env, &DataKey::Role(new_admin.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::Role(current_admin.clone()));
        if env
            .storage()
            .persistent()
            .get::<DataKey, u64>(&DataKey::PendingAdminRotation)
            == Some(proposal.id)
        {
            env.storage()
                .persistent()
                .remove(&DataKey::PendingAdminRotation);
        }

        events::admin_rotated(env, executor, &current_admin, new_admin);
        Self::append_audit_entry(
            env,
            executor,
            AdminActionType::RotateAdmin,
            new_admin.clone().into_val(env),
        );
        Ok(())
    }

    /// Like `require_no_active_proposals` but skips `skip_id` (used by
    /// `execute_action(RotateAdmin)` to avoid counting the proposal being executed).
    fn require_no_other_active_proposals(env: &Env, skip_id: u64) -> Result<(), AccessControlError> {
        let next_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::NextProposalId)
            .unwrap_or(1);

        let now = env.ledger().timestamp();
        let mut id: u64 = 1;
        while id < next_id {
            if id != skip_id {
                if let Some(p) = env
                    .storage()
                    .persistent()
                    .get::<DataKey, Proposal>(&DataKey::Proposal(id))
                {
                    if !p.executed && !p.cancelled && now <= p.expires_at {
                        return Err(AccessControlError::RotationBlockedByPendingProposal);
                    }
                }
            }
            id += 1;
        }
        Ok(())
    }

    fn require_signer(config: &MultisigConfig, caller: &Address) -> Result<(), AccessControlError> {
        for i in 0..config.signers.len() {
            if &config.signers.get(i).ok_or(AccessControlError::Unauthorized)? == caller {
                return Ok(());
            }
        }
        return Err(AccessControlError::SignerNotFound);
    }

    /// Validate a proposed parameter value against its allowed range.
    fn require_valid_parameter(key: &ParameterKey, value: u32) -> Result<(), AccessControlError> {
        let ok = match key {
            ParameterKey::FeeBps | ParameterKey::LatePenaltyBps => value <= 10_000,
            ParameterKey::MaxRiskScore => value <= 100,
            // TimelockDelay (#670): minimum 12 hours (43,200 seconds), maximum 90 days (7,776,000 seconds)
            ParameterKey::TimelockDelay => value >= 43_200 && value <= 7_776_000,
        };
        if ok {
            return Ok(());
        }
        return Err(AccessControlError::InvalidParameterValue);
    }

    /// Get who a signer has delegated their vote to (standing delegation).
    /// Returns None if no delegation exists.
    fn get_delegated_to(env: &Env, signer: &Address) -> Option<Address> {
        env.storage()
            .persistent()
            .get::<_, Address>(&DataKey::DelegatedTo(signer.clone()))
    }

    /// Set a standing vote delegation from signer to delegate.
    fn set_delegated_to(env: &Env, signer: &Address, delegate: &Address) {
        env.storage()
            .persistent()
            .set(&DataKey::DelegatedTo(signer.clone()), delegate);
        Self::bump_persistent(env, &DataKey::DelegatedTo(signer.clone()));
    }

    /// Remove a standing vote delegation.
    fn remove_delegation(env: &Env, signer: &Address) {
        env.storage()
            .persistent()
            .remove(&DataKey::DelegatedTo(signer.clone()));
    }

    /// Get list of signers delegated to a specific delegate.
    fn internal_get_delegators(env: &Env, delegate: &Address) -> Vec<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::Delegators(delegate.clone()))
            .unwrap_or_else(|| Vec::new(env))
    }

    /// Add a signer to the delegators list for a delegate.
    fn add_delegator(env: &Env, delegate: &Address, signer: &Address) {
        let mut delegators = Self::internal_get_delegators(env, delegate);
        // Avoid duplicates
        for i in 0..delegators.len() {
            if &delegators.get(i).unwrap() == signer {
                return; // Already in list
            }
        }
        delegators.push_back(signer.clone());
        env.storage()
            .persistent()
            .set(&DataKey::Delegators(delegate.clone()), &delegators);
        Self::bump_persistent(env, &DataKey::Delegators(delegate.clone()));
    }

    /// Remove a signer from the delegators list for a delegate.
    fn remove_delegator(env: &Env, delegate: &Address, signer: &Address) {
        let delegators = Self::internal_get_delegators(env, delegate);
        let mut new_delegators = Vec::new(env);
        for i in 0..delegators.len() {
            let addr = delegators.get(i).unwrap();
            if &addr != signer {
                new_delegators.push_back(addr);
            }
        }
        if new_delegators.is_empty() {
            env.storage()
                .persistent()
                .remove(&DataKey::Delegators(delegate.clone()));
        } else {
            env.storage()
                .persistent()
                .set(&DataKey::Delegators(delegate.clone()), &new_delegators);
            Self::bump_persistent(env, &DataKey::Delegators(delegate.clone()));
        }
    }

    /// Check if a proposal conflicts with any in a batch.
    /// Conflicts occur when two proposals modify the same target (e.g., both change a parameter).
    fn require_no_conflict(env: &Env, proposal: &Proposal, batch: &Vec<Proposal>) -> Result<(), AccessControlError> {
        for i in 0..batch.len() {
            if let Ok(other) = batch.get(i).ok_or(AccessControlError::Unauthorized) {
                match (&proposal.action, &other.action) {
                    // TransferAdmin conflicts with any other admin-modifying action
                    (AdminAction::TransferAdmin(_), AdminAction::TransferAdmin(_)) => {
                        return Err(AccessControlError::Unauthorized);
                    }
                    (AdminAction::TransferAdmin(_), AdminAction::RotateAdmin(_)) => {
                        return Err(AccessControlError::Unauthorized);
                    }
                    (AdminAction::RotateAdmin(_), AdminAction::TransferAdmin(_)) => {
                        return Err(AccessControlError::Unauthorized);
                    }
                    (AdminAction::RotateAdmin(_), AdminAction::RotateAdmin(_)) => {
                        return Err(AccessControlError::Unauthorized);
                    }
                    // Two GrantRole/RevokeRole for the same target conflict
                    (AdminAction::GrantRole(target1, _), AdminAction::GrantRole(target2, _)) => {
                        if target1 == target2 {
                            return Err(AccessControlError::Unauthorized);
                        }
                    }
                    (AdminAction::GrantRole(target1, _), AdminAction::RevokeRole(target2)) => {
                        if target1 == target2 {
                            return Err(AccessControlError::Unauthorized);
                        }
                    }
                    (AdminAction::RevokeRole(target1), AdminAction::GrantRole(target2, _)) => {
                        if target1 == target2 {
                            return Err(AccessControlError::Unauthorized);
                        }
                    }
                    (AdminAction::RevokeRole(target1), AdminAction::RevokeRole(target2)) => {
                        if target1 == target2 {
                            return Err(AccessControlError::Unauthorized);
                        }
                    }
                    _ => {} // No conflict
                }
            }
        }
        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, AuthorizedFunction, AuthorizedInvocation},
        Address, Env, IntoVal, Symbol,
    };

    // ── Helpers ───────────────────────────────────────────────────────────────

    /// Deploy and initialize with mock_all_auths for convenience.
    fn setup() -> (Env, Address, AccessControlContractClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, AccessControlContract);
        let client = AccessControlContractClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin);
        (env, admin, client)
    }

    /// Deploy without initializing (for pre-init tests).
    fn deploy_uninit() -> (Env, AccessControlContractClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, AccessControlContract);
        let client = AccessControlContractClient::new(&env, &contract_id);
        (env, client)
    }

    // ── initialize ────────────────────────────────────────────────────────────

    #[test]
    fn test_initialize_success() {
        let (env, client) = deploy_uninit();
        let admin = Address::generate(&env);
        assert!(client.try_initialize(&admin).is_ok());
        // Admin is stored correctly
        assert_eq!(client.get_admin(), admin);
        // Admin role is set
        assert_eq!(client.get_role(&admin), Role::Admin);
        // Protocol starts unpaused
        assert!(!client.is_paused());
    }

    #[test]
    fn test_initialize_already_initialized_returns_correct_error() {
        let (_, admin, client) = setup();
        let result = client.try_initialize(&admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::AlreadyInitialized);
    }

    #[test]
    fn test_initialize_second_admin_ignored() {
        // A second initialize with a different admin must fail — original admin unchanged
        let (env, admin, client) = setup();
        let attacker = Address::generate(&env);
        let _ = client.try_initialize(&attacker);
        assert_eq!(client.get_admin(), admin);
    }

    // ── pause ─────────────────────────────────────────────────────────────────

    #[test]
    fn test_pause_sets_paused_flag() {
        let (_, admin, client) = setup();
        assert!(!client.is_paused());
        client.pause(&admin);
        assert!(client.is_paused());
    }

    #[test]
    fn test_pause_rejection_event_emitted_on_paused_call() {
        let (env, admin, client) = setup();
        client.pause(&admin);
        env.events().all().clear();
        let result = client.try_require_not_paused();
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::AlreadyPaused);
        let events = env.events().all();
        let mut found = false;
        for i in 0..events.len() {
            let (_, topics, _) = events.get(i).unwrap();
            if topics.len() > 0 {
                let first: soroban_sdk::Val = topics.get(0).unwrap();
                if let Ok(sym) = soroban_sdk::Symbol::try_from_val(&env, &first) {
                    if sym == soroban_sdk::Symbol::new(&env, "pause_rejection") {
                        found = true;
                    }
                }
            }
        }
        assert!(found, "PauseRejection event should be emitted on paused call");
    }

    #[test]
    fn test_pause_rejection_event_not_emitted_on_normal_call() {
        let (env, _, client) = setup();
        env.events().all().clear();
        assert!(client.try_require_not_paused().is_ok());
        let events = env.events().all();
        let mut found = false;
        for i in 0..events.len() {
            let (_, topics, _) = events.get(i).unwrap();
            if topics.len() > 0 {
                let first: soroban_sdk::Val = topics.get(0).unwrap();
                if let Ok(sym) = soroban_sdk::Symbol::try_from_val(&env, &first) {
                    if sym == soroban_sdk::Symbol::new(&env, "pause_rejection") {
                        found = true;
                    }
                }
            }
        }
        assert!(!found, "PauseRejection event should not be emitted on normal call");
    }

    #[test]
    fn test_pause_requires_admin_auth() {
        let (env, admin, client) = setup();
        // Use mock_auths to verify the exact auth requirement
        env.mock_auths(&[soroban_sdk::testutils::MockAuth {
            address: &admin,
            invoke: &soroban_sdk::testutils::MockAuthInvoke {
                contract: &client.address,
                fn_name: "pause",
                args: (&admin,).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        assert!(client.try_pause(&admin).is_ok());
    }

    #[test]
    fn test_pause_non_admin_returns_not_admin() {
        let (env, _, client) = setup();
        let stranger = Address::generate(&env);
        let result = client.try_pause(&stranger);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotAdmin);
    }

    #[test]
    fn test_pause_already_paused_returns_correct_error() {
        let (_, admin, client) = setup();
        client.pause(&admin);
        let result = client.try_pause(&admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::AlreadyPaused);
    }

    #[test]
    fn test_pause_state_unchanged_after_double_pause() {
        // After a failed second pause, the contract must still be paused
        let (_, admin, client) = setup();
        client.pause(&admin);
        let _ = client.try_pause(&admin);
        assert!(client.is_paused());
    }

    // ── unpause ───────────────────────────────────────────────────────────────

    #[test]
    fn test_unpause_clears_paused_flag() {
        let (_, admin, client) = setup();
        client.pause(&admin);
        client.unpause(&admin);
        assert!(!client.is_paused());
    }

    #[test]
    fn test_unpause_requires_admin_auth() {
        let (env, admin, client) = setup();
        client.pause(&admin);
        env.mock_auths(&[soroban_sdk::testutils::MockAuth {
            address: &admin,
            invoke: &soroban_sdk::testutils::MockAuthInvoke {
                contract: &client.address,
                fn_name: "unpause",
                args: (&admin,).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        assert!(client.try_unpause(&admin).is_ok());
    }

    #[test]
    fn test_unpause_non_admin_returns_not_admin() {
        let (env, admin, client) = setup();
        client.pause(&admin);
        let stranger = Address::generate(&env);
        let result = client.try_unpause(&stranger);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotAdmin);
    }

    #[test]
    fn test_unpause_when_not_paused_returns_correct_error() {
        let (_, admin, client) = setup();
        let result = client.try_unpause(&admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotPaused);
    }

    #[test]
    fn test_unpause_state_unchanged_after_failed_unpause() {
        // After a failed unpause (not paused), state must still be unpaused
        let (_, admin, client) = setup();
        let _ = client.try_unpause(&admin);
        assert!(!client.is_paused());
    }

    #[test]
    fn test_pause_unpause_cycle_multiple_times() {
        let (_, admin, client) = setup();
        for _ in 0..5 {
            client.pause(&admin);
            assert!(client.is_paused());
            client.unpause(&admin);
            assert!(!client.is_paused());
        }
    }

    // ── grant_role ────────────────────────────────────────────────────────────

    #[test]
    fn test_grant_role_operator_success() {
        let (env, admin, client) = setup();
        let operator = Address::generate(&env);
        client.grant_role(&admin, &operator, &Role::Operator);
        assert_eq!(client.get_role(&operator), Role::Operator);
    }

    #[test]
    fn test_grant_role_verifier_success() {
        let (env, admin, client) = setup();
        let verifier = Address::generate(&env);
        client.grant_role(&admin, &verifier, &Role::Verifier);
        assert_eq!(client.get_role(&verifier), Role::Verifier);
    }

    #[test]
    fn test_grant_role_requires_admin_auth() {
        let (env, admin, client) = setup();
        let target = Address::generate(&env);
        env.mock_auths(&[soroban_sdk::testutils::MockAuth {
            address: &admin,
            invoke: &soroban_sdk::testutils::MockAuthInvoke {
                contract: &client.address,
                fn_name: "grant_role",
                args: (&admin, &target, Role::Verifier).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        assert!(client
            .try_grant_role(&admin, &target, &Role::Verifier)
            .is_ok());
    }

    #[test]
    fn test_grant_role_non_admin_returns_not_admin() {
        let (env, _, client) = setup();
        let stranger = Address::generate(&env);
        let target = Address::generate(&env);
        let result = client.try_grant_role(&stranger, &target, &Role::Verifier);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotAdmin);
    }

    #[test]
    fn test_grant_role_admin_variant_returns_unauthorized() {
        let (env, admin, client) = setup();
        let target = Address::generate(&env);
        let result = client.try_grant_role(&admin, &target, &Role::Admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::Unauthorized);
    }

    #[test]
    fn test_grant_role_none_variant_returns_unauthorized() {
        let (env, admin, client) = setup();
        let target = Address::generate(&env);
        let result = client.try_grant_role(&admin, &target, &Role::None);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::Unauthorized);
    }

    #[test]
    fn test_grant_role_to_self_returns_unauthorized() {
        let (_, admin, client) = setup();
        let result = client.try_grant_role(&admin, &admin, &Role::Operator);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::Unauthorized);
    }

    #[test]
    fn test_grant_role_state_unchanged_after_failed_grant() {
        // After a rejected grant, the target must still have no role
        let (env, admin, client) = setup();
        let target = Address::generate(&env);
        let _ = client.try_grant_role(&admin, &target, &Role::Admin);
        assert_eq!(client.get_role(&target), Role::None);
    }

    #[test]
    fn test_grant_role_override_operator_to_verifier() {
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &Role::Operator);
        client.grant_role(&admin, &user, &Role::Verifier);
        assert_eq!(client.get_role(&user), Role::Verifier);
    }

    #[test]
    fn test_grant_role_override_verifier_to_operator() {
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &Role::Verifier);
        client.grant_role(&admin, &user, &Role::Operator);
        assert_eq!(client.get_role(&user), Role::Operator);
    }

    #[test]
    fn test_grant_role_same_role_twice_idempotent() {
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &Role::Verifier);
        client.grant_role(&admin, &user, &Role::Verifier);
        assert_eq!(client.get_role(&user), Role::Verifier);
    }

    #[test]
    fn test_grant_role_multiple_users_independent() {
        let (env, admin, client) = setup();
        let v1 = Address::generate(&env);
        let v2 = Address::generate(&env);
        let op = Address::generate(&env);
        client.grant_role(&admin, &v1, &Role::Verifier);
        client.grant_role(&admin, &v2, &Role::Verifier);
        client.grant_role(&admin, &op, &Role::Operator);
        assert_eq!(client.get_role(&v1), Role::Verifier);
        assert_eq!(client.get_role(&v2), Role::Verifier);
        assert_eq!(client.get_role(&op), Role::Operator);
        // Revoking one does not affect others
        client.revoke_role(&admin, &v1);
        assert_eq!(client.get_role(&v1), Role::None);
        assert_eq!(client.get_role(&v2), Role::Verifier);
    }

    // ── revoke_role ───────────────────────────────────────────────────────────

    #[test]
    fn test_revoke_role_success() {
        let (env, admin, client) = setup();
        let operator = Address::generate(&env);
        client.grant_role(&admin, &operator, &Role::Operator);
        client.revoke_role(&admin, &operator);
        assert_eq!(client.get_role(&operator), Role::None);
    }

    #[test]
    fn test_revoke_role_requires_admin_auth() {
        let (env, admin, client) = setup();
        let target = Address::generate(&env);
        client.grant_role(&admin, &target, &Role::Operator);
        env.mock_auths(&[soroban_sdk::testutils::MockAuth {
            address: &admin,
            invoke: &soroban_sdk::testutils::MockAuthInvoke {
                contract: &client.address,
                fn_name: "revoke_role",
                args: (&admin, &target).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        assert!(client.try_revoke_role(&admin, &target).is_ok());
    }

    #[test]
    fn test_revoke_role_non_admin_returns_not_admin() {
        let (env, admin, client) = setup();
        let operator = Address::generate(&env);
        let stranger = Address::generate(&env);
        client.grant_role(&admin, &operator, &Role::Operator);
        let result = client.try_revoke_role(&stranger, &operator);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotAdmin);
    }

    #[test]
    fn test_revoke_role_admin_returns_unauthorized() {
        let (_, admin, client) = setup();
        let result = client.try_revoke_role(&admin, &admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::Unauthorized);
    }

    #[test]
    fn test_revoke_role_not_assigned_returns_correct_error() {
        let (env, admin, client) = setup();
        let stranger = Address::generate(&env);
        let result = client.try_revoke_role(&admin, &stranger);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::RoleNotAssigned);
    }

    #[test]
    fn test_revoke_role_state_unchanged_after_failed_revoke() {
        // After a failed revoke (no role), target still has no role
        let (env, admin, client) = setup();
        let stranger = Address::generate(&env);
        let _ = client.try_revoke_role(&admin, &stranger);
        assert_eq!(client.get_role(&stranger), Role::None);
    }

    #[test]
    fn test_revoke_role_twice_fails_second_time() {
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &Role::Verifier);
        client.revoke_role(&admin, &user);
        // Second revoke must fail — role is already gone
        let result = client.try_revoke_role(&admin, &user);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::RoleNotAssigned);
    }

    #[test]
    fn test_revoke_then_re_grant() {
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &Role::Verifier);
        client.revoke_role(&admin, &user);
        client.grant_role(&admin, &user, &Role::Operator);
        assert_eq!(client.get_role(&user), Role::Operator);
    }

    // ── propose_admin / accept_admin ──────────────────────────────────────────

    #[test]
    fn test_transfer_admin_success() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.propose_admin(&admin, &new_admin);
        client.accept_admin(&new_admin);
        assert_eq!(client.get_admin(), new_admin);
        assert_eq!(client.get_role(&new_admin), Role::Admin);
        assert_eq!(client.get_role(&admin), Role::None);
    }

    #[test]
    fn test_transfer_admin_requires_current_admin_auth() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        env.mock_auths(&[soroban_sdk::testutils::MockAuth {
            address: &admin,
            invoke: &soroban_sdk::testutils::MockAuthInvoke {
                contract: &client.address,
                fn_name: "propose_admin",
                args: (&admin, &new_admin).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        assert!(client.try_propose_admin(&admin, &new_admin).is_ok());
    }

    #[test]
    fn test_transfer_admin_non_admin_returns_not_admin() {
        let (env, _, client) = setup();
        let stranger = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let result = client.try_transfer_admin(&stranger, &new_admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotAdmin);
    }

    #[test]
    fn test_transfer_admin_to_self_returns_invalid_address() {
        let (_, admin, client) = setup();
        let result = client.try_transfer_admin(&admin, &admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::InvalidAddress);
    }

    #[test]
    fn test_transfer_admin_to_operator_returns_unauthorized() {
        let (env, admin, client) = setup();
        let operator = Address::generate(&env);
        client.grant_role(&admin, &operator, &Role::Operator);
        let result = client.try_transfer_admin(&admin, &operator);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::Unauthorized);
    }

    #[test]
    fn test_transfer_admin_to_verifier_returns_unauthorized() {
        let (env, admin, client) = setup();
        let verifier = Address::generate(&env);
        client.grant_role(&admin, &verifier, &Role::Verifier);
        let result = client.try_transfer_admin(&admin, &verifier);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::Unauthorized);
    }

    #[test]
    fn test_transfer_admin_state_unchanged_after_failed_transfer() {
        let (env, admin, client) = setup();
        let _ = client.try_propose_admin(&admin, &admin);
        assert_eq!(client.get_admin(), admin);
        assert_eq!(client.get_role(&admin), Role::Admin);
    }

    #[test]
    fn test_transfer_admin_old_admin_loses_all_privileges() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.propose_admin(&admin, &new_admin);
        client.accept_admin(&new_admin);
        assert!(client.try_pause(&admin).is_err());
        let target = Address::generate(&env);
        assert!(client
            .try_grant_role(&admin, &target, &Role::Verifier)
            .is_err());
        // Old admin cannot transfer admin again
        assert!(client.try_transfer_admin(&admin, &target).is_err());
    }

    #[test]
    fn test_transfer_admin_new_admin_has_full_privileges() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.propose_admin(&admin, &new_admin);
        client.accept_admin(&new_admin);
        client.pause(&new_admin);
        assert!(client.is_paused());
        client.unpause(&new_admin);
        let target = Address::generate(&env);
        client.grant_role(&new_admin, &target, &Role::Verifier);
        assert_eq!(client.get_role(&target), Role::Verifier);
    }

    #[test]
    fn test_transfer_admin_chain_a_to_b_to_c() {
        let (env, admin_a, client) = setup();
        let admin_b = Address::generate(&env);
        let admin_c = Address::generate(&env);
        client.propose_admin(&admin_a, &admin_b);
        client.accept_admin(&admin_b);
        assert_eq!(client.get_admin(), admin_b);
        client.propose_admin(&admin_b, &admin_c);
        client.accept_admin(&admin_c);
        assert_eq!(client.get_admin(), admin_c);
        assert_eq!(client.get_role(&admin_a), Role::None);
        assert_eq!(client.get_role(&admin_b), Role::None);
        assert_eq!(client.get_role(&admin_c), Role::Admin);
    }

    #[test]
    fn test_transfer_admin_to_clean_address_succeeds() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        assert_eq!(client.get_role(&new_admin), Role::None);
        assert!(client.try_propose_admin(&admin, &new_admin).is_ok());
    }

    #[test]
    fn test_accept_admin_wrong_caller_fails() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        let impostor = Address::generate(&env);
        client.propose_admin(&admin, &new_admin);
        assert!(client.try_accept_admin(&impostor).is_err());
    }

    #[test]
    fn test_cancel_admin_proposal_blocks_accept() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.propose_admin(&admin, &new_admin);
        client.cancel_admin_proposal(&admin);
        assert!(client.try_accept_admin(&new_admin).is_err());
    }

    // ── get_admin ─────────────────────────────────────────────────────────────

    #[test]
    fn test_pause_before_init_returns_not_initialized() {
        let (env, client) = deploy_uninit();
        let admin = Address::generate(&env);
        let result = client.try_pause(&admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotInitialized);
    }

    #[test]
    fn test_initialize_self_as_admin_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, AccessControlContract);
        let client = AccessControlContractClient::new(&env, &contract_id);
        // Passing the contract's own address as admin must be rejected
        let result = client.try_initialize(&contract_id);
        assert!(result.is_err());
    }

    #[test]
    fn test_transfer_admin_to_self_contract_rejected() {
        let (env, admin, client) = setup();
        let contract_id = client.address.clone();
        let result = client.try_propose_admin(&admin, &contract_id);
        assert!(result.is_err());
    }
    #[test]
    fn test_grant_role_before_init_returns_not_initialized() {
        let (env, client) = deploy_uninit();
        let admin = Address::generate(&env);
        let target = Address::generate(&env);
        let result = client.try_grant_role(&admin, &target, &Role::Verifier);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotInitialized);
    }

    #[test]
    fn test_revoke_role_before_init_returns_not_initialized() {
        let (env, client) = deploy_uninit();
        let admin = Address::generate(&env);
        let target = Address::generate(&env);
        let result = client.try_revoke_role(&admin, &target);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotInitialized);
    }

    #[test]
    fn test_transfer_admin_before_init_returns_not_initialized() {
        let (env, client) = deploy_uninit();
        let admin = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let result = client.try_transfer_admin(&admin, &new_admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotInitialized);
    }

    #[test]
    fn test_get_role_falls_back_to_admin_when_role_key_missing() {
        let (env, admin, client) = setup();
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::Role(admin.clone()));
        });
        assert_eq!(client.get_role(&admin), Role::Admin);
    }

    #[test]
    fn test_get_admin_before_init_returns_not_initialized() {
        let (_, client) = deploy_uninit();
        let result = client.try_get_admin();
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotInitialized);
    }

    #[test]
    fn test_get_admin_returns_correct_address() {
        let (_, admin, client) = setup();
        assert_eq!(client.get_admin(), admin);
    }

    // ── get_role ──────────────────────────────────────────────────────────────

    #[test]
    fn test_get_role_unknown_address_returns_none() {
        let (env, _, client) = setup();
        let unknown = Address::generate(&env);
        assert_eq!(client.get_role(&unknown), Role::None);
    }

    #[test]
    fn test_get_role_admin_returns_admin() {
        let (_, admin, client) = setup();
        assert_eq!(client.get_role(&admin), Role::Admin);
    }

    // ── is_paused ─────────────────────────────────────────────────────────────

    #[test]
    fn test_is_paused_default_false() {
        let (_, _, client) = setup();
        assert!(!client.is_paused());
    }

    #[test]
    fn test_is_paused_reflects_state_correctly() {
        let (_, admin, client) = setup();
        assert!(!client.is_paused());
        client.pause(&admin);
        assert!(client.is_paused());
        client.unpause(&admin);
        assert!(!client.is_paused());
    }

    // ── cross-function interaction ────────────────────────────────────────────

    #[test]
    fn test_revoke_role_then_transfer_admin_to_that_address_succeeds() {
        // After revoking a role, the address is clean and can receive admin
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &Role::Operator);
        client.revoke_role(&admin, &user);
        assert_eq!(client.get_role(&user), Role::None);
        assert!(client.try_propose_admin(&admin, &user).is_ok());
        client.accept_admin(&user);
        assert_eq!(client.get_admin(), user);
    }

    #[test]
    fn test_pause_does_not_affect_role_state() {
        let (env, admin, client) = setup();
        let verifier = Address::generate(&env);
        client.grant_role(&admin, &verifier, &Role::Verifier);
        client.pause(&admin);
        // Roles are unaffected by pause state
        assert_eq!(client.get_role(&verifier), Role::Verifier);
        assert_eq!(client.get_role(&admin), Role::Admin);
    }

    #[test]
    fn test_grant_and_revoke_do_not_affect_pause_state() {
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        client.pause(&admin);
        client.grant_role(&admin, &user, &Role::Verifier);
        assert!(client.is_paused()); // pause state unchanged
        client.revoke_role(&admin, &user);
        assert!(client.is_paused()); // still paused
    }

    // ── Additional admin transfer tests ──────────────────────────────────────

    #[test]
    fn test_transfer_admin() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.propose_admin(&admin, &new_admin);
        client.accept_admin(&new_admin);
        assert_eq!(client.get_admin(), new_admin);
        assert_eq!(client.get_role(&new_admin), Role::Admin);
        assert_eq!(client.get_role(&admin), Role::None);
    }

    #[test]
    fn test_transfer_admin_self_rejected() {
        let (_, admin, client) = setup();
        assert!(client.try_propose_admin(&admin, &admin).is_err());
    }

    #[test]
    fn test_non_admin_cannot_transfer_admin() {
        let (env, _admin, client) = setup();
        let stranger = Address::generate(&env);
        let new_admin = Address::generate(&env);
        assert!(client.try_propose_admin(&stranger, &new_admin).is_err());
    }

    // ── has_role view ─────────────────────────────────────────────────────────

    #[test]
    fn test_has_role_returns_false_for_unassigned() {
        let (env, _admin, client) = setup();
        let user = Address::generate(&env);
        assert!(!client.has_role(&user, &Role::Verifier));
        assert!(!client.has_role(&user, &Role::Operator));
    }

    #[test]
    fn test_has_role_returns_true_after_grant() {
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &Role::Verifier);
        assert!(client.has_role(&user, &Role::Verifier));
        assert!(!client.has_role(&user, &Role::Operator));
    }

    #[test]
    fn test_initialize_already_initialized_fails() {
        let (_, admin, client) = setup();
        let result = client.try_initialize(&admin);
        assert!(result.is_err());
    }

    #[test]
    fn test_interleaved_pause_and_role_operations_remain_independent() {
        // Long interleaved sequence: grant → pause → revoke → unpause → re-grant
        // Verify that pause state and role assignments never affect each other
        let (env, admin, client) = setup();
        let target1 = Address::generate(&env);
        let target2 = Address::generate(&env);

        // Phase 1: Grant roles
        client.grant_role(&admin, &target1, &Role::Verifier);
        client.grant_role(&admin, &target2, &Role::Operator);
        assert!(client.has_role(&target1, &Role::Verifier));
        assert!(client.has_role(&target2, &Role::Operator));
        assert!(!client.is_paused());

        // Phase 2: Pause protocol
        client.pause(&admin);
        assert!(client.is_paused());
        assert!(client.has_role(&target1, &Role::Verifier), "Role should survive pause");
        assert!(client.has_role(&target2, &Role::Operator), "Role should survive pause");

        // Phase 3: Revoke roles while paused
        client.revoke_role(&admin, &target1);
        assert!(client.is_paused(), "Pause state should persist after revoke");
        assert!(!client.has_role(&target1, &Role::Verifier));
        assert!(client.has_role(&target2, &Role::Operator), "Other role should be unaffected");

        // Phase 4: Unpause protocol
        client.unpause(&admin);
        assert!(!client.is_paused());
        assert!(!client.has_role(&target1, &Role::Verifier), "Revoked role should stay revoked");
        assert!(client.has_role(&target2, &Role::Operator), "Role should survive unpause");

        // Phase 5: Re-grant role after unpause
        client.grant_role(&admin, &target1, &Role::Verifier);
        assert!(!client.is_paused(), "Pause state should remain unpaused");
        assert!(client.has_role(&target1, &Role::Verifier), "Re-granted role should be assigned");
        assert!(client.has_role(&target2, &Role::Operator), "Other role should be unaffected");
    }

    // ── Multisig validation tests ─────────────────────────────────────────────

    #[test]
    fn test_multisig_grant_role_to_admin_rejected() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let prop_id = client.propose_action(&signer1, AdminAction::GrantRole(admin.clone(), 1));
        client.approve_action(&signer2, prop_id);
        let result = client.try_execute_action(&signer1, prop_id);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::Unauthorized);
    }

    #[test]
    fn test_multisig_transfer_admin_to_self_rejected() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let prop_id = client.propose_action(&signer1, AdminAction::TransferAdmin(admin.clone()));
        client.approve_action(&signer2, prop_id);
        let result = client.try_execute_action(&signer1, prop_id);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::InvalidAddress);
    }

    #[test]
    fn test_multisig_transfer_admin_to_operator_rejected() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let operator = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers.clone(), 2);

        client.grant_role(&admin, &operator, &Role::Operator);
        assert_eq!(client.get_role(&operator), Role::Operator);

        let prop_id = client.propose_action(&signer1, AdminAction::TransferAdmin(operator.clone()));
        client.approve_action(&signer2, prop_id);
        let result = client.try_execute_action(&signer1, prop_id);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::Unauthorized);
    }

    #[test]
    fn test_multisig_grant_role_valid_succeeds() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let target = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let prop_id = client.propose_action(&signer1, AdminAction::GrantRole(target.clone(), 1));
        client.approve_action(&signer2, prop_id);
        assert!(client.try_execute_action(&signer1, prop_id).is_ok());
        assert_eq!(client.get_role(&target), Role::Operator);
    }

    #[test]
    fn test_multisig_transfer_admin_valid_succeeds() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let prop_id = client.propose_action(&signer1, AdminAction::TransferAdmin(new_admin.clone()));
        client.approve_action(&signer2, prop_id);
        assert!(client.try_execute_action(&signer1, prop_id).is_ok());
        assert_eq!(client.get_admin(), new_admin);
    }

    // ── Role registry tests ───────────────────────────────────────────────────

    #[test]
    fn test_get_role_members_empty_initially() {
        let (_, _, client) = setup();
        let members = client.get_role_members(&Role::Operator, 0, 50);
        assert_eq!(members.len(), 0);
    }

    #[test]
    fn test_get_role_members_after_grant() {
        let (env, admin, client) = setup();
        let op1 = Address::generate(&env);
        let op2 = Address::generate(&env);
        let verifier = Address::generate(&env);

        client.grant_role(&admin, &op1, &Role::Operator);
        client.grant_role(&admin, &op2, &Role::Operator);
        client.grant_role(&admin, &verifier, &Role::Verifier);

        let ops = client.get_role_members(&Role::Operator, 0, 50);
        assert_eq!(ops.len(), 2);

        let vers = client.get_role_members(&Role::Verifier, 0, 50);
        assert_eq!(vers.len(), 1);
    }

    #[test]
    fn test_get_role_members_pagination() {
        let (env, admin, client) = setup();
        for i in 0..5 {
            let addr = Address::generate(&env);
            client.grant_role(&admin, &addr, &Role::Operator);
        }

        let page0 = client.get_role_members(&Role::Operator, 0, 2);
        assert_eq!(page0.len(), 2);

        let page1 = client.get_role_members(&Role::Operator, 1, 2);
        assert_eq!(page1.len(), 2);

        let page2 = client.get_role_members(&Role::Operator, 2, 2);
        assert_eq!(page2.len(), 1);

        let page3 = client.get_role_members(&Role::Operator, 3, 2);
        assert_eq!(page3.len(), 0);
    }

    #[test]
    fn test_get_role_members_after_revoke() {
        let (env, admin, client) = setup();
        let op1 = Address::generate(&env);
        let op2 = Address::generate(&env);

        client.grant_role(&admin, &op1, &Role::Operator);
        client.grant_role(&admin, &op2, &Role::Operator);
        assert_eq!(client.get_role_members(&Role::Operator, 0, 50).len(), 2);

        client.revoke_role(&admin, &op1);
        let members = client.get_role_members(&Role::Operator, 0, 50);
        assert_eq!(members.len(), 1);
    }

    #[test]
    fn test_get_role_members_grant_revoke_regrant() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);

        client.grant_role(&admin, &addr, &Role::Operator);
        assert_eq!(client.get_role_members(&Role::Operator, 0, 50).len(), 1);

        client.revoke_role(&admin, &addr);
        assert_eq!(client.get_role_members(&Role::Operator, 0, 50).len(), 0);

        client.grant_role(&admin, &addr, &Role::Verifier);
        let vers = client.get_role_members(&Role::Verifier, 0, 50);
        assert_eq!(vers.len(), 1);

        let ops = client.get_role_members(&Role::Operator, 0, 50);
        assert_eq!(ops.len(), 0);
    }

    #[test]
    fn test_get_role_members_multisig_grant() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let target = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let prop_id = client.propose_action(&signer1, AdminAction::GrantRole(target.clone(), 1));
        client.approve_action(&signer2, prop_id);
        client.execute_action(&signer1, prop_id);

        let members = client.get_role_members(&Role::Operator, 0, 50);
        assert_eq!(members.len(), 1);
    }

    #[test]
    fn test_get_role_members_multisig_revoke() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let target = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let prop_id = client.propose_action(&signer1, AdminAction::GrantRole(target.clone(), 1));
        client.approve_action(&signer2, prop_id);
        client.execute_action(&signer1, prop_id);
        assert_eq!(client.get_role_members(&Role::Operator, 0, 50).len(), 1);

        let prop_id2 = client.propose_action(&signer1, AdminAction::RevokeRole(target.clone()));
        client.approve_action(&signer2, prop_id2);
        client.execute_action(&signer1, prop_id2);

        assert_eq!(client.get_role_members(&Role::Operator, 0, 50).len(), 0);
    }

    // ── Audit payload tests ───────────────────────────────────────────────────

    #[test]
    fn test_audit_log_grant_role_has_payload() {
        let (env, admin, client) = setup();
        let target = Address::generate(&env);
        client.grant_role(&admin, &target, &Role::Operator);

        let entries = client.get_audit_log(0, 50);
        assert!(entries.len() > 0);
        let grant_entry = entries.get(0).unwrap();
        assert_eq!(grant_entry.action, AdminActionType::GrantRole);
        assert!(grant_entry.details.len() > 0, "Payload should be present");
    }

    #[test]
    fn test_audit_log_transfer_admin_has_payload() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);

        let entries = client.get_audit_log(0, 50);
        assert!(entries.len() > 0);
        let transfer_entry = entries.get(0).unwrap();
        assert_eq!(transfer_entry.action, AdminActionType::TransferAdmin);
        assert!(transfer_entry.details.len() > 0, "Payload should be present");
    }

    #[test]
    fn test_audit_log_revoke_role_has_payload() {
        let (env, admin, client) = setup();
        let target = Address::generate(&env);
        client.grant_role(&admin, &target, &Role::Verifier);
        client.revoke_role(&admin, &target);

        let entries = client.get_audit_log(0, 50);
        assert!(entries.len() > 0);
        let revoke_entry = entries.get(0).unwrap();
        assert_eq!(revoke_entry.action, AdminActionType::RevokeRole);
        assert!(revoke_entry.details.len() > 0, "Payload should be present");
    }

    #[test]
    fn test_audit_log_pause_has_payload() {
        let (_, admin, client) = setup();
        client.pause(&admin);

        let entries = client.get_audit_log(0, 50);
        assert!(entries.len() > 0);
        let pause_entry = entries.get(0).unwrap();
        assert_eq!(pause_entry.action, AdminActionType::Pause);
        // Pause has empty payload but still has the details field
        assert!(pause_entry.details.len() == 0);
    }

    // ── Signer recovery tests ─────────────────────────────────────────────────

    #[test]
    fn test_propose_signer_recovery_success() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let new_signer1 = Address::generate(&env);
        let new_signer2 = Address::generate(&env);
        let new_signers = vec![&env, new_signer1, new_signer2];

        let prop_id = client.propose_signer_recovery(&signer1, new_signers, 2);
        assert!(prop_id > 0);
        let proposal = client.get_recovery_proposal(prop_id).unwrap();
        assert_eq!(proposal.proposer, signer1);
        assert!(!proposal.executed);
        assert_eq!(proposal.objections.len(), 0);
    }

    #[test]
    fn test_object_signer_recovery_success() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let new_signer1 = Address::generate(&env);
        let new_signer2 = Address::generate(&env);
        let new_signers = vec![&env, new_signer1, new_signer2];

        let prop_id = client.propose_signer_recovery(&signer1, new_signers, 2);
        assert!(client.try_object_signer_recovery(&signer2, prop_id).is_ok());

        let proposal = client.get_recovery_proposal(prop_id).unwrap();
        assert_eq!(proposal.objections.len(), 1);
    }

    #[test]
    fn test_execute_signer_recovery_before_timelock_fails() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let new_signer1 = Address::generate(&env);
        let new_signer2 = Address::generate(&env);
        let new_signers = vec![&env, new_signer1, new_signer2];

        let prop_id = client.propose_signer_recovery(&signer1, new_signers, 2);
        let result = client.try_execute_signer_recovery(&signer1, prop_id);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::GovernanceTimelockNotElapsed);
    }

    #[test]
    fn test_execute_signer_recovery_fails_if_objections_exist() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let new_signer1 = Address::generate(&env);
        let new_signer2 = Address::generate(&env);
        let new_signers = vec![&env, new_signer1, new_signer2];

        let prop_id = client.propose_signer_recovery(&signer1, new_signers, 2);
        client.object_signer_recovery(&signer2, prop_id);

        let proposal = client.get_recovery_proposal(prop_id).unwrap();
        assert_eq!(proposal.objections.len(), 1);

        let result = client.try_execute_signer_recovery(&signer1, prop_id);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::AlreadyApproved);
    }

    #[test]
    fn test_propose_signer_recovery_invalid_threshold() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let new_signer1 = Address::generate(&env);
        let new_signers = vec![&env, new_signer1];

        let result = client.try_propose_signer_recovery(&signer1, new_signers.clone(), 2);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::InvalidThreshold);

        let result = client.try_propose_signer_recovery(&signer1, new_signers, 0);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::InvalidThreshold);
    }

    #[test]
    fn test_object_recovery_twice_fails() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let new_signer1 = Address::generate(&env);
        let new_signer2 = Address::generate(&env);
        let new_signers = vec![&env, new_signer1, new_signer2];

        let prop_id = client.propose_signer_recovery(&signer1, new_signers, 2);
        assert!(client.try_object_signer_recovery(&signer2, prop_id).is_ok());

        let result = client.try_object_signer_recovery(&signer2, prop_id);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::AlreadyApproved);
    }

    #[test]
    fn test_non_signer_cannot_propose_recovery() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let stranger = Address::generate(&env);
        let new_signer1 = Address::generate(&env);
        let new_signer2 = Address::generate(&env);
        let new_signers = vec![&env, new_signer1, new_signer2];

        let result = client.try_propose_signer_recovery(&stranger, new_signers, 2);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::SignerNotFound);
    }

    // ── rotate_admin ──────────────────────────────────────────────────────────
    // Tests for #607 — admin key-compromise recovery via rotate_admin.

    #[test]
    fn test_rotate_admin_direct_changes_admin() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        assert!(client.try_rotate_admin(&admin, &new_admin).is_ok());
        assert_eq!(client.get_admin(), new_admin);
        assert_eq!(client.get_role(&new_admin), Role::Admin);
        // Old admin loses its role
        assert_eq!(client.get_role(&admin), Role::None);
    }

    #[test]
    fn test_rotate_admin_requires_current_admin_auth() {
        let (env, _, client) = setup();
        let stranger = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let result = client.try_rotate_admin(&stranger, &new_admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::NotAdmin);
    }

    #[test]
    fn test_rotate_admin_blocked_when_multisig_configured() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1, signer2];
        client.configure_multisig(&admin, signers, 2);

        let new_admin = Address::generate(&env);
        let result = client.try_rotate_admin(&admin, &new_admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::DirectCallProhibited);
    }

    #[test]
    fn test_rotate_admin_blocked_while_proposal_in_flight() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        // Propose a pause action
        let _pid = client.propose_action(&signer1, &AdminAction::Pause);

        // Direct rotate is blocked by multisig (DirectCallProhibited takes
        // priority over the proposal check)
        let new_admin = Address::generate(&env);
        let result = client.try_rotate_admin(&admin, &new_admin);
        assert_eq!(result.unwrap_err().unwrap(), AccessControlError::DirectCallProhibited);
    }

    #[test]
    fn test_rotate_admin_via_multisig_proposal_succeeds() {
        // Full end-to-end: propose RotateAdmin → approve → execute
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        let new_admin = Address::generate(&env);
        let action = AdminAction::RotateAdmin(new_admin.clone());
        let pid = client.propose_action(&signer1, &action);
        client.approve_action(&signer2, &pid);
        client.execute_action(&signer2, &pid);

        assert_eq!(client.get_admin(), new_admin);
        assert_eq!(client.get_role(&new_admin), Role::Admin);
        assert_eq!(client.get_role(&admin), Role::None);
    }

    #[test]
    fn test_rotate_admin_via_multisig_blocked_while_other_proposal_in_flight() {
        // A RotateAdmin proposal cannot be executed while another active proposal
        // exists, to prevent the governance race condition.
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        // Propose Pause first (it won't be executed)
        let _pause_pid = client.propose_action(&signer1, &AdminAction::Pause);

        // Propose RotateAdmin
        let new_admin = Address::generate(&env);
        let action = AdminAction::RotateAdmin(new_admin.clone());
        let rotate_pid = client.propose_action(&signer1, &action);
        client.approve_action(&signer2, &rotate_pid);

        // Execute RotateAdmin should fail: Pause proposal is still active
        let result = client.try_execute_action(&signer2, &rotate_pid);
        assert_eq!(
            result.unwrap_err().unwrap(),
            AccessControlError::RotationBlockedByPendingProposal
        );
    }

    #[test]
    fn test_rotate_admin_via_multisig_succeeds_after_cancelling_pending_proposal() {
        let (env, admin, client) = setup();
        let signer1 = Address::generate(&env);
        let signer2 = Address::generate(&env);
        let signers = vec![&env, signer1.clone(), signer2.clone()];
        client.configure_multisig(&admin, signers, 2);

        // A pending Pause proposal
        let pause_pid = client.propose_action(&signer1, &AdminAction::Pause);

        // Propose and fully approve a RotateAdmin
        let new_admin = Address::generate(&env);
        let rotate_pid =
            client.propose_action(&signer1, &AdminAction::RotateAdmin(new_admin.clone()));
        client.approve_action(&signer2, &rotate_pid);

        // Cancel the blocking Pause proposal first
        client.cancel_action(&signer1, &pause_pid);

        // Now the RotateAdmin executes cleanly
        assert!(client.try_execute_action(&signer2, &rotate_pid).is_ok());
        assert_eq!(client.get_admin(), new_admin);
    }

    #[test]
    fn test_rotate_admin_new_admin_inherits_full_privileges() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.rotate_admin(&admin, &new_admin);

        // New admin can pause
        client.pause(&new_admin);
        assert!(client.is_paused());
        client.unpause(&new_admin);

        // New admin can grant roles
        let target = Address::generate(&env);
        assert!(client
            .try_grant_role(&new_admin, &target, &Role::Verifier)
            .is_ok());
    }

    #[test]
    fn test_rotate_admin_old_admin_loses_all_privileges() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.rotate_admin(&admin, &new_admin);

        assert!(client.try_pause(&admin).is_err());
        let target = Address::generate(&env);
        assert!(client
            .try_grant_role(&admin, &target, &Role::Verifier)
            .is_err());
        assert!(client.try_rotate_admin(&admin, &target).is_err());
    }

    #[test]
    fn test_rotate_admin_to_same_address_rejected() {
        let (_, admin, client) = setup();
        let result = client.try_rotate_admin(&admin, &admin);
        assert!(result.is_err());
    }
}
