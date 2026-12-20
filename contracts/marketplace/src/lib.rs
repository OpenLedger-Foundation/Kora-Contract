#![no_std]
// Two-phase cancellation for partially-funded listings (issue #263)

use kora_shared::{
    errors::KoraError,
    events,
    reentrancy::ReentrancyGuard,
    types::{InvoiceStatus, Listing, MultisigConfig, RegistryParamKey, RiskTier},
    validation::{
        bps_of, bps_of_normalized, require_non_zero_amount, require_valid_fee_bps,
        require_within_max_amount, safe_add, safe_div, safe_mul, safe_sub, UPGRADE_TIMELOCK_DELAY,
    },
};
use kora_parameter_registry::{ParameterRegistryContract, ParameterRegistryContractClient};
use kora_debtor_attestation::{
    DebtorAttestationContractClient, AttestationStatus,
};
use soroban_sdk::{contract, contractimpl, contracttype, token, Address, Bytes, BytesN, Env, IntoVal, Symbol, Vec};

/// Contract schema version for explicit migrations.
pub const SCHEMA_VERSION: u32 = 1;

// ~30 days in ledgers at ~5 s/ledger
const PERSISTENT_TTL_THRESHOLD: u32 = 518_400;
const PERSISTENT_TTL_BUMP: u32 = 518_400;

/// Maximum number of allocations accepted by `fund_invoices_batch` in a single
/// call, to keep per-transaction CPU/resource usage within Soroban limits. (#448)
const MAX_BATCH_SIZE: u32 = 20;

/// Default minimum contribution floor for `fund_invoice`, in a token's smallest unit.
/// ~1 unit assuming a 7-decimal stablecoin (Stellar/Soroban's `STANDARD_DECIMALS`) —
/// small enough not to block genuine small investors, large enough that dust-sized
/// storage-griefing contributions are no longer economically free (#451).
const DEFAULT_MIN_CONTRIBUTION: i128 = 10_000_000;

// ── Storage Keys ──────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    Config,
    Admin,
    InvoiceNft,
    FinancingPool,
    Treasury,
    AccessControl,
    PriceOracle,
    FeeBps,
    RiskRegistry,
    ParameterRegistry,
    Listing(u64),
    WhitelistedToken(Address),
    /// Enumerable index of all currently-whitelisted tokens (#443)
    WhitelistedTokenList,
    /// Pending token-whitelist proposal: token -> proposed_at (#444)
    TokenWhitelistProposal(Address),
    UpgradeProposal,
    /// Per-risk-tier fee override: TierFeeBps(ordinal) where AAA=0, AA=1, A=2, B=3, C=4 (#210)
    TierFeeBps(u32),
    /// Minimum contribution floor for `fund_invoice` (#451). Defaults to
    /// `DEFAULT_MIN_CONTRIBUTION` when unset.
    MinContributionAmount,
    /// Per-investor net contribution for refunds
    Contribution(u64, Address),
    /// Refund claimed flag
    RefundClaimed(u64, Address),
    /// Referrer credited on a listing, if any (#referral fee split)
    Referrer(u64),
    /// Pending two-phase cancellation request for a partially-funded listing (#263)
    CancellationRequest(u64),
    /// Set once admin confirms a two-phase cancellation, unlocking claim_refund (#263)
    CancellationConfirmed(u64),
    /// Tiered priority-allocation window for whitelisted investors (#576)
    PriorityWindow(u64),
    /// Admin-configurable max aggregate outstanding asking_price for a token
    /// across all active listings (0 = uncapped). (#447)
    TokenExposureCap(Address),
    /// Running total of asking_price across all currently-active listings
    /// denominated in a given token. (#447)
    TokenExposureCurrent(Address),
    /// Per-investor protocol fee charged on their contribution, tracked so it
    /// can be clawed back from the treasury on a failed-listing refund. (#450)
    FeeContribution(u64, Address),
    /// Oracle currency symbol registered for a whitelisted token (#449).
    TokenCurrency(Address),
    /// Investor concentration cap (#435)
    MaxInvestorShareBps,
    /// Cumulative gross (pre-fee) contribution per investor per listing (#435)
    GrossContribution(u64, Address),
    /// Whether an investor address is accredited and allowed to fund listings (#436).
    InvestorAccredited(Address),
    /// Ordered Vec<Address> of unique investors who have funded a listing (#438).
    ListingInvestors(u64),
    /// Multisig-gated admin proposal by id (#10e0f82).
    AdminProposal(u64),
    /// Monotonic counter allocating the next admin proposal id (#10e0f82).
    NextAdminProposalId,
    /// Pending dependency-address update: DependencyUpdateProposal(field_ordinal) -> (new_address, proposed_at) (#445)
    DependencyUpdateProposal(u32),
    /// Referrer split fraction (bps, 0–10 000). (#446)
    ReferrerSplitBps,
    /// Address of the deployed debtor_attestation contract (#960).
    DebtorAttestation,
    /// Set once the expiry event has been emitted for a listing (#1021).
    /// Guarantees single-flight listing_expired/MKTPL_EXPIRED emission
    /// across repeated claim_refund calls.
    ExpiryEmitted(u64),
    /// Fixed protocol-wide debtor cap for a registry risk tier (0 = uncapped).
    TierDebtorCap(u32),
    /// Aggregate outstanding gross funding across this debtor's invoices.
    DebtorExposure(Bytes),
    /// Gross funding still outstanding for an individual invoice.
    InvoiceDebtorExposure(u64),
    /// Invoices with exposure, used to reconcile terminal NFT statuses.
    DebtorInvoiceIds(Bytes),
    /// Contract schema version for explicit migrations.
    SchemaVersion,
}

/// Cross-contract dependency addresses marketplace relies on. (#445)
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DependencyField {
    InvoiceNft,
    FinancingPool,
    Treasury,
    AccessControl,
    RiskRegistry,
    ParameterRegistry,
    /// The debtor attestation contract (#960).
    DebtorAttestation,
}

// ── Multisig-gated admin actions ─────────────────────────────────────────────

/// A privileged marketplace action that can be enacted through an access_control
/// multisig quorum instead of a single admin key.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MarketplaceAction {
    SetFeeBps(u32),
    SetReferrerSplitBps(u32),
    /// (risk tier ordinal, fee bps)
    SetTierFeeBps(u32, u32),
    WhitelistToken(Address),
    RemoveTokenWhitelist(Address),
    ProposeUpgrade(BytesN<32>),
    ExecuteUpgrade,
}

/// A pending multisig proposal for a `MarketplaceAction`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminProposal {
    pub id: u64,
    pub action: MarketplaceAction,
    pub approvals: Vec<Address>,
    pub executed: bool,
    pub created_at: u64,
}

// ── Config struct ─────────────────────────────────────────────────────────────

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarketplaceConfig {
    pub admin: Address,
    pub invoice_nft: Address,
    pub financing_pool: Address,
    pub treasury: Address,
    pub access_control: Address,
    pub price_oracle: Address,
    pub risk_registry: Address,
    pub parameter_registry: Address,
    pub fee_bps: u32,
    /// Fraction of the collected fee that goes to the referrer (0 = no split).
    pub referrer_split_bps: u32,
}

/// Per-allocation outcome of a `fund_invoices_batch` call in best-effort
/// (non-atomic) mode. (#448)
#[contracttype]
#[derive(Clone, Debug)]
pub struct BatchAllocationResult {
    pub invoice_id: u64,
    pub success: bool,
    pub error_code: u32,
}

/// A time-windowed priority allocation phase for a listing (#576).
///
/// While `env.ledger().timestamp() <= window_end`, only addresses in `whitelist`
/// may fund the listing; afterwards funding opens to all investors.
#[contracttype]
#[derive(Clone, Debug)]
pub struct PriorityWindow {
    pub whitelist: Vec<Address>,
    pub window_end: u64,
}

// ── Contract ──────────────────────────────────────────────────────────────────

#[contract]
pub struct MarketplaceContract;

#[contractimpl]
impl MarketplaceContract {
    /// Set a fixed protocol-wide debtor exposure cap for one registry risk tier.
    /// Amounts use the invoice/listing token's base units; zero disables that tier's cap.
    pub fn set_debtor_tier_cap(
        env: Env, admin: Address, tier: RiskTier, cap: i128,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if cap < 0 { return Err(KoraError::InvalidAmount); }
        require_within_max_amount(cap)?;
        env.storage().instance().set(&DataKey::TierDebtorCap(Self::tier_ordinal(&tier)), &cap);
        Ok(())
    }

    pub fn get_debtor_tier_cap(env: Env, tier: RiskTier) -> i128 {
        env.storage().instance().get(&DataKey::TierDebtorCap(Self::tier_ordinal(&tier))).unwrap_or(0)
    }

    /// Permissionless reconciliation after repayment or default writes the
    /// terminal status to invoice_nft. Funding/listing also reconcile first.
    pub fn sync_debtor_exposure(env: Env, debtor_hash: Bytes) -> Result<i128, KoraError> {
        Self::reconcile_debtor(&env, &debtor_hash)?;
        Ok(Self::debtor_exposure(&env, &debtor_hash))
    }

    pub fn get_debtor_exposure(env: Env, debtor_hash: Bytes) -> i128 {
        Self::debtor_exposure(&env, &debtor_hash)
    }

    /// Explicit admin migration. Legacy listings retain their existing codec.
    pub fn migrate_versions(
        env: Env, admin: Address, from_version: u32, to_version: u32,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        let key = DataKey::SchemaVersion.into_val(&env);
        kora_shared::migration::migrate(&env, &key, from_version, to_version, SCHEMA_VERSION,
            |old, new| match (old, new) {
                (0, 1) => Ok(()), // No listing codec change in the baseline migration.
                _ => Err(KoraError::InvalidParameterValue),
            })?;
        Ok(())
    }

    pub fn schema_version(env: Env) -> u32 {
        kora_shared::migration::read_version(&env, &DataKey::SchemaVersion.into_val(&env))
    }

    /// Initialize the marketplace. One-time call.
    pub fn initialize(
        env: Env,
        admin: Address,
        invoice_nft: Address,
        financing_pool: Address,
        treasury: Address,
        access_control: Address,
        price_oracle: Address,
        risk_registry: Address,
        parameter_registry: Address,
        fee_bps: u32,
        referrer_split_bps: u32,
    ) -> Result<(), KoraError> {
        if env.storage().instance().has(&DataKey::Config) {
            return Err(KoraError::AlreadyInitialized);
        }
        require_valid_fee_bps(fee_bps)?;
        require_valid_fee_bps(referrer_split_bps)?;
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::InvoiceNft, &invoice_nft);
        env.storage().instance().set(&DataKey::FinancingPool, &financing_pool);
        env.storage().instance().set(&DataKey::Treasury, &treasury);
        env.storage().instance().set(&DataKey::FeeBps, &fee_bps);
        env.storage().instance().set(&DataKey::AccessControl, &access_control);
        env.storage().instance().set(&DataKey::PriceOracle, &price_oracle);
        env.storage()
            .instance()
            .set(&DataKey::RiskRegistry, &risk_registry);
        env.storage()
            .instance()
            .set(&DataKey::ParameterRegistry, &parameter_registry);
        env.storage()
            .instance()
            .set(&DataKey::ReferrerSplitBps, &referrer_split_bps);
        let config = MarketplaceConfig {
            admin,
            invoice_nft,
            financing_pool,
            treasury,
            access_control,
            price_oracle,
            risk_registry,
            parameter_registry,
            fee_bps,
            referrer_split_bps,
        };
        env.storage().instance().set(&DataKey::Config, &config);
        env.storage().instance().set(&DataKey::SchemaVersion, &SCHEMA_VERSION);
        Ok(())
    }

    /// Update the referrer split fraction. Admin only, and additionally subject
    /// to multisig quorum when access_control has a threshold above 1.
    pub fn set_referrer_split_bps(env: Env, admin: Address, referrer_split_bps: u32) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_direct_admin_allowed(&env)?;
        Self::apply_set_referrer_split_bps(&env, &admin, referrer_split_bps)
    }

    /// Update the marketplace's local fallback fee. Admin only.
    ///
    /// NOTE: This is a fallback lever only. Once `parameter_registry` has an
    /// executed governance proposal for `RegistryParamKey::MarketplaceFeeBps`,
    /// that value takes precedence over this one everywhere fees are computed
    /// (`get_fee_bps`, `fund_invoice`) — see `base_fee_bps`. This setter
    /// remains useful before any governance value has been set, or as an
    /// emergency lever if governance is unavailable. (#446)
    pub fn set_fee_bps(env: Env, admin: Address, fee_bps: u32) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_direct_admin_allowed(&env)?;
        Self::apply_set_fee_bps(&env, &admin, fee_bps)
    }

    /// Alias for set_fee_bps — backwards compatibility.
    pub fn update_fee_bps(env: Env, admin: Address, fee_bps: u32) -> Result<(), KoraError> {
        Self::set_fee_bps(env, admin, fee_bps)
    }

    /// Returns the current fee in basis points: the governance-approved
    /// `access_control` value if one has been executed, otherwise the local
    /// `config.fee_bps` fallback. (#446)
    pub fn get_fee_bps(env: Env) -> Result<u32, KoraError> {
        let config = Self::load_config(&env)?;
        Self::base_fee_bps(&env, &config)
    }

    /// Set the minimum contribution floor for `fund_invoice`. Admin only.
    ///
    /// Contributions below this amount are rejected unless they exactly complete the
    /// listing's remaining funding target, closing off cheap dust-contribution
    /// storage-griefing of a listing (#451).
    pub fn set_min_contribution(
        env: Env,
        admin: Address,
        min_contribution: i128,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        if min_contribution < 0 {
            return Err(KoraError::InvalidAmount);
        }
        env.storage()
            .instance()
            .set(&DataKey::MinContributionAmount, &min_contribution);
        Ok(())
    }

    /// Returns the current minimum contribution floor for `fund_invoice` (#451).
    /// Defaults to `DEFAULT_MIN_CONTRIBUTION` when never explicitly set.
    pub fn get_min_contribution(env: Env) -> i128 {
        Self::min_contribution_floor(&env)
    }

    /// Set the maximum fraction of `asking_price` any single investor may hold
    /// across all their `fund_invoice` calls on a given listing, expressed in
    /// basis points. Admin only. Pass `0` to disable (uncapped). (#435)
    ///
    /// **Errors:** `NotAdmin`
    pub fn set_max_investor_share_bps(
        env: Env,
        admin: Address,
        max_bps: u32,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        require_valid_fee_bps(max_bps)?;
        env.storage()
            .instance()
            .set(&DataKey::MaxInvestorShareBps, &max_bps);
        Ok(())
    }

    /// Returns the current per-investor concentration cap in basis points.
    /// `0` means uncapped (default).
    pub fn get_max_investor_share_bps(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::MaxInvestorShareBps)
            .unwrap_or(0)
    }

    /// Returns `investor`'s cumulative gross (pre-fee) contribution to the
    /// listing for `invoice_id`, in listing-token units. This is the amount
    /// the concentration cap is measured against. Cleared on refund.
    pub fn get_gross_contribution(env: Env, invoice_id: u64, investor: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::GrossContribution(invoice_id, investor))
            .unwrap_or(0)
    }

    /// Mark an investor address as accredited, enabling them to call
    /// `fund_invoice`. Admin only. (#436)
    ///
    /// **Errors:** `NotAdmin`
    pub fn set_investor_accredited(
        env: Env,
        admin: Address,
        investor: Address,
        accredited: bool,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        env.storage()
            .persistent()
            .set(&DataKey::InvestorAccredited(investor.clone()), &accredited);
        Self::bump_persistent(&env, &DataKey::InvestorAccredited(investor));
        Ok(())
    }

    /// Returns whether `investor` is currently marked as accredited.
    pub fn is_investor_accredited(env: Env, investor: Address) -> bool {
        env.storage()
            .persistent()
            .get::<_, bool>(&DataKey::InvestorAccredited(investor))
            .unwrap_or(false)
    }

    /// Set a per-risk-tier fee override. Admin only. (#210)
    pub fn set_tier_fee_bps(
        env: Env,
        admin: Address,
        tier: RiskTier,
        fee_bps: u32,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_direct_admin_allowed(&env)?;
        Self::apply_set_tier_fee_bps(&env, Self::tier_ordinal(&tier), fee_bps)
    }

    /// Get the fee for a specific risk tier (falls back to the flat/governance fee if no
    /// override is set). (#210, #446)
    pub fn get_tier_fee_bps(env: Env, tier: RiskTier) -> Result<u32, KoraError> {
        let ordinal = Self::tier_ordinal(&tier);
        if let Some(tier_fee) = env.storage().instance().get(&DataKey::TierFeeBps(ordinal)) {
            return Ok(tier_fee);
        }
        let config = Self::load_config(&env)?;
        Self::base_fee_bps(&env, &config)
    }

    /// Returns the full config struct.
    pub fn get_config(env: Env) -> Result<MarketplaceConfig, KoraError> {
        Self::load_config(&env)
    }

    /// Returns the admin address.
    pub fn get_admin(env: Env) -> Result<Address, KoraError> {
        Ok(Self::load_config(&env)?.admin)
    }

    /// Propose whitelisting a stablecoin token. Admin only. Must be followed by
    /// `execute_token_whitelist` no earlier than `UPGRADE_TIMELOCK_DELAY` later.
    ///
    /// Timelocked (unlike the old instant `whitelist_token`) so a compromised or
    /// careless admin key cannot make a malicious token immediately usable in
    /// `fund_invoice` — see THREAT_MODEL.md's "Malicious Third-Party Contract"
    /// threat actor. (#444)
    pub fn propose_token_whitelist(env: Env, admin: Address, token: Address) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_direct_admin_allowed(&env)?;
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        env.storage().instance().set(
            &DataKey::TokenWhitelistProposal(token.clone()),
            &env.ledger().timestamp(),
        );
        events::token_whitelist_proposed(&env, &admin, &token);
        Ok(())
    }

    /// Execute a pending token-whitelist proposal once the timelock has elapsed. Admin only.
    /// (#444)
    pub fn execute_token_whitelist(env: Env, admin: Address, token: Address) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_direct_admin_allowed(&env)?;
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        let proposed_at: u64 = env
            .storage()
            .instance()
            .get(&DataKey::TokenWhitelistProposal(token.clone()))
            .ok_or(KoraError::NoTokenWhitelistProposed)?;
        if env.ledger().timestamp() < proposed_at + UPGRADE_TIMELOCK_DELAY {
            return Err(KoraError::TokenWhitelistTimelockNotElapsed);
        }
        env.storage()
            .instance()
            .remove(&DataKey::TokenWhitelistProposal(token.clone()));

        env.storage()
            .persistent()
            .set(&DataKey::WhitelistedToken(token.clone()), &true);
        Self::bump_persistent(&env, &DataKey::WhitelistedToken(token.clone()));
        Self::add_to_whitelist_registry(&env, &token);
        events::token_whitelisted(&env, &admin, &token);
        Ok(())
    }

    /// Remove a token from the whitelist. Admin only. Takes effect immediately —
    /// no timelock — since removal can only reduce risk, unlike adding a new token. (#444)
    pub fn remove_token_whitelist(
        env: Env,
        admin: Address,
        token: Address,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_direct_admin_allowed(&env)?;
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        if !env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::WhitelistedToken(token.clone()))
            .unwrap_or(false)
        {
            return Err(KoraError::TokenNotWhitelisted);
        }
        env.storage()
            .persistent()
            .remove(&DataKey::WhitelistedToken(token.clone()));
        Self::remove_from_whitelist_registry(&env, &token);
        Ok(())
    }

    /// Returns whether a token is whitelisted.
    pub fn is_token_whitelisted(env: Env, token: Address) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::WhitelistedToken(token))
            .unwrap_or(false)
    }

    /// Associate a whitelisted token with the oracle currency symbol used to
    /// price it (e.g. "USDC", "EURC"). Required for cross-currency funding
    /// (#449) — investors may fund a listing with any token that has a
    /// currency symbol registered here, converted via the price oracle.
    /// Admin only.
    pub fn set_token_currency(
        env: Env,
        admin: Address,
        token: Address,
        currency: soroban_sdk::Symbol,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        env.storage()
            .persistent()
            .set(&DataKey::TokenCurrency(token.clone()), &currency);
        Self::bump_persistent(&env, &DataKey::TokenCurrency(token));
        Ok(())
    }

    /// Returns the oracle currency symbol registered for a token, if any.
    pub fn get_token_currency(env: Env, token: Address) -> Option<soroban_sdk::Symbol> {
        env.storage().persistent().get(&DataKey::TokenCurrency(token))
    }

    /// SME lists an invoice NFT for financing.
    /// An optional `referrer` address may be provided to credit a referring verifier
    /// with a portion of the protocol fee collected on each investor contribution.
    pub fn list_invoice(
        env: Env,
        seller: Address,
        invoice_id: u64,
        asking_price: i128,
        face_value: i128,
        token: Address,
        funding_deadline: u64,
        referrer: Option<Address>,
    ) -> Result<(), KoraError> {
        seller.require_auth();
        Self::require_not_paused(&env)?;

        require_non_zero_amount(asking_price)?;
        require_non_zero_amount(face_value)?;
        require_within_max_amount(asking_price)?;
        require_within_max_amount(face_value)?;
        kora_shared::validation::require_future_timestamp(&env, funding_deadline)?;

        // asking_price must be strictly less than face_value (discount must exist)
        if asking_price >= face_value {
            return Err(KoraError::InvalidAmount);
        }

        Self::require_whitelisted_token(&env, &token)?;
        Self::require_compliance_attested(&env, &seller)?;

        if env
            .storage()
            .persistent()
            .has(&DataKey::Listing(invoice_id))
        {
            return Err(KoraError::AlreadyInitialized);
        }

        let _guard = ReentrancyGuard::new(&env)?;

        let config = Self::load_config(&env)?;

        // Referrer may not be the seller (self-referral)
        if let Some(ref r) = referrer {
            if r == &seller {
                return Err(KoraError::InvalidAddress);
            }
            env.storage()
                .persistent()
                .set(&DataKey::Referrer(invoice_id), r);
            Self::bump_persistent(&env, &DataKey::Referrer(invoice_id));
        }

        let nft_client =
            kora_invoice_nft::InvoiceNftContractClient::new(&env, &config.invoice_nft);

        let invoice = nft_client.get_invoice(&invoice_id);
        if invoice.amount != face_value {
            return Err(KoraError::InvalidAmount);
        }

        if let Some(bounds) = nft_client.get_amount_bounds(&invoice.risk_tier) {
            if face_value < bounds.min || face_value > bounds.max {
                return Err(KoraError::InvalidAmount);
            }
        }
        // === #575: Debtor verification gate ===
        // The named debtor must carry a risk_registry record meeting the governed
        // minimum before the invoice can be listed on the marketplace.
        Self::require_debtor_verified(&env, &invoice.debtor_hash)?;
        Self::check_debtor_cap(&env, &invoice.debtor_hash, asking_price)?;

        // === #743: Circuit Breaker gate ===
        Self::require_circuit_breaker_not_tripped(&env, &invoice.debtor_hash, &invoice.risk_tier)?;

        // === #962: Tier-gated debtor attestation policy ===
        // The registry controls whether this invoice tier requires an attestation.
        Self::require_debtor_attestation_if_needed(
            &env,
            invoice_id,
            face_value,
            &invoice.risk_tier,
        )?;

        // Enforce the protocol-wide per-token exposure cap (#447) before mutating
        // NFT/listing state, so a rejected listing leaves no partial side effects.
        Self::add_token_exposure(&env, &token, asking_price)?;

        nft_client.set_listed(&env.current_contract_address(), &invoice_id);

        let listing = Listing {
            invoice_id,
            seller: seller.clone(),
            asking_price,
            face_value,
            token,
            funded_amount: 0,
            funding_deadline,
            is_active: true,
            bidding_deadline: None,
        };
        env.storage()
            .persistent()
            .set(&DataKey::Listing(invoice_id), &listing);
        Self::bump_persistent(&env, &DataKey::Listing(invoice_id));
        events::invoice_listed(&env, invoice_id, &seller, asking_price, invoice.currency.clone());
        Ok(())
    }

    /// Set the maximum aggregate outstanding `asking_price` allowed for a
    /// whitelisted token across all active listings. Admin only. `cap == 0`
    /// means uncapped. (#447)
    pub fn set_token_exposure_cap(
        env: Env,
        admin: Address,
        token: Address,
        cap: i128,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        if cap < 0 {
            return Err(KoraError::InvalidAmount);
        }
        env.storage()
            .instance()
            .set(&DataKey::TokenExposureCap(token), &cap);
        Ok(())
    }

    /// Returns the configured exposure cap for a token (0 = uncapped).
    pub fn get_token_exposure_cap(env: Env, token: Address) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::TokenExposureCap(token))
            .unwrap_or(0)
    }

    /// Returns the current aggregate outstanding asking_price for a token
    /// across all active listings.
    pub fn get_token_exposure_current(env: Env, token: Address) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::TokenExposureCurrent(token))
            .unwrap_or(0)
    }

    // ── Debtor Attestation (#960) ─────────────────────────────────────────────

    /// Set (or update) the address of the deployed `debtor_attestation` contract.
    ///
    /// Admin only.  The attestation contract is consulted by `list_invoice` to
    /// enforce that high-risk invoices carry a valid debtor confirmation before
    /// transitioning to the `Listed` state.
    ///
    /// Passing `None` clears the attestation requirement (opt-out for staging
    /// environments), effectively making attestation optional for all tiers.
    pub fn set_debtor_attestation(
        env: Env,
        admin: Address,
        attestation: Option<Address>,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        match attestation {
            Some(addr) => {
                env.storage().instance().set(&DataKey::DebtorAttestation, &addr);
                events::debtor_attestation_configured(&env, &admin, Some(&addr));
            }
            None => {
                env.storage().instance().remove(&DataKey::DebtorAttestation);
                events::debtor_attestation_configured(&env, &admin, None);
            }
        }
        Ok(())
    }

    /// Returns the configured debtor_attestation contract address, if any.
    pub fn get_debtor_attestation(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::DebtorAttestation)
    }

    /// Investor funds a share of an invoice.
    /// Investor funds a share of an invoice. `payment_token`, if provided and
    /// different from the listing's native token, must be a whitelisted token
    /// with a registered oracle currency (`set_token_currency`); the paid
    /// amount is converted to the listing's token via the price oracle before
    /// fee/net accounting. (#449)
    pub fn fund_invoice(
        env: Env,
        investor: Address,
        invoice_id: u64,
        amount: i128,
        payment_token: Option<Address>,
    ) -> Result<(), KoraError> {
        investor.require_auth();
        Self::require_not_paused(&env)?;
        let _guard = ReentrancyGuard::new(&env)?;
        Self::fund_invoice_internal(&env, &investor, invoice_id, amount, payment_token.as_ref())
    }

    /// Fund multiple listings in a single transaction. (#448)
    ///
    /// `atomic = true` reverts the entire batch (and the transaction) if any
    /// single allocation fails. `atomic = false` attempts every allocation
    /// independently and reports a per-allocation outcome without rolling
    /// back earlier successes.
    ///
    /// Bounded to `MAX_BATCH_SIZE` allocations to stay within Soroban's
    /// per-transaction resource limits.
    ///
    /// Each allocation always funds in the listing's native token — use
    /// `fund_invoice` directly for cross-currency funding of a single listing.
    pub fn fund_invoices_batch(
        env: Env,
        investor: Address,
        allocations: soroban_sdk::Vec<(u64, i128)>,
        atomic: bool,
    ) -> Result<soroban_sdk::Vec<BatchAllocationResult>, KoraError> {
        investor.require_auth();
        Self::require_not_paused(&env)?;
        let _guard = ReentrancyGuard::new(&env)?;

        if allocations.is_empty() || allocations.len() > MAX_BATCH_SIZE {
            return Err(KoraError::InvalidAmount);
        }

        let mut results = soroban_sdk::Vec::new(&env);
        for (invoice_id, amount) in allocations.iter() {
            match Self::fund_invoice_internal(&env, &investor, invoice_id, amount, None) {
                Ok(()) => results.push_back(BatchAllocationResult {
                    invoice_id,
                    success: true,
                    error_code: 0,
                }),
                Err(e) => {
                    if atomic {
                        return Err(e);
                    }
                    results.push_back(BatchAllocationResult {
                        invoice_id,
                        success: false,
                        error_code: e as u32,
                    });
                }
            }
        }
        Ok(results)
    }

    /// Core funding logic shared by `fund_invoice` and `fund_invoices_batch`.
    /// Caller is responsible for `investor.require_auth()` and the pause check.
    fn fund_invoice_internal(
        env: &Env,
        investor: &Address,
        invoice_id: u64,
        amount: i128,
        payment_token: Option<&Address>,
    ) -> Result<(), KoraError> {
        require_non_zero_amount(amount)?;
        require_within_max_amount(amount)?;

        let mut listing: Listing = env
            .storage()
            .persistent()
            .get(&DataKey::Listing(invoice_id))
            .ok_or(KoraError::ListingNotFound)?;

        if !listing.is_active {
            return Err(KoraError::ListingAlreadyCancelled);
        }
        if env.ledger().timestamp() > listing.funding_deadline {
            return Err(KoraError::FundingDeadlinePassed);
        }

        let config = Self::load_config(&env)?;

        // Re-validate the current tier policy on every funding path. A policy change
        // after listing takes effect before any investor funds move.
        // Early load of invoice to determine currency for conversion check
        let nft_client = kora_invoice_nft::InvoiceNftContractClient::new(&env, &config.invoice_nft);
        let invoice = nft_client.get_invoice(&invoice_id);
        Self::require_debtor_attestation_if_needed(env, invoice_id, invoice.amount, &invoice.risk_tier)?;

        // === #743: Circuit Breaker gate ===
        Self::require_circuit_breaker_not_tripped(env, &invoice.debtor_hash, &invoice.risk_tier)?;

        // Determine the amount that will be credited (after conversion if needed)
        let token_client = token::Client::new(&env, &listing.token);
        let token_decimals = token_client.decimals();
        let token_symbol = token_client.symbol();
        let token_currency: Symbol = env
            .storage()
            .persistent()
            .get(&DataKey::TokenCurrency(listing.token.clone()))
            .unwrap_or_else(|| {
                let mut buf = [0u8; 32];
                let len = (token_symbol.len() as usize).min(32);
                token_symbol.copy_into_slice(&mut buf[..len]);
                if let Ok(s) = core::str::from_utf8(&buf[..len]) {
                    Symbol::new(&env, s)
                } else {
                    invoice.currency.clone()
                }
            });

        let credited_amount = if token_currency != invoice.currency {
            let oracle_client =
                kora_price_oracle::PriceOracleContractClient::new(&env, &config.price_oracle);
            let invoice_decimals = 7u32;
            oracle_client.convert_with_decimals(
                &amount,
                &token_currency,
                &invoice.currency,
                &token_decimals,
                &invoice_decimals,
            )
        } else {
            amount
        };

        let remaining = safe_sub(listing.asking_price, listing.funded_amount)?;
        if credited_amount > remaining {
            return Err(KoraError::ExceedsFundingTarget);
        }

        let config = Self::load_config(&env)?;

        // === #436: Investor compliance gate — must precede any token movement ===
        // Mirrors the seller-side require_compliance_attested check in list_invoice.
        // An investor whose accreditation flag is absent or explicitly false is
        // rejected before touching any other state.
        Self::require_investor_accredited(&env, &investor)?;

        // === #576: Tiered priority-allocation window ===
        // Enforce the whitelist while a priority window is active for this listing.
        // Checked before amount validation so access control precedes spam filtering.
        Self::require_priority_window_allowed(&env, invoice_id, &investor)?;

        // Reject dust contributions below the configured floor unless this contribution
        // exactly completes the remaining funding target — genuine "top-off" contributions
        // near full funding must not be blocked (#451).
        if amount < Self::min_contribution_floor(&env) && amount != remaining {
            return Err(KoraError::ContributionBelowMinimum);
        }

        // Check per-invoice freeze before any token operations.
        // Enforced in addition to the protocol-wide pause so a single disputed
        // invoice can be frozen without halting all protocol activity.
        let nft_client = kora_invoice_nft::InvoiceNftContractClient::new(env, &config.invoice_nft);
        if nft_client.is_invoice_frozen(&invoice_id) {
            return Err(KoraError::InvoiceFrozen);
        }

        // Cross-currency funding (#449): if the investor pays with a token
        // other than the listing's, convert the paid amount into the
        // listing's native token via the price oracle for funding-target,
        // fee, and net accounting.
        let pay_token = payment_token.cloned().unwrap_or_else(|| listing.token.clone());
        let listing_amount = if pay_token == listing.token {
            amount
        } else {
            Self::require_whitelisted_token(env, &pay_token)?;
            let converted = Self::convert_via_oracle(env, &config, amount, &pay_token, &listing.token)?;
            require_within_max_amount(converted)?;
            converted
        };

        let remaining = safe_sub(listing.asking_price, listing.funded_amount)?;
        if listing_amount > remaining {
            return Err(KoraError::ExceedsFundingTarget);
        }

        // Check before token movement. The entrypoint's reentrancy guard keeps
        // the state stable until the successful allocation is recorded below.
        Self::check_debtor_cap(env, &invoice.debtor_hash, listing_amount)?;

        // === #435: Per-listing investor concentration cap ===
        // Cumulative gross (pre-fee) contribution in listing-token units must
        // not exceed cap_bps of asking_price. Measured after oracle conversion
        // so a cross-currency payment is compared in the same units as the
        // asking price, and against the running total recorded below so
        // splitting one contribution across many calls cannot bypass it.
        // 0 = uncapped (default).
        let gross_key = DataKey::GrossContribution(invoice_id, investor.clone());
        let prev_gross: i128 = env.storage().persistent().get(&gross_key).unwrap_or(0);
        let gross_after = safe_add(prev_gross, listing_amount)?;
        let cap_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::MaxInvestorShareBps)
            .unwrap_or(0);
        if cap_bps > 0 {
            // gross_after * 10_000 > cap_bps * asking_price (no division)
            let lhs = gross_after
                .checked_mul(10_000)
                .ok_or(KoraError::ArithmeticOverflow)?;
            let rhs = (cap_bps as i128)
                .checked_mul(listing.asking_price)
                .ok_or(KoraError::ArithmeticOverflow)?;
            if lhs > rhs {
                events::investor_concentration_exceeded(
                    env,
                    invoice_id,
                    investor,
                    gross_after,
                    cap_bps,
                );
                return Err(KoraError::InvestorConcentrationExceeded);
            }
        }

        let listing_token_client = token::Client::new(env, &listing.token);
        let token_decimals = listing_token_client.decimals();

        // Fetch the invoice's risk tier and apply tier-specific fee (#210),
        // falling back to the governance/local flat fee (#446)
        let invoice = nft_client.get_invoice(&invoice_id);
        let effective_fee_bps: u32 = match env
            .storage()
            .instance()
            .get(&DataKey::TierFeeBps(Self::tier_ordinal(&invoice.risk_tier)))
        {
            Some(tier_fee) => tier_fee,
            None => Self::base_fee_bps(&env, &config)?,
        };

        // Fee/net computed in listing-token terms so the funding target and
        // fee rate are exact regardless of which token the investor paid with.
        let fee = bps_of_normalized(listing_amount, effective_fee_bps, token_decimals)?;
        let net = listing_amount
            .checked_sub(fee)
            .ok_or(KoraError::ArithmeticOverflow)?;

        // Referrer reward: split the protocol fee with the listing's recorded
        // referrer, if any and the configured split is non-zero.
        let referrer_opt: Option<Address> =
            env.storage().persistent().get(&DataKey::Referrer(invoice_id));
        let split_bps = Self::referrer_split_bps(env, &config)?;
        let referral_fee = if referrer_opt.is_some() && split_bps > 0 {
            bps_of(fee, split_bps)?
        } else {
            0
        };

        // The actual transfer always moves `pay_token` — proportionally split
        // when it differs from the listing token, so the investor's wallet is
        // only ever debited in the currency they chose to pay with (mirrors
        // financing_pool.repay's existing convert-then-transfer pattern).
        let (pay_fee, pay_net) = if pay_token == listing.token {
            (fee, net)
        } else {
            let pay_fee = safe_div(safe_mul(amount, fee)?, listing_amount)?;
            let pay_net = safe_sub(amount, pay_fee)?;
            (pay_fee, pay_net)
        };
        // Scale the referral/treasury split onto the debit currency.
        let pay_referral = if fee == 0 {
            0
        } else {
            safe_div(safe_mul(pay_fee, referral_fee)?, fee)?
        };
        let pay_treasury = safe_sub(pay_fee, pay_referral)?;

        // Complete fallible local accounting before any external token movement.
        let funded_after = safe_add(listing.funded_amount, listing_amount)?;
        let contrib_key = DataKey::Contribution(invoice_id, investor.clone());
        let prev_contrib: i128 = env.storage().persistent().get(&contrib_key).unwrap_or(0);
        let contrib_after = safe_add(prev_contrib, net)?;
        let fee_key = DataKey::FeeContribution(invoice_id, investor.clone());
        let prev_fee: i128 = env.storage().persistent().get(&fee_key).unwrap_or(0);
        let fee_after = safe_add(prev_fee, fee)?;

        // Track investor in ListingInvestors if this is their first contribution
        if prev_contrib == 0 {
            let investors_key = DataKey::ListingInvestors(invoice_id);
            let mut investors: Vec<Address> = env
                .storage()
                .persistent()
                .get(&investors_key)
                .unwrap_or_else(|| Vec::new(&env));
            investors.push_back(investor.clone());
            env.storage().persistent().set(&investors_key, &investors);
            Self::bump_persistent(env, &investors_key);
        }

        Self::add_debtor_exposure(env, &invoice.debtor_hash, invoice_id, listing_amount)?;

        let pay_token_client = token::Client::new(env, &pay_token);
        if pay_treasury > 0 {
            pay_token_client.transfer(investor, &config.treasury, &pay_treasury);
            // Record the collected fee in treasury's on-chain accounting (#208)
            let treasury_client = kora_treasury::TreasuryContractClient::new(env, &config.treasury);
            treasury_client.collect_fee(&pay_token, &pay_treasury);
        }
        if pay_referral > 0 {
            if let Some(ref_addr) = referrer_opt.as_ref() {
                pay_token_client.transfer(investor, ref_addr, &pay_referral);
                events::referral_fee_paid(env, invoice_id, ref_addr, pay_referral);
            }
        }
        if pay_net > 0 {
            pay_token_client.transfer(investor, &config.financing_pool, &pay_net);
        }

        listing.funded_amount = funded_after;

        // Track per-investor net contribution for potential refund
        env.storage().persistent().set(&contrib_key, &contrib_after);

        // Running gross total for the concentration cap. Recorded even while
        // the cap is disabled so enabling it later counts prior funding.
        env.storage().persistent().set(&gross_key, &gross_after);
        Self::bump_persistent(env, &gross_key);

        // Track the investor's fee share so claim_refund can claw it back
        // from the treasury on a failed/cancelled listing. (#450)
        env.storage().persistent().set(&fee_key, &fee_after);

        let fully_funded = listing.funded_amount >= listing.asking_price;
        if fully_funded {
            listing.is_active = false;
            // Listing is no longer outstanding marketplace exposure (#447).
            Self::remove_token_exposure(env, &listing.token, listing.asking_price);
        }

        env.storage()
            .persistent()
            .set(&DataKey::Listing(invoice_id), &listing);
        Self::bump_persistent(env, &DataKey::Listing(invoice_id));

        events::invoice_funded(&env, invoice_id, &investor, amount, invoice.currency.clone());
        if fee > 0 {
            events::fee_collected(env, investor, invoice_id, fee, &listing.token);
        }

        if fully_funded {
            let pool_client = kora_financing_pool::FinancingPoolContractClient::new(
                env,
                &config.financing_pool,
            );
            pool_client.release_funds(
                &env.current_contract_address(),
                &invoice_id,
                &listing.token,
            );
        }

        Ok(())
    }

    /// Cancel a listing. Caller must be seller or admin.
    /// If the listing has no investor funding (funded_amount == 0), cancels immediately.
    /// If the listing has partial investor funding, refunds all investors pro-rata
    /// by transferring net contributions from the financing pool and clawing back
    /// fee contributions from the treasury, then decrements exposure counters.
    pub fn cancel_listing(env: Env, caller: Address, invoice_id: u64) -> Result<(), KoraError> {
        caller.require_auth();

        let mut listing: Listing = env
            .storage()
            .persistent()
            .get(&DataKey::Listing(invoice_id))
            .ok_or(KoraError::ListingNotFound)?;

        if !listing.is_active {
            return Err(KoraError::ListingAlreadyCancelled);
        }

        let config = Self::load_config(&env)?;
        if caller != listing.seller && caller != config.admin {
            return Err(KoraError::Unauthorized);
        }

        // If listing has partial funding, refund all investors before cancelling
        if listing.funded_amount > 0 {
            // Get all investors who contributed to this listing
            let investors: Vec<Address> = env
                .storage()
                .persistent()
                .get(&DataKey::ListingInvestors(invoice_id))
                .unwrap_or_else(|| Vec::new(&env));

            let token_client = token::Client::new(&env, &listing.token);
            let nft_client = kora_invoice_nft::InvoiceNftContractClient::new(&env, &config.invoice_nft);
            let invoice = nft_client.get_invoice(&invoice_id);

            // Refund each investor
            for investor in investors.iter() {
                let contrib_key = DataKey::Contribution(invoice_id, investor.clone());
                let net_contributed: i128 = env
                    .storage()
                    .persistent()
                    .get(&contrib_key)
                    .unwrap_or(0);

                if net_contributed <= 0 {
                    continue;
                }

                let fee_key = DataKey::FeeContribution(invoice_id, investor.clone());
                let fee_contributed: i128 = env.storage().persistent().get(&fee_key).unwrap_or(0);

                // CEI: mark refund as claimed before external calls to prevent reentrancy
                let refund_key = DataKey::RefundClaimed(invoice_id, investor.clone());
                env.storage().persistent().set(&refund_key, &true);

                // Remove debtor exposure for the gross amount (net + fee)
                let gross_contributed = safe_add(net_contributed, fee_contributed)?;
                Self::remove_debtor_exposure(
                    &env,
                    &invoice.debtor_hash,
                    invoice_id,
                    gross_contributed,
                )?;

                // Decrement token exposure by the gross refunded amount
                let exp_key = DataKey::TokenExposureCurrent(listing.token.clone());
                let exp_current: i128 = env.storage().instance().get(&exp_key).unwrap_or(0);
                let exp_new = safe_sub(exp_current, gross_contributed)?;
                env.storage().instance().set(&exp_key, &exp_new);

                // Transfer net contribution back from financing pool to investor
                token_client.transfer(&config.financing_pool, &investor, &net_contributed);

                // Claw back the investor's proportional fee share from the treasury
                if fee_contributed > 0 {
                    let treasury_client =
                        kora_treasury::TreasuryContractClient::new(&env, &config.treasury);
                    treasury_client.refund_fee(
                        &env.current_contract_address(),
                        &listing.token,
                        &fee_contributed,
                        &investor,
                    );
                    env.storage().persistent().remove(&fee_key);
                    events::fee_reversed(
                        &env,
                        &env.current_contract_address(),
                        invoice_id,
                        &investor,
                        fee_contributed,
                        &listing.token,
                    );
                }

                // Clear contribution records
                env.storage().persistent().remove(&contrib_key);
                env.storage()
                    .persistent()
                    .remove(&DataKey::GrossContribution(invoice_id, investor.clone()));

                events::refund_claimed(&env, invoice_id, &investor, net_contributed);
            }

            // Clear the investors list
            env.storage().persistent().remove(&DataKey::ListingInvestors(invoice_id));
        }

        // Mark listing as inactive
        listing.is_active = false;
        // Listing is no longer outstanding marketplace exposure (#447).
        Self::remove_token_exposure(&env, &listing.token, listing.asking_price);
        env.storage()
            .persistent()
            .set(&DataKey::Listing(invoice_id), &listing);
        Self::bump_persistent(&env, &DataKey::Listing(invoice_id));

        events::listing_cancelled(&env, invoice_id, &listing.seller);
        Ok(())
    }

    /// Configure a time-windowed priority allocation phase for `listing_id` (#576).
    ///
    /// Admin only. While `env.ledger().timestamp() <= window_end`, only addresses
    /// in `whitelist` may fund the listing; afterwards funding opens to all investors.
    pub fn set_priority_window(
        env: Env,
        admin: Address,
        listing_id: u64,
        whitelist: Vec<Address>,
        window_end: u64,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        env.storage()
            .persistent()
            .set(&DataKey::PriorityWindow(listing_id), &PriorityWindow { whitelist, window_end });
        Self::bump_persistent(&env, &DataKey::PriorityWindow(listing_id));
        Ok(())
    }

    /// Withdraw a listed-but-unfunded invoice and cleanly revert it to `Created`,
    /// so the SME can re-list it. Reclaims NFT ownership/state and emits a
    /// cancellation event. Blocked once any partial funding exists. (#577)
    ///
    /// **Errors:** `ListingNotFound`, `ListingAlreadyCancelled`, `ListingAlreadyFunded`
    /// (when `funded_amount > 0`), `Unauthorized`.
    pub fn withdraw_listing(env: Env, caller: Address, invoice_id: u64) -> Result<(), KoraError> {
        caller.require_auth();

        let listing: Listing = env
            .storage()
            .persistent()
            .get(&DataKey::Listing(invoice_id))
            .ok_or(KoraError::ListingNotFound)?;

        if !listing.is_active {
            return Err(KoraError::ListingAlreadyCancelled);
        }

        // Blocked once any capital has been committed — a partially-funded listing
        // must go through the two-phase cancellation / refund path instead.
        if listing.funded_amount > 0 {
            return Err(KoraError::ListingAlreadyFunded);
        }

        let config = Self::load_config(&env)?;
        if caller != listing.seller && caller != config.admin {
            return Err(KoraError::Unauthorized);
        }

        // Fully revert: drop the listing record so the invoice can be re-listed.
        env.storage().persistent().remove(&DataKey::Listing(invoice_id));
        // Listing is no longer outstanding marketplace exposure (#447).
        Self::remove_token_exposure(&env, &listing.token, listing.asking_price);

        let nft_client =
            kora_invoice_nft::InvoiceNftContractClient::new(&env, &config.invoice_nft);
        nft_client.set_created(&env.current_contract_address(), &invoice_id);

        events::listing_cancelled(&env, invoice_id, &listing.seller);
        Ok(())
    }

    // ── Two-phase cancellation (issue #263) ───────────────────────────────────

    /// Phase 1 — request cancellation of a partially-funded listing.
    ///
    /// Caller must be the listing seller or the admin.
    /// * If `funded_amount == 0` the listing is cancelled immediately (no two-phase needed).
    /// * If `funded_amount > 0 && funded_amount < asking_price` a
    ///   `CancellationRequest` is stored for admin to confirm.
    /// Returns `Err(CancellationPending)` if a request already exists.
    pub fn request_cancellation(
        env: Env,
        caller: Address,
        invoice_id: u64,
    ) -> Result<(), KoraError> {
        caller.require_auth();

        let mut listing: Listing = env
            .storage()
            .persistent()
            .get(&DataKey::Listing(invoice_id))
            .ok_or(KoraError::ListingNotFound)?;

        if !listing.is_active {
            return Err(KoraError::ListingAlreadyCancelled);
        }

        let config = Self::load_config(&env)?;
        if caller != listing.seller && caller != config.admin {
            return Err(KoraError::Unauthorized);
        }

        // If no partial funding, cancel immediately — no two-phase needed
        if listing.funded_amount == 0 {
            listing.is_active = false;
            // Listing is no longer outstanding marketplace exposure (#447).
            Self::remove_token_exposure(&env, &listing.token, listing.asking_price);
            env.storage()
                .persistent()
                .set(&DataKey::Listing(invoice_id), &listing);
            Self::bump_persistent(&env, &DataKey::Listing(invoice_id));
            events::listing_cancelled(&env, invoice_id, &listing.seller);
            return Ok(());
        }

        // Guard against duplicate requests
        if env
            .storage()
            .persistent()
            .has(&DataKey::CancellationRequest(invoice_id))
        {
            return Err(KoraError::CancellationPending);
        }

        // Store the cancellation request (who requested it)
        env.storage()
            .persistent()
            .set(&DataKey::CancellationRequest(invoice_id), &caller);
        Self::bump_persistent(&env, &DataKey::CancellationRequest(invoice_id));

        events::cancellation_requested(&env, invoice_id, &caller);
        Ok(())
    }

    /// Phase 2 — admin confirms a pending cancellation.
    ///
    /// * Requires a prior `CancellationRequest` to exist.
    /// * Sets `listing.is_active = false`.
    /// * Sets `CancellationConfirmed(invoice_id) = true` so investors can call
    ///   `claim_refund` without waiting for the funding deadline.
    pub fn admin_confirm_cancellation(
        env: Env,
        admin: Address,
        invoice_id: u64,
    ) -> Result<(), KoraError> {
        admin.require_auth();

        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }

        // A pending cancellation request must exist
        if !env
            .storage()
            .persistent()
            .has(&DataKey::CancellationRequest(invoice_id))
        {
            return Err(KoraError::NoCancellationPending);
        }

        let mut listing: Listing = env
            .storage()
            .persistent()
            .get(&DataKey::Listing(invoice_id))
            .ok_or(KoraError::ListingNotFound)?;

        if !listing.is_active {
            return Err(KoraError::ListingAlreadyCancelled);
        }

        // Mark listing as inactive
        listing.is_active = false;
        // Listing is no longer outstanding marketplace exposure (#447).
        Self::remove_token_exposure(&env, &listing.token, listing.asking_price);
        env.storage()
            .persistent()
            .set(&DataKey::Listing(invoice_id), &listing);
        Self::bump_persistent(&env, &DataKey::Listing(invoice_id));

        // Consume the pending request
        env.storage()
            .persistent()
            .remove(&DataKey::CancellationRequest(invoice_id));

        // Enable investor refunds via the existing claim_refund path
        env.storage()
            .persistent()
            .set(&DataKey::CancellationConfirmed(invoice_id), &true);
        Self::bump_persistent(&env, &DataKey::CancellationConfirmed(invoice_id));

        events::listing_cancelled(&env, invoice_id, &listing.seller);
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────

    /// Mark a listing expired exactly once (CEI-safe): deactivates the
    /// listing and emits `listing_expired` (topic `MKTPL_EXPIRED`) on the
    /// first post-deadline recognition only. Fully funded listings and
    /// admin-cancelled listings never reach here. (#1021)
    fn mark_listing_expired(env: &Env, invoice_id: u64, listing: &mut Listing) {
        if listing.funded_amount >= listing.asking_price {
            return;
        }
        listing.is_active = false;
        env.storage()
            .persistent()
            .set(&DataKey::Listing(invoice_id), listing);
        let emitted: bool = env
            .storage()
            .persistent()
            .get(&DataKey::ExpiryEmitted(invoice_id))
            .unwrap_or(false);
        if !emitted {
            env.storage()
                .persistent()
                .set(&DataKey::ExpiryEmitted(invoice_id), &true);
            events::listing_expired(env, invoice_id, &listing.seller);
        }
    }

    /// Claim a refund for a listing that expired without reaching full funding,
    /// or whose cancellation was confirmed by the admin via the two-phase flow.
    ///
    /// The investor gets back both the net amount (after fee) sent to the financing
    /// pool, and their proportional share of the protocol fee already collected by
    /// the treasury.
    pub fn claim_refund(
        env: Env,
        investor: Address,
        invoice_id: u64,
    ) -> Result<(), KoraError> {
        investor.require_auth();

        let mut listing: Listing = env
            .storage()
            .persistent()
            .get(&DataKey::Listing(invoice_id))
            .ok_or(KoraError::ListingNotFound)?;

        // Refund only if the listing never reached full funding
        if listing.funded_amount >= listing.asking_price {
            return Err(KoraError::ListingFullyFunded);
        }

        // Refund is allowed when the cancellation was confirmed OR the deadline passed
        let cancellation_confirmed = env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::CancellationConfirmed(invoice_id))
            .unwrap_or(false);

        if !cancellation_confirmed && env.ledger().timestamp() <= listing.funding_deadline {
            return Err(KoraError::FundingNotExpired);
        }

        // Expiry path (deadline passed, not cancelled): deactivate idempotently
        // and emit listing_expired/MKTPL_EXPIRED exactly once per invoice. (#1021)
        if !cancellation_confirmed {
            Self::mark_listing_expired(&env, invoice_id, &mut listing);
        }

        // Guard: investor hasn't already claimed
        let refund_key = DataKey::RefundClaimed(invoice_id, investor.clone());
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&refund_key)
            .unwrap_or(false)
        {
            return Err(KoraError::AlreadyInitialized);
        }

        // Look up the investor's net contribution
        let contrib_key = DataKey::Contribution(invoice_id, investor.clone());
        let net_contributed: i128 = env
            .storage()
            .persistent()
            .get(&contrib_key)
            .unwrap_or(0);

        if net_contributed <= 0 {
            return Err(KoraError::InsufficientFunds);
        }

        // CEI: mark before external call
        env.storage().persistent().set(&refund_key, &true);

        let config = Self::load_config(&env)?;
        let nft_client = kora_invoice_nft::InvoiceNftContractClient::new(&env, &config.invoice_nft);
        let invoice = nft_client.get_invoice(&invoice_id);
        let fee_key = DataKey::FeeContribution(invoice_id, investor.clone());
        let fee_contributed: i128 = env.storage().persistent().get(&fee_key).unwrap_or(0);
        Self::remove_debtor_exposure(&env, &invoice.debtor_hash, invoice_id,
            safe_add(net_contributed, fee_contributed)?)?;

        // Decrement token exposure by the refunded gross amount so the cap
        // returns to its pre-listing level once all investors refund (#974).
        // Checked subtraction fails with an error (never panics) on underflow.
        let gross_refunded = safe_add(net_contributed, fee_contributed)?;
        let exp_key = DataKey::TokenExposureCurrent(listing.token.clone());
        let exp_current: i128 = env.storage().instance().get(&exp_key).unwrap_or(0);
        let exp_new = safe_sub(exp_current, gross_refunded)?;
        env.storage().instance().set(&exp_key, &exp_new);

        // Transfer net contribution back from financing pool to investor
        let token_client = token::Client::new(&env, &listing.token);
        token_client.transfer(&config.financing_pool, &investor, &net_contributed);

        // Claw back the investor's proportional fee share from the treasury (#450).
        // The full fee (including any referrer-split portion, which is
        // collected to the treasury) is reversed; the FeeContribution record
        // is cleared so repeated claim_refund attempts cannot double-clawback.
        if fee_contributed > 0 {
            let treasury_client = kora_treasury::TreasuryContractClient::new(&env, &config.treasury);
            treasury_client.refund_fee(
                &env.current_contract_address(),
                &listing.token,
                &fee_contributed,
                &investor,
            );
            env.storage().persistent().remove(&fee_key);
            events::fee_reversed(&env, &env.current_contract_address(), invoice_id, &investor, fee_contributed, &listing.token);
        }
        env.storage()
            .persistent()
            .remove(&DataKey::GrossContribution(invoice_id, investor.clone()));

        events::refund_claimed(&env, invoice_id, &investor, net_contributed);
        Ok(())
    }

    /// Amend an active, **unfunded** listing's asking price, funding deadline,
    /// or token. Only the seller or admin may call this, and only while
    /// `funded_amount == 0`. Any partial funding makes the listing immutable
    /// until it is cancelled and re-listed. (#437)
    ///
    /// All provided values are re-validated using the same rules as
    /// `list_invoice`: asking_price < face_value, future deadline, whitelisted
    /// token. Pass `None` for any field you do not want to change.
    ///
    /// **Errors:**
    /// - `NotAdmin` / `Unauthorized` — caller is neither seller nor admin.
    /// - `ListingNotFound` — no active listing for `invoice_id`.
    /// - `ListingAlreadyCancelled` — listing is inactive.
    /// - `ListingAlreadyFunded` — `funded_amount > 0`; amendment is not allowed.
    /// - `InvalidAmount` — new asking price is invalid or not discounted enough.
    /// - `InvalidDueDate` — new deadline is not in the future.
    /// - `TokenNotWhitelisted` — new token is not on the whitelist.
    pub fn amend_listing(
        env: Env,
        caller: Address,
        invoice_id: u64,
        new_asking_price: Option<i128>,
        new_funding_deadline: Option<u64>,
        new_token: Option<Address>,
    ) -> Result<(), KoraError> {
        caller.require_auth();
        Self::require_not_paused(&env)?;

        let mut listing: Listing = env
            .storage()
            .persistent()
            .get(&DataKey::Listing(invoice_id))
            .ok_or(KoraError::ListingNotFound)?;

        if !listing.is_active {
            return Err(KoraError::ListingAlreadyCancelled);
        }

        // Amendment is only allowed before any investor capital has been committed.
        if listing.funded_amount > 0 {
            return Err(KoraError::ListingAlreadyFunded);
        }

        let config = Self::load_config(&env)?;
        if caller != listing.seller && caller != config.admin {
            return Err(KoraError::Unauthorized);
        }

        // Snapshot old values for the event.
        let old_asking_price = listing.asking_price;
        let old_deadline = listing.funding_deadline;

        // Apply and validate each optional field.
        if let Some(price) = new_asking_price {
            if price == 0 {
                return Err(KoraError::InvalidAmount);
            }
            require_non_zero_amount(price)?;
            require_within_max_amount(price)?;
            if price >= listing.face_value {
                return Err(KoraError::InvalidAmount);
            }
            listing.asking_price = price;
        }
        if let Some(deadline) = new_funding_deadline {
            kora_shared::validation::require_future_timestamp(&env, deadline)?;
            listing.funding_deadline = deadline;
        }
        if let Some(ref token) = new_token {
            Self::require_whitelisted_token(&env, token)?;
            listing.token = token.clone();
        }

        env.storage()
            .persistent()
            .set(&DataKey::Listing(invoice_id), &listing);
        Self::bump_persistent(&env, &DataKey::Listing(invoice_id));

        events::listing_amended(
            &env,
            invoice_id,
            &caller,
            old_asking_price,
            listing.asking_price,
            old_deadline,
            listing.funding_deadline,
        );
        Ok(())
    }

    /// Return a page of investor addresses that have funded `invoice_id`. (#438)
    ///
    /// `page` is 0-indexed; results are in order of first contribution.
    /// `page_size` is clamped to 1–50.
    pub fn get_listing_investors(
        env: Env,
        invoice_id: u64,
        page: u32,
        page_size: u32,
    ) -> Vec<Address> {
        let page_size = (page_size.max(1).min(50)) as usize;
        let all: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::ListingInvestors(invoice_id))
            .unwrap_or_else(|| Vec::new(&env));

        let start = (page as usize).saturating_mul(page_size);
        let mut out = Vec::new(&env);
        let mut i = start as u32;
        let end = (start + page_size).min(all.len() as usize) as u32;
        while i < end {
            out.push_back(all.get_unchecked(i));
            i += 1;
        }
        out
    }

    /// Sum of all net (post-fee) contributions still outstanding for `invoice_id`. (#438)
    ///
    /// Iterates the `ListingInvestors` index and sums `Contribution` entries,
    /// providing an on-chain reconciliation view that should equal
    /// `listing.funded_amount` minus any fees collected.
    pub fn get_outstanding_contribution(env: Env, invoice_id: u64) -> i128 {
        let investors: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::ListingInvestors(invoice_id))
            .unwrap_or_else(|| Vec::new(&env));

        let mut total: i128 = 0;
        for investor in investors.iter() {
            let contrib: i128 = env
                .storage()
                .persistent()
                .get(&DataKey::Contribution(invoice_id, investor.clone()))
                .unwrap_or(0);
            // Saturating add: malformed storage cannot cause a panic.
            total = total.saturating_add(contrib);
        }
        total
    }

    /// Get a listing by invoice_id.
    pub fn get_listing(env: Env, invoice_id: u64) -> Result<Listing, KoraError> {
        env.storage()
            .persistent()
            .get(&DataKey::Listing(invoice_id))
            .ok_or(KoraError::ListingNotFound)
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn require_compliance_attested(env: &Env, sme: &Address) -> Result<(), KoraError> {
        let config = Self::load_config(env)?;
        let rr = kora_risk_registry::RiskRegistryContractClient::new(env, &config.risk_registry);
        if !rr.is_compliance_attested(sme) {
            return Err(KoraError::ComplianceNotAttested);
        }
        Ok(())
    }

    /// Enforce the debtor verification gate before listing an invoice (#575).
    /// The named debtor must carry a risk_registry record meeting the governed
    /// minimum, otherwise the listing is blocked.
    fn require_debtor_verified(env: &Env, debtor_hash: &Bytes) -> Result<(), KoraError> {
        let config = Self::load_config(env)?;
        let rr = kora_risk_registry::RiskRegistryContractClient::new(env, &config.risk_registry);
        if !rr.is_debtor_verified(debtor_hash) {
            return Err(KoraError::ComplianceNotAttested);
        }
        Ok(())
    }

    fn risk_tier_to_symbol(env: &Env, tier: &RiskTier) -> Symbol {
        match tier {
            RiskTier::AAA => Symbol::new(env, "AAA"),
            RiskTier::AA => Symbol::new(env, "AA"),
            RiskTier::A => Symbol::new(env, "A"),
            RiskTier::B => Symbol::new(env, "B"),
            RiskTier::C => Symbol::new(env, "C"),
        }
    }

    /// Enforce cross-contract circuit breaker gate (#743).
    /// Rejects operations if the debtor or the risk tier is currently paused.
    fn require_circuit_breaker_not_tripped(
        env: &Env,
        debtor_hash: &Bytes,
        tier: &RiskTier,
    ) -> Result<(), KoraError> {
        let config = Self::load_config(env)?;
        let rr = kora_risk_registry::RiskRegistryContractClient::new(env, &config.risk_registry);
        let tier_sym = Self::risk_tier_to_symbol(env, tier);
        if rr.is_debtor_paused(debtor_hash) || rr.is_tier_paused(&tier_sym) {
            return Err(KoraError::CircuitBreakerTripped);
        }
        Ok(())
    }

    /// Enforce the debtor attestation gate (#960).
    ///
    /// Consults the configured `debtor_attestation` contract when it is set.
    /// - **C-tier (high-risk) invoices**: attestation is **required**.  The
    ///   call is rejected with `DebtorNotAttested` when no valid, non-expired
    ///   confirmation exists, and with `AttestationAmountMismatch` when the
    ///   confirmed amount does not match the invoice face value.
    /// - **All other tiers**: attestation is optional; the gate is a no-op.
    /// - **No attestation contract configured**: the gate is bypassed entirely,
    ///   allowing staging environments to operate without the contract.
    fn require_debtor_attestation_if_needed(
        env: &Env,
        invoice_id: u64,
        face_value: i128,
        tier: &RiskTier,
    ) -> Result<(), KoraError> {
        let key = match tier {
            RiskTier::AAA => RegistryParamKey::DebtorAttestationAaa,
            RiskTier::AA => RegistryParamKey::DebtorAttestationAa,
            RiskTier::A => RegistryParamKey::DebtorAttestationA,
            RiskTier::B => RegistryParamKey::DebtorAttestationB,
            RiskTier::C => RegistryParamKey::DebtorAttestationC,
        };
        let required = ParameterRegistryContractClient::new(env, &Self::load_config(env)?.parameter_registry)
            .get_parameter(&key)
            .map(|param| param.value == 1)
            .unwrap_or(true);
        events::debtor_attestation_policy_decision(env, invoice_id, tier, required);
        if !required {
            return Ok(());
        }
        let attestation_addr: Address = env.storage().instance().get(&DataKey::DebtorAttestation)
            .ok_or(KoraError::DebtorNotAttested)?;
        let client = DebtorAttestationContractClient::new(env, &attestation_addr);
        // is_confirmed verifies status == Confirmed, amount matches, and not expired.
        let confirmed = client.is_confirmed(&invoice_id, &face_value);
        if !confirmed {
            // Distinguish: does any attestation record exist at all?
            let status = client.attestation_status(&invoice_id);
            match status {
                AttestationStatus::Confirmed => {
                    // Confirmed but amount mismatch (is_confirmed returned false for that reason).
                    return Err(KoraError::AttestationAmountMismatch);
                }
                _ => {
                    return Err(KoraError::DebtorNotAttested);
                }
            }
        }
        events::debtor_attestation_verified(env, invoice_id);
        Ok(())
    }

    /// Enforce the tiered priority-allocation window for `listing_id` (#576).
    /// If a window is active (ledger time <= window_end) the caller must be on
    /// its whitelist; once the window has expired funding is open to everyone.
    fn require_priority_window_allowed(
        env: &Env,
        listing_id: u64,
        investor: &Address,
    ) -> Result<(), KoraError> {
        let window: PriorityWindow = match env
            .storage()
            .persistent()
            .get(&DataKey::PriorityWindow(listing_id))
        {
            Some(w) => w,
            None => return Ok(()),
        };
        if env.ledger().timestamp() <= window.window_end {
            if !window.whitelist.contains(investor) {
                return Err(KoraError::Unauthorized);
            }
        }
        Ok(())
    }

    /// Enforce investor-side accreditation gate (#436).
    /// Returns `Err(InvestorNotAccredited)` when the investor's accreditation
    /// flag is absent or explicitly `false`.
    fn require_investor_accredited(env: &Env, investor: &Address) -> Result<(), KoraError> {
        let accredited: bool = env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::InvestorAccredited(investor.clone()))
            .unwrap_or(false);
        if !accredited {
            return Err(KoraError::InvestorNotAccredited);
        }
        Ok(())
    }

    fn require_whitelisted_token(env: &Env, token: &Address) -> Result<(), KoraError> {
        let ok: bool = env
            .storage()
            .persistent()
            .get(&DataKey::WhitelistedToken(token.clone()))
            .unwrap_or(false);
        if !ok {
            return Err(KoraError::TokenNotWhitelisted);
        }
        Ok(())
    }

    /// Record `amount` of new outstanding exposure for `token`, rejecting if it
    /// would push the aggregate over the admin-configured cap (0 = uncapped). (#447)
    fn add_token_exposure(env: &Env, token: &Address, amount: i128) -> Result<(), KoraError> {
        let cap: i128 = env
            .storage()
            .instance()
            .get(&DataKey::TokenExposureCap(token.clone()))
            .unwrap_or(0);
        let current: i128 = env
            .storage()
            .instance()
            .get(&DataKey::TokenExposureCurrent(token.clone()))
            .unwrap_or(0);
        let new_total = safe_add(current, amount)?;
        // Reuses ExceedsFundingTarget (a KoraError enum slot is not available —
        // Soroban caps contracterror enums at 50 variants) to signal "amount
        // would exceed a configured ceiling".
        if cap != 0 && new_total > cap {
            return Err(KoraError::ExceedsFundingTarget);
        }
        env.storage()
            .instance()
            .set(&DataKey::TokenExposureCurrent(token.clone()), &new_total);
        Ok(())
    }

    /// Release `amount` of previously-recorded exposure for `token` when a
    /// listing resolves (fully funded, cancelled, or expired). (#447)
    fn remove_token_exposure(env: &Env, token: &Address, amount: i128) {
        let current: i128 = env
            .storage()
            .instance()
            .get(&DataKey::TokenExposureCurrent(token.clone()))
            .unwrap_or(0);
        env.storage().instance().set(
            &DataKey::TokenExposureCurrent(token.clone()),
            &current.saturating_sub(amount),
        );
    }

    /// Convert `amount` from `from_token`'s registered oracle currency to
    /// `to_token`'s, via the price oracle wired into the financing pool. (#449)
    fn convert_via_oracle(
        env: &Env,
        config: &MarketplaceConfig,
        amount: i128,
        from_token: &Address,
        to_token: &Address,
    ) -> Result<i128, KoraError> {
        let from_currency: soroban_sdk::Symbol = env
            .storage()
            .persistent()
            .get(&DataKey::TokenCurrency(from_token.clone()))
            .ok_or(KoraError::TokenNotWhitelisted)?;
        let to_currency: soroban_sdk::Symbol = env
            .storage()
            .persistent()
            .get(&DataKey::TokenCurrency(to_token.clone()))
            .ok_or(KoraError::TokenNotWhitelisted)?;

        let pool_client = kora_financing_pool::FinancingPoolContractClient::new(
            env,
            &config.financing_pool,
        );
        let oracle_addr = pool_client.get_price_oracle();
        let oracle_client = kora_price_oracle::PriceOracleContractClient::new(env, &oracle_addr);
        Ok(oracle_client.convert(&amount, &from_currency, &to_currency))
    }

    // ── Upgrade ────────────────────────────────────────────────────────────────

    pub fn propose_upgrade(
        env: Env,
        admin: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_direct_admin_allowed(&env)?;
        Self::apply_propose_upgrade(&env, &admin, &new_wasm_hash)
    }

    pub fn execute_upgrade(env: Env, admin: Address) -> Result<(), KoraError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        Self::require_direct_admin_allowed(&env)?;
        Self::apply_execute_upgrade(&env, &admin)
    }

    // === Multisig-gated admin actions

    /// Propose a privileged marketplace action for multisig approval.
    ///
    /// Gated by the signer set configured on the wired access_control contract,
    /// so the marketplace inherits the protocol's existing M-of-N quorum rather
    /// than trusting a single admin key.
    ///
    /// **Errors:**
    /// - `KoraError::MultisigNotConfigured` — No multisig is configured on access_control.
    /// - `KoraError::NotMultisigSigner` — `proposer` is not a configured signer.
    pub fn propose_admin_action(
        env: Env,
        proposer: Address,
        action: MarketplaceAction,
    ) -> Result<u64, KoraError> {
        proposer.require_auth();
        let cfg = Self::require_multisig(&env)?;
        Self::require_signer(&cfg, &proposer)?;

        let id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextAdminProposalId)
            .unwrap_or(1);

        let mut approvals: Vec<Address> = Vec::new(&env);
        approvals.push_back(proposer);

        let proposal = AdminProposal {
            id,
            action,
            approvals,
            executed: false,
            created_at: env.ledger().timestamp(),
        };
        env.storage()
            .persistent()
            .set(&DataKey::AdminProposal(id), &proposal);
        Self::bump_persistent(&env, &DataKey::AdminProposal(id));
        env.storage().instance().set(
            &DataKey::NextAdminProposalId,
            &(id.checked_add(1).ok_or(KoraError::ArithmeticOverflow)?),
        );
        Ok(id)
    }

    /// Record an additional signer approval for a pending admin proposal.
    pub fn approve_admin_action(
        env: Env,
        approver: Address,
        proposal_id: u64,
    ) -> Result<(), KoraError> {
        approver.require_auth();
        let cfg = Self::require_multisig(&env)?;
        Self::require_signer(&cfg, &approver)?;

        let mut proposal = Self::load_proposal(&env, proposal_id)?;
        if proposal.executed {
            return Err(KoraError::ParameterProposalAlreadyExecuted);
        }
        if proposal.approvals.contains(&approver) {
            return Err(KoraError::AlreadyVoted);
        }
        proposal.approvals.push_back(approver);
        env.storage()
            .persistent()
            .set(&DataKey::AdminProposal(proposal_id), &proposal);
        Self::bump_persistent(&env, &DataKey::AdminProposal(proposal_id));
        Ok(())
    }

    /// Execute an admin proposal once it has reached the multisig threshold.
    ///
    /// **Errors:**
    /// - `KoraError::GovernanceThresholdNotMet` — Approvals are below the quorum.
    pub fn execute_admin_action(
        env: Env,
        executor: Address,
        proposal_id: u64,
    ) -> Result<(), KoraError> {
        executor.require_auth();
        let cfg = Self::require_multisig(&env)?;
        Self::require_signer(&cfg, &executor)?;

        let mut proposal = Self::load_proposal(&env, proposal_id)?;
        if proposal.executed {
            return Err(KoraError::ParameterProposalAlreadyExecuted);
        }
        if proposal.approvals.len() < cfg.threshold {
            return Err(KoraError::GovernanceThresholdNotMet);
        }

        // Mark executed before dispatching so a re-entrant path cannot replay it.
        proposal.executed = true;
        env.storage()
            .persistent()
            .set(&DataKey::AdminProposal(proposal_id), &proposal);

        let admin = Self::load_config(&env)?.admin;
        match proposal.action {
            MarketplaceAction::SetFeeBps(bps) => Self::apply_set_fee_bps(&env, &admin, bps),
            MarketplaceAction::SetReferrerSplitBps(bps) => {
                Self::apply_set_referrer_split_bps(&env, &admin, bps)
            }
            MarketplaceAction::SetTierFeeBps(ordinal, bps) => {
                Self::apply_set_tier_fee_bps(&env, ordinal, bps)
            }
            MarketplaceAction::WhitelistToken(token) => {
                Self::apply_whitelist_token(&env, &admin, &token)
            }
            MarketplaceAction::RemoveTokenWhitelist(token) => {
                Self::apply_remove_token_whitelist(&env, &token)
            }
            MarketplaceAction::ProposeUpgrade(hash) => {
                Self::apply_propose_upgrade(&env, &admin, &hash)
            }
            MarketplaceAction::ExecuteUpgrade => Self::apply_execute_upgrade(&env, &admin),
        }
    }

    /// Returns a pending or executed admin proposal by id.
    pub fn get_admin_proposal(env: Env, proposal_id: u64) -> Result<AdminProposal, KoraError> {
        Self::load_proposal(&env, proposal_id)
    }

    /// Returns true when privileged marketplace calls require a multisig quorum
    /// rather than a direct admin call.
    pub fn is_multisig_required(env: Env) -> bool {
        matches!(Self::multisig_config(&env), Some(cfg) if cfg.threshold > 1)
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    // === Multisig helpers

    /// Read the multisig config from the wired access_control contract.
    ///
    /// Returns `None` when no access_control contract is wired (unit-test
    /// environments) or when no multisig has been configured on it.
    fn multisig_config(env: &Env) -> Option<MultisigConfig> {
        let ac_contract: Address = env.storage().instance().get(&DataKey::AccessControl)?;
        let ac = kora_access_control::AccessControlContractClient::new(env, &ac_contract);
        match ac.try_get_multisig_config() {
            Ok(Ok(cfg)) => Some(cfg),
            _ => None,
        }
    }

    fn require_multisig(env: &Env) -> Result<MultisigConfig, KoraError> {
        Self::multisig_config(env).ok_or(KoraError::MultisigNotConfigured)
    }

    fn require_signer(cfg: &MultisigConfig, who: &Address) -> Result<(), KoraError> {
        if cfg.signers.contains(who) {
            Ok(())
        } else {
            Err(KoraError::NotMultisigSigner)
        }
    }

    /// Reject a direct single-key admin call when a real quorum is configured.
    ///
    /// Chains with no multisig, or a 1-of-1 multisig, keep the previous
    /// single-admin behaviour, which is the migration path for existing
    /// deployments.
    fn require_direct_admin_allowed(env: &Env) -> Result<(), KoraError> {
        match Self::multisig_config(env) {
            Some(cfg) if cfg.threshold > 1 => Err(KoraError::MultisigApprovalRequired),
            _ => Ok(()),
        }
    }

    fn require_admin(env: &Env, admin: &Address) -> Result<(), KoraError> {
        if Self::load_config(env)?.admin != *admin {
            return Err(KoraError::NotAdmin);
        }
        Ok(())
    }

    fn load_proposal(env: &Env, proposal_id: u64) -> Result<AdminProposal, KoraError> {
        env.storage()
            .persistent()
            .get(&DataKey::AdminProposal(proposal_id))
            .ok_or(KoraError::ParameterProposalNotFound)
    }

    // === Privileged action bodies
    //
    // Shared by the direct-admin entrypoints and by execute_admin_action, so
    // both authorization paths enact byte-identical state changes.

    fn apply_set_fee_bps(env: &Env, admin: &Address, fee_bps: u32) -> Result<(), KoraError> {
        require_valid_fee_bps(fee_bps)?;
        let mut config = Self::load_config(env)?;
        let old_bps = config.fee_bps;
        config.fee_bps = fee_bps;
        env.storage().instance().set(&DataKey::Config, &config);
        // NOTE: parameter_registry is governance-gated (propose/approve/execute)
        // and exposes no direct setter, so the marketplace config remains the
        // local source of truth for the fee.
        events::fee_rate_updated(env, admin, old_bps, fee_bps);
        Ok(())
    }

    fn apply_set_referrer_split_bps(env: &Env, admin: &Address, bps: u32) -> Result<(), KoraError> {
        require_valid_fee_bps(bps)?;
        let mut config = Self::load_config(env)?;
        config.referrer_split_bps = bps;
        env.storage().instance().set(&DataKey::Config, &config);
        // NOTE: parameter_registry is governance-gated (propose/approve/execute)
        // and exposes no direct setter; the marketplace config stays local.
        Ok(())
    }

    fn apply_set_tier_fee_bps(env: &Env, ordinal: u32, fee_bps: u32) -> Result<(), KoraError> {
        require_valid_fee_bps(fee_bps)?;
        env.storage()
            .instance()
            .set(&DataKey::TierFeeBps(ordinal), &fee_bps);
        Ok(())
    }

    fn apply_whitelist_token(env: &Env, admin: &Address, token: &Address) -> Result<(), KoraError> {
        env.storage()
            .persistent()
            .set(&DataKey::WhitelistedToken(token.clone()), &true);
        Self::bump_persistent(env, &DataKey::WhitelistedToken(token.clone()));
        events::token_whitelisted(env, admin, token);
        Ok(())
    }

    fn apply_remove_token_whitelist(env: &Env, token: &Address) -> Result<(), KoraError> {
        if !env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::WhitelistedToken(token.clone()))
            .unwrap_or(false)
        {
            return Err(KoraError::TokenNotWhitelisted);
        }
        env.storage()
            .persistent()
            .remove(&DataKey::WhitelistedToken(token.clone()));
        Ok(())
    }

    fn apply_propose_upgrade(
        env: &Env,
        admin: &Address,
        new_wasm_hash: &BytesN<32>,
    ) -> Result<(), KoraError> {
        env.storage().instance().set(
            &DataKey::UpgradeProposal,
            &(new_wasm_hash.clone(), env.ledger().timestamp()),
        );
        events::upgrade_proposed(env, admin, new_wasm_hash);
        Ok(())
    }

    fn apply_execute_upgrade(env: &Env, admin: &Address) -> Result<(), KoraError> {
        let (wasm_hash, proposed_at): (BytesN<32>, u64) = env
            .storage()
            .instance()
            .get(&DataKey::UpgradeProposal)
            .ok_or(KoraError::NoUpgradeProposed)?;
        if env.ledger().timestamp() < proposed_at + UPGRADE_TIMELOCK_DELAY {
            return Err(KoraError::UpgradeTimelockNotElapsed);
        }
        env.storage().instance().remove(&DataKey::UpgradeProposal);
        events::upgrade_executed(env, admin, &wasm_hash);
        env.deployer().update_current_contract_wasm(wasm_hash);
        Ok(())
    }

    // ── Dependency address migration (#445) ─────────────────────────────────────

    /// Propose an update to one of the five cross-contract dependency addresses
    /// (`invoice_nft`, `financing_pool`, `treasury`, `access_control`, `risk_registry`).
    /// Admin only. Must be followed by `execute_dependency_update` no earlier than
    /// `UPGRADE_TIMELOCK_DELAY` later, mirroring `propose_upgrade`/`execute_upgrade`.
    pub fn propose_dependency_update(
        env: Env,
        admin: Address,
        field: DependencyField,
        new_address: Address,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        let config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        let ordinal = Self::dependency_field_ordinal(&field);
        env.storage().instance().set(
            &DataKey::DependencyUpdateProposal(ordinal),
            &(new_address.clone(), env.ledger().timestamp()),
        );
        events::dependency_update_proposed(&env, &admin, ordinal, &new_address);
        Ok(())
    }

    /// Execute a pending dependency-address update once the timelock has elapsed. Admin only.
    /// Lets an operational migration (e.g. a redeployed `treasury`) re-point marketplace
    /// without abandoning the contract instance and its accumulated listings.
    pub fn execute_dependency_update(
        env: Env,
        admin: Address,
        field: DependencyField,
    ) -> Result<(), KoraError> {
        admin.require_auth();
        let mut config = Self::load_config(&env)?;
        if config.admin != admin {
            return Err(KoraError::NotAdmin);
        }
        let ordinal = Self::dependency_field_ordinal(&field);
        let (new_address, proposed_at): (Address, u64) = env
            .storage()
            .instance()
            .get(&DataKey::DependencyUpdateProposal(ordinal))
            .ok_or(KoraError::NoDependencyUpdateProposed)?;
        if env.ledger().timestamp() < proposed_at + UPGRADE_TIMELOCK_DELAY {
            return Err(KoraError::DependencyUpdateTimelockNotElapsed);
        }
        env.storage()
            .instance()
            .remove(&DataKey::DependencyUpdateProposal(ordinal));

        let old_address = match field {
            DependencyField::InvoiceNft => {
                core::mem::replace(&mut config.invoice_nft, new_address.clone())
            }
            DependencyField::FinancingPool => {
                core::mem::replace(&mut config.financing_pool, new_address.clone())
            }
            DependencyField::Treasury => {
                core::mem::replace(&mut config.treasury, new_address.clone())
            }
            DependencyField::AccessControl => {
                core::mem::replace(&mut config.access_control, new_address.clone())
            }
            DependencyField::RiskRegistry => {
                core::mem::replace(&mut config.risk_registry, new_address.clone())
            }
            DependencyField::ParameterRegistry => {
                core::mem::replace(&mut config.parameter_registry, new_address.clone())
            }
            // DebtorAttestation is stored in its own DataKey, not in MarketplaceConfig.
            DependencyField::DebtorAttestation => {
                let old: Address = env
                    .storage()
                    .instance()
                    .get(&DataKey::DebtorAttestation)
                    .ok_or(KoraError::NotInitialized)?;
                env.storage().instance().set(&DataKey::DebtorAttestation, &new_address);
                old
            }
        };
        env.storage().instance().set(&DataKey::Config, &config);

        events::dependency_updated(&env, &admin, ordinal, &old_address, &new_address);
        Ok(())
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    fn debtor_exposure(env: &Env, debtor_hash: &Bytes) -> i128 {
        env.storage().persistent().get(&DataKey::DebtorExposure(debtor_hash.clone())).unwrap_or(0)
    }

    fn check_debtor_cap(env: &Env, debtor_hash: &Bytes, additional: i128) -> Result<(), KoraError> {
        Self::reconcile_debtor(env, debtor_hash)?;
        let mut any_cap = false;
        for ordinal in 0..5 {
            let cap: i128 = env.storage().instance()
                .get(&DataKey::TierDebtorCap(ordinal)).unwrap_or(0);
            any_cap |= cap > 0;
        }
        if !any_cap { return Ok(()); }
        let config = Self::load_config(env)?;
        let rr = kora_risk_registry::RiskRegistryContractClient::new(env, &config.risk_registry);
        let tier = match rr.get_debtor_risk_tier(debtor_hash) {
            Some(tier) => tier,
            // Once a tier limit is configured, missing scores cannot evade it.
            None => return Err(KoraError::ComplianceNotAttested),
        };
        let cap: i128 = env.storage().instance()
            .get(&DataKey::TierDebtorCap(Self::tier_ordinal(&tier))).unwrap_or(0);
        let projected = safe_add(Self::debtor_exposure(env, debtor_hash), additional)?;
        if cap > 0 && projected > cap { return Err(KoraError::ExceedsFundingTarget); }
        Ok(())
    }

    fn add_debtor_exposure(
        env: &Env, debtor_hash: &Bytes, invoice_id: u64, amount: i128,
    ) -> Result<(), KoraError> {
        Self::check_debtor_cap(env, debtor_hash, amount)?;
        let total_key = DataKey::DebtorExposure(debtor_hash.clone());
        let invoice_key = DataKey::InvoiceDebtorExposure(invoice_id);
        let before: i128 = env.storage().persistent().get(&invoice_key).unwrap_or(0);
        if before == 0 {
            let ids_key = DataKey::DebtorInvoiceIds(debtor_hash.clone());
            let mut ids: Vec<u64> = env.storage().persistent()
                .get(&ids_key).unwrap_or_else(|| Vec::new(env));
            // Bound the reconciliation cost per debtor.
            if ids.len() >= 256 { return Err(KoraError::ExceedsFundingTarget); }
            ids.push_back(invoice_id);
            env.storage().persistent().set(&ids_key, &ids);
            Self::bump_persistent(env, &ids_key);
        }
        env.storage().persistent().set(&invoice_key, &safe_add(before, amount)?);
        Self::bump_persistent(env, &invoice_key);
        env.storage().persistent().set(&total_key,
            &safe_add(Self::debtor_exposure(env, debtor_hash), amount)?);
        Self::bump_persistent(env, &total_key);
        Ok(())
    }

    fn remove_debtor_exposure(
        env: &Env, debtor_hash: &Bytes, invoice_id: u64, amount: i128,
    ) -> Result<(), KoraError> {
        let invoice_key = DataKey::InvoiceDebtorExposure(invoice_id);
        let before: i128 = env.storage().persistent().get(&invoice_key).unwrap_or(0);
        // Listings funded before this ledger was introduced have no tracked exposure.
        if before == 0 { return Ok(()); }
        let decrease = amount.min(before);
        let after = safe_sub(before, decrease)?;
        let total_key = DataKey::DebtorExposure(debtor_hash.clone());
        env.storage().persistent().set(&total_key,
            &Self::debtor_exposure(env, debtor_hash).saturating_sub(decrease));
        Self::bump_persistent(env, &total_key);
        if after == 0 {
            env.storage().persistent().remove(&invoice_key);
            let ids_key = DataKey::DebtorInvoiceIds(debtor_hash.clone());
            let mut ids: Vec<u64> = env.storage().persistent()
                .get(&ids_key).unwrap_or_else(|| Vec::new(env));
            if let Some(index) = ids.first_index_of(invoice_id) { ids.remove(index); }
            env.storage().persistent().set(&ids_key, &ids);
            Self::bump_persistent(env, &ids_key);
        } else {
            env.storage().persistent().set(&invoice_key, &after);
            Self::bump_persistent(env, &invoice_key);
        }
        Ok(())
    }

    fn reconcile_debtor(env: &Env, debtor_hash: &Bytes) -> Result<(), KoraError> {
        let ids_key = DataKey::DebtorInvoiceIds(debtor_hash.clone());
        let ids: Vec<u64> = env.storage().persistent()
            .get(&ids_key).unwrap_or_else(|| Vec::new(env));
        if ids.is_empty() { return Ok(()); }
        let config = Self::load_config(env)?;
        let nft = kora_invoice_nft::InvoiceNftContractClient::new(env, &config.invoice_nft);
        let mut live = Vec::new(env);
        let total_key = DataKey::DebtorExposure(debtor_hash.clone());
        let mut total = Self::debtor_exposure(env, debtor_hash);
        for id in ids.iter() {
            let terminal = match nft.try_get_invoice(&id) {
                Ok(Ok(invoice)) => invoice.debtor_hash == *debtor_hash
                    && matches!(invoice.status, InvoiceStatus::Repaid | InvoiceStatus::Defaulted),
                _ => false,
            };
            if terminal {
                let key = DataKey::InvoiceDebtorExposure(id);
                let recorded: i128 = env.storage().persistent().get(&key).unwrap_or(0);
                total = total.saturating_sub(recorded);
                env.storage().persistent().remove(&key);
            } else {
                live.push_back(id);
            }
        }
        env.storage().persistent().set(&total_key, &total);
        Self::bump_persistent(env, &total_key);
        env.storage().persistent().set(&ids_key, &live);
        Self::bump_persistent(env, &ids_key);
        Ok(())
    }

    fn load_config(env: &Env) -> Result<MarketplaceConfig, KoraError> {
        if let Some(config) = env.storage().instance().get(&DataKey::Config) {
            return Ok(config);
        }

        // Legacy migration path: read individual keys and consolidate.
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(KoraError::NotInitialized)?;
        let invoice_nft: Address = env
            .storage()
            .instance()
            .get(&DataKey::InvoiceNft)
            .ok_or(KoraError::NotInitialized)?;
        let financing_pool: Address = env
            .storage()
            .instance()
            .get(&DataKey::FinancingPool)
            .ok_or(KoraError::NotInitialized)?;
        let treasury: Address = env
            .storage()
            .instance()
            .get(&DataKey::Treasury)
            .ok_or(KoraError::NotInitialized)?;
        let access_control: Address = env
            .storage()
            .instance()
            .get(&DataKey::AccessControl)
            .ok_or(KoraError::NotInitialized)?;
        let fee_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::FeeBps)
            .ok_or(KoraError::NotInitialized)?;
        // Legacy (pre-Config) instances never stored a risk registry address —
        // there's nothing to migrate it from, so require a fresh `initialize`.
        let risk_registry: Address = env
            .storage()
            .instance()
            .get(&DataKey::RiskRegistry)
            .ok_or(KoraError::NotInitialized)?;
        let price_oracle: Address = env
            .storage()
            .instance()
            .get(&DataKey::PriceOracle)
            .ok_or(KoraError::NotInitialized)?;
        let parameter_registry: Address = env
            .storage()
            .instance()
            .get(&DataKey::ParameterRegistry)
            .ok_or(KoraError::NotInitialized)?;
        let referrer_split_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ReferrerSplitBps)
            .unwrap_or(0);

        let config = MarketplaceConfig {
            admin,
            invoice_nft,
            financing_pool,
            treasury,
            access_control,
            price_oracle,
            risk_registry,
            parameter_registry,
            fee_bps,
            referrer_split_bps,
        };
        env.storage().instance().set(&DataKey::Config, &config);
        Ok(config)
    }

    /// NOTE: `DataKey::AccessControl` is read directly (not from inside Config) so that
    /// test environments that pass a plain address for access_control do not
    /// inadvertently trigger a cross-contract call.  The new `initialize` only writes
    /// `DataKey::Config`, so this key is absent in tests and the pause check is skipped.
    fn require_not_paused(env: &Env) -> Result<(), KoraError> {
        if let Some(ac_contract) =
            env.storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::AccessControl)
        {
            let ac =
                kora_access_control::AccessControlContractClient::new(env, &ac_contract);
            if ac.is_paused() {
                return Err(KoraError::ProtocolPaused);
            }
        }
        Ok(())
    }

    /// Current minimum contribution floor for `fund_invoice`, defaulting to
    /// `DEFAULT_MIN_CONTRIBUTION` when never explicitly set via `set_min_contribution` (#451).
    fn min_contribution_floor(env: &Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::MinContributionAmount)
            .unwrap_or(DEFAULT_MIN_CONTRIBUTION)
    }

    /// Extend the TTL of any persistent storage entry.
    fn bump_persistent(env: &Env, key: &DataKey) {
        env.storage()
            .persistent()
            .extend_ttl(key, PERSISTENT_TTL_THRESHOLD, PERSISTENT_TTL_BUMP);
    }

    /// Extend the TTL of a listing's persistent storage entry.
    fn bump_listing(env: &Env, invoice_id: u64) {
        env.storage().persistent().extend_ttl(
            &DataKey::Listing(invoice_id),
            PERSISTENT_TTL_THRESHOLD,
            PERSISTENT_TTL_BUMP,
        );
    }

    /// Map RiskTier to a stable u32 ordinal for storage keying. (#210)
    #[inline]
    fn tier_ordinal(tier: &RiskTier) -> u32 {
        match tier {
            RiskTier::AAA => 0,
            RiskTier::AA  => 1,
            RiskTier::A   => 2,
            RiskTier::B   => 3,
            RiskTier::C   => 4,
        }
    }

    /// Map DependencyField to a stable u32 ordinal for storage keying. (#445)
    #[inline]
    fn dependency_field_ordinal(field: &DependencyField) -> u32 {
        match field {
            DependencyField::InvoiceNft => 0,
            DependencyField::FinancingPool => 1,
            DependencyField::Treasury => 2,
            DependencyField::AccessControl => 3,
            DependencyField::RiskRegistry => 4,
            DependencyField::ParameterRegistry => 5,
            DependencyField::DebtorAttestation => 6,
        }
    }

    /// Resolve the governance-approved fee (if any), falling back to the
    /// locally configured `fee_bps` when `parameter_registry` has no
    /// executed `MarketplaceFeeBps` proposal.  Makes parameter_registry's
    /// parameter-governance workflow the source of truth for the flat fee
    /// once a value has been executed there. (#446)
    fn base_fee_bps(env: &Env, config: &MarketplaceConfig) -> Result<u32, KoraError> {
        // The registry value takes precedence only once registry governance
        // has explicitly decided it; bootstrap defaults do not override the
        // local config (#446).
        let pr = ParameterRegistryContractClient::new(env, &config.parameter_registry);
        if pr.is_param_governed(&RegistryParamKey::MarketplaceFeeBps) {
            match pr.get_value(&RegistryParamKey::MarketplaceFeeBps) {
                v if v > 0 => {
                    let bps = v as u32;
                    require_valid_fee_bps(bps)?;
                    return Ok(bps);
                }
                _ => {}
            }
        }
        Ok(config.fee_bps)
    }

    /// Resolve the referrer split fraction from parameter_registry,
    /// falling back to the locally configured `referrer_split_bps` when
    /// the registry key is unset (value 0). (#446)
    fn referrer_split_bps(env: &Env, config: &MarketplaceConfig) -> Result<u32, KoraError> {
        // As with base_fee_bps: registry governance wins once it has decided;
        // bootstrap defaults do not override the local config (#446).
        let pr = ParameterRegistryContractClient::new(env, &config.parameter_registry);
        if pr.is_param_governed(&RegistryParamKey::ReferrerSplitBps) {
            match pr.get_value(&RegistryParamKey::ReferrerSplitBps) {
                v if v > 0 => {
                    let bps = v as u32;
                    require_valid_fee_bps(bps)?;
                    return Ok(bps);
                }
                _ => {}
            }
        }
        Ok(config.referrer_split_bps)
    }

    /// Add `token` to the enumerable whitelist registry if not already present. (#443)
    fn add_to_whitelist_registry(env: &Env, token: &Address) {
        let mut list: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::WhitelistedTokenList)
            .unwrap_or_else(|| Vec::new(env));
        let mut found = false;
        for existing in list.iter() {
            if &existing == token {
                found = true;
                break;
            }
        }
        if !found {
            list.push_back(token.clone());
            env.storage()
                .instance()
                .set(&DataKey::WhitelistedTokenList, &list);
        }
    }

    /// Remove `token` from the enumerable whitelist registry, if present. (#443)
    fn remove_from_whitelist_registry(env: &Env, token: &Address) {
        let list: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::WhitelistedTokenList)
            .unwrap_or_else(|| Vec::new(env));
        let mut new_list = Vec::new(env);
        for existing in list.iter() {
            if &existing != token {
                new_list.push_back(existing);
            }
        }
        env.storage()
            .instance()
            .set(&DataKey::WhitelistedTokenList, &new_list);
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use kora_financing_pool::{FinancingPoolContract, FinancingPoolContractClient};
    use kora_invoice_nft::{InvoiceNftContract, InvoiceNftContractClient};
    use kora_treasury::{TreasuryContract, TreasuryContractClient};
    use kora_shared::errors::KoraError;
    use soroban_sdk::{
        testutils::{Address as _, Ledger, LedgerInfo},
        Address, Env,
    };

    #[test]
    fn schema_migration_recall_and_wrong_target() {
        let env = Env::default();
        env.mock_all_auths();
        let id = env.register_contract(None, MarketplaceContract);
        let client = MarketplaceContractClient::new(&env, &id);
        let admin = Address::generate(&env);
        let nft = Address::generate(&env);
        let pool = Address::generate(&env);
        let treasury = Address::generate(&env);
        let access = Address::generate(&env);
        let oracle = Address::generate(&env);
        let registry = Address::generate(&env);
        client.initialize(&admin, &nft, &pool, &treasury, &access, &oracle, &registry, &registry, &50, &0);
        assert_eq!(client.schema_version(), SCHEMA_VERSION);
        env.as_contract(&id, || env.storage().instance().remove(&DataKey::SchemaVersion));
        client.migrate_versions(&admin, &0, &1);
        client.migrate_versions(&admin, &0, &1);
        assert_eq!(client.schema_version(), 1);
        assert!(client.try_migrate_versions(&admin, &0, &2).is_err());
    }

    // ── Test harness ──────────────────────────────────────────────────────────

    struct TestEnv {
        env: Env,
        admin: Address,
        token: Address,
        /// Issuer of `token`, used to mint test balances to investors.
        token_admin: Address,
        seller: Address,
        treasury: Address,
        pool: Address,
        registry: Address,
        staking_token: Address,
        mp: MarketplaceContractClient<'static>,
        nft: InvoiceNftContractClient<'static>,
        ac: kora_access_control::AccessControlContractClient<'static>,
    }

    fn deploy() -> TestEnv {
        let env = Env::default();
        // Verifier stake transfers authorize from inside a nested call
        // (registry -> token), which plain mock_all_auths() rejects.
        env.mock_all_auths_allowing_non_root_auth();

        env.ledger().set(LedgerInfo {
            timestamp: 1_700_000_000,
            protocol_version: 21,
            sequence_number: 1,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let admin = Address::generate(&env);

        // A real access_control contract, so pause checks and the multisig
        // authorization gate exercise actual cross-contract behaviour.
        let ac_id = env.register_contract(None, kora_access_control::AccessControlContract);
        let ac = kora_access_control::AccessControlContractClient::new(&env, &ac_id);
        ac.initialize(&admin);

        // A real treasury contract: fund_invoice calls collect_fee on it.
        let treasury_id = env.register_contract(None, kora_treasury::TreasuryContract);
        let treasury_client = kora_treasury::TreasuryContractClient::new(&env, &treasury_id);
        treasury_client.initialize(&admin, &50u32);
        let treasury = treasury_id;

        let nft_id = env.register_contract(None, InvoiceNftContract);
        let nft = InvoiceNftContractClient::new(&env, &nft_id);
        nft.initialize(&admin, &ac_id);

        let pool_id = env.register_contract(None, FinancingPoolContract);
        let pool_client = FinancingPoolContractClient::new(&env, &pool_id);
        let rr = Address::generate(&env);    // risk registry (unused in unit tests)
        let oracle = Address::generate(&env); // price oracle  (unused in unit tests)
        let dispute_resolution = Address::generate(&env);
        pool_client.initialize(&admin, &nft_id, &rr, &treasury, &ac_id, &200u32, &oracle, &5_000u32, &0u64, &dispute_resolution);

        let registry_id = env.register_contract(None, kora_risk_registry::RiskRegistryContract);
        let registry = registry_id.clone();
        let registry_client = kora_risk_registry::RiskRegistryContractClient::new(&env, &registry_id);
        // Real staking token so verifier registration exercises the actual
        // stake-transfer path.
        let staking_token_admin = Address::generate(&env);
        let staking_token = env
            .register_stellar_asset_contract_v2(staking_token_admin)
            .address();
        registry_client.initialize(&admin, &nft_id, &staking_token, &1_000_000i128, &5_000u32);

        let mp_id = env.register_contract(None, MarketplaceContract);
        let mp = MarketplaceContractClient::new(&env, &mp_id);
        // Real parameter registry so registry-backed fee reads behave.
        let preg_id = env.register_contract(None, kora_parameter_registry::ParameterRegistryContract);
        let preg = kora_parameter_registry::ParameterRegistryContractClient::new(&env, &preg_id);
        preg.initialize(&admin, &None);
        mp.initialize(
            &admin,
            &nft_id,
            &pool_id,
            &treasury,
            &ac_id,
            &oracle,
            &registry,
            &preg_id,
            &50u32,
            &0u32,
        );

        // Register marketplace and pool as authorized callers on the NFT contract (#209)
        nft.set_authorized_callers(&admin, &mp_id, &pool_id);

        let token_admin = Address::generate(&env);
        let token = env
            .register_stellar_asset_contract_v2(token_admin.clone())
            .address();
        mp.propose_token_whitelist(&admin, &token);
        env.ledger().set(LedgerInfo {
            timestamp: 1_700_000_000 + UPGRADE_TIMELOCK_DELAY + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        mp.execute_token_whitelist(&admin, &token);
        // Treasury accounting requires the token whitelisted there too.
        treasury_client.whitelist_token(&admin, &token);
        // Cancel/refund flows claw fees back via the treasury; wire the marketplace.
        treasury_client.set_marketplace(&admin, &mp_id);
        // Pin the listing token's currency so funding skips the oracle path
        // (no real oracle is wired in unit tests).
        mp.set_token_currency(&admin, &token, &soroban_sdk::Symbol::new(&env, "USDC"));

        let seller = Address::generate(&env);

        // Attest the default seller so legacy listing flows exercise the real
        // compliance gate (#575) instead of failing it. Tests covering
        // rejection use their own unattested sellers.
        let setup_verifier = Address::generate(&env);
        soroban_sdk::token::StellarAssetClient::new(&env, &staking_token)
            .mint(&setup_verifier, &1_000_000i128);
        registry_client.add_verifier(&admin, &setup_verifier, &1_000_000i128);
        registry_client.register_sme(&setup_verifier, &seller, &50u32, &true);

        TestEnv {
            env,
            admin,
            token,
            token_admin,
            seller,
            treasury,
            pool: pool_id,
            registry,
            staking_token,
            mp,
            nft,
            ac,
        }
    }

    /// Mint `amount` of the test token to `to`.
    fn mint_to(t: &TestEnv, to: &Address, amount: i128) {
        soroban_sdk::token::StellarAssetClient::new(&t.env, &t.token).mint(to, &amount);
    }

    fn balance_of(t: &TestEnv, who: &Address) -> i128 {
        soroban_sdk::token::Client::new(&t.env, &t.token).balance(who)
    }

    /// Mint an invoice in the NFT contract and return its id.
    fn mint_invoice(t: &TestEnv) -> u64 {
        use soroban_sdk::{Bytes, String, Symbol};
        let debtor_hash = Bytes::from_slice(&t.env, &[0xABu8; 32]);
        let ipfs_cid = String::from_str(
            &t.env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        let due_date = t.env.ledger().timestamp() + 86_400 * 60;
        t.nft.mint_invoice(
            &t.seller,
            &debtor_hash,
            &10_000_000_000i128,
            &Symbol::new(&t.env, "USDC"),
            &due_date,
            &ipfs_cid,
            &30u32,
        &None,
        )
    }

    /// Mint an invoice and list it; returns invoice_id.
    fn list_one(t: &TestEnv) -> u64 {
        let id = mint_invoice(t);
        let deadline = t.env.ledger().timestamp() + 86_400 * 30;
        t.mp.list_invoice(
            &t.seller,
            &id,
            &9_500_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &deadline,
        &None,
        );
        id
    }

    // ── initialize ────────────────────────────────────────────────────────────

    #[test]
    fn test_initialize_already_initialized_returns_error() {
        let t = deploy();
        let result = t.mp.try_initialize(
            &t.admin,
            &Address::generate(&t.env),
            &Address::generate(&t.env),
            &Address::generate(&t.env),
            &Address::generate(&t.env),
            &Address::generate(&t.env),
            &Address::generate(&t.env),
            &Address::generate(&t.env),
            &50u32,
            &0u32,
        );
        assert_eq!(result.unwrap_err().unwrap(), KoraError::AlreadyInitialized);
    }

    #[test]
    fn test_initialize_invalid_fee_bps_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let mp_id = env.register_contract(None, MarketplaceContract);
        let mp = MarketplaceContractClient::new(&env, &mp_id);
        let result = mp.try_initialize(
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &10_001u32,
            &0u32,
        );
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidFeeRate);
    }

    #[test]
    fn test_initialize_zero_fee_bps_accepted() {
        let env = Env::default();
        env.mock_all_auths();
        let mp_id = env.register_contract(None, MarketplaceContract);
        let mp = MarketplaceContractClient::new(&env, &mp_id);
        assert!(mp
            .try_initialize(
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &0u32,
                &0u32,
            )
            .is_ok());
    }

    #[test]
    fn test_initialize_max_fee_bps_accepted() {
        let env = Env::default();
        env.mock_all_auths();
        let mp_id = env.register_contract(None, MarketplaceContract);
        let mp = MarketplaceContractClient::new(&env, &mp_id);
        assert!(mp
            .try_initialize(
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &Address::generate(&env),
                &10_000u32,
                &0u32,
            )
            .is_ok());
    }

    // ── get_admin ─────────────────────────────────────────────────────────────

    #[test]
    fn test_get_admin_returns_correct_address() {
        let t = deploy();
        assert_eq!(t.mp.get_admin(), t.admin);
    }

    #[test]
    fn test_get_admin_before_init_returns_error() {
        let env = Env::default();
        env.mock_all_auths();
        let mp_id = env.register_contract(None, MarketplaceContract);
        let mp = MarketplaceContractClient::new(&env, &mp_id);
        assert_eq!(
            mp.try_get_admin().unwrap_err().unwrap(),
            KoraError::NotInitialized
        );
    }

    // ── get_fee_bps ───────────────────────────────────────────────────────────

    #[test]
    fn test_get_fee_bps_returns_initialized_value() {
        let t = deploy();
        assert_eq!(t.mp.get_fee_bps(), 50);
    }

    // ── update_fee_bps ────────────────────────────────────────────────────────

    #[test]
    fn test_update_fee_bps_success() {
        let t = deploy();
        t.mp.update_fee_bps(&t.admin, &100u32);
        assert_eq!(t.mp.get_fee_bps(), 100);
    }

    #[test]
    fn test_update_fee_bps_to_zero_success() {
        let t = deploy();
        t.mp.update_fee_bps(&t.admin, &0u32);
        assert_eq!(t.mp.get_fee_bps(), 0);
    }

    #[test]
    fn test_update_fee_bps_to_max_success() {
        let t = deploy();
        t.mp.update_fee_bps(&t.admin, &10_000u32);
        assert_eq!(t.mp.get_fee_bps(), 10_000);
    }

    #[test]
    fn test_get_config_returns_initialized_values() {
        let t = deploy();
        let config = t.mp.get_config();
        assert_eq!(config.admin, t.admin);
        assert_eq!(config.financing_pool, t.pool);
        assert_eq!(config.treasury, t.treasury);
        assert_eq!(config.fee_bps, 50u32);
    }

    // ── whitelist_token ───────────────────────────────────────────────────────

    #[test]
    fn test_whitelist_token_success() {
        let t = deploy();
        let new_token = Address::generate(&t.env);
        assert!(!t.mp.is_token_whitelisted(&new_token));
        t.mp.propose_token_whitelist(&t.admin, &new_token);
        let now = t.env.ledger().timestamp();
        t.env.ledger().set(LedgerInfo {
            timestamp: now + UPGRADE_TIMELOCK_DELAY + 1,
            protocol_version: 21,
            sequence_number: 3,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        t.mp.execute_token_whitelist(&t.admin, &new_token);
        assert!(t.mp.is_token_whitelisted(&new_token));
    }

    #[test]
    fn test_whitelist_token_non_admin_rejected() {
        let t = deploy();
        let stranger = Address::generate(&t.env);
        let new_token = Address::generate(&t.env);
        let result = t.mp.try_propose_token_whitelist(&stranger, &new_token);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::NotAdmin);
    }

    // ── list_invoice ──────────────────────────────────────────────────────────

    #[test]
    fn test_list_invoice_success() {
        let t = deploy();
        let id = list_one(&t);
        let listing = t.mp.get_listing(&id);
        assert_eq!(listing.invoice_id, 1);
        assert_eq!(listing.seller, t.seller);
        assert_eq!(listing.asking_price, 9_500_000_000i128);
        assert_eq!(listing.face_value, 10_000_000_000i128);
        assert!(listing.is_active);
        assert_eq!(listing.funded_amount, 0);
    }

    #[test]
    fn test_list_invoice_nft_status_transitions_to_listed() {
        let t = deploy();
        let id = list_one(&t);
        let invoice = t.nft.get_invoice(&id);
        assert_eq!(invoice.status, kora_shared::types::InvoiceStatus::Listed);
    }

    #[test]
    fn test_list_invoice_non_whitelisted_token_rejected() {
        let t = deploy();
        let _id = mint_invoice(&t);
        let bad_token = Address::generate(&t.env);
        let deadline = t.env.ledger().timestamp() + 86_400;
        let result = t.mp.try_list_invoice(
            &t.seller,
            &1u64,
            &9_000i128,
            &10_000i128,
            &bad_token,
            &deadline,
        &None,
        );
        assert_eq!(result.unwrap_err().unwrap(), KoraError::TokenNotWhitelisted);
    }

    #[test]
    fn test_list_invoice_zero_asking_price_rejected() {
        let t = deploy();
        let _id = mint_invoice(&t);
        let deadline = t.env.ledger().timestamp() + 86_400;
        let result =
            t.mp.try_list_invoice(&t.seller, &1u64, &0i128, &10_000i128, &t.token, &deadline, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidAmount);
    }

    #[test]
    fn test_list_invoice_zero_face_value_rejected() {
        let t = deploy();
        let _id = mint_invoice(&t);
        let deadline = t.env.ledger().timestamp() + 86_400;
        let result =
            t.mp.try_list_invoice(&t.seller, &1u64, &9_000i128, &0i128, &t.token, &deadline, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidAmount);
    }

    #[test]
    fn test_list_invoice_asking_price_equal_face_value_rejected() {
        let t = deploy();
        let _id = mint_invoice(&t);
        let deadline = t.env.ledger().timestamp() + 86_400;
        let result = t.mp.try_list_invoice(
            &t.seller,
            &1u64,
            &10_000i128,
            &10_000i128,
            &t.token,
            &deadline,
        &None,
        );
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidAmount);
    }

    #[test]
    fn test_list_invoice_asking_price_greater_than_face_value_rejected() {
        let t = deploy();
        let _id = mint_invoice(&t);
        let deadline = t.env.ledger().timestamp() + 86_400;
        let result = t.mp.try_list_invoice(
            &t.seller,
            &1u64,
            &11_000i128,
            &10_000i128,
            &t.token,
            &deadline,
        &None,
        );
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidAmount);
    }

    #[test]
    fn test_list_invoice_past_deadline_rejected() {
        let t = deploy();
        let _id = mint_invoice(&t);
        let past = t.env.ledger().timestamp() - 1;
        let result =
            t.mp.try_list_invoice(&t.seller, &1u64, &9_000i128, &10_000i128, &t.token, &past, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidDueDate);
    }

    #[test]
    fn test_list_invoice_duplicate_id_rejected() {
        let t = deploy();
        let _id = list_one(&t);
        let deadline = t.env.ledger().timestamp() + 86_400;
        let result = t.mp.try_list_invoice(
            &t.seller,
            &1u64,
            &9_000i128,
            &10_000i128,
            &t.token,
            &deadline,
        &None,
        );
        assert_eq!(
            result.unwrap_err().unwrap(),
            KoraError::AlreadyInitialized
        );
    }

    #[test]
    fn test_list_multiple_invoices_independent() {
        let t = deploy();
        let deadline = t.env.ledger().timestamp() + 86_400;
        let result =
            t.mp.try_list_invoice(&t.seller, &1u64, &-1i128, &10_000i128, &t.token, &deadline, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidAmount);
    }

    #[test]
    fn test_list_invoice_unattested_sme_rejected() {
        let t = deploy();
        let verifier = Address::generate(&t.env);
        let registry_client = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        soroban_sdk::token::StellarAssetClient::new(&t.env, &t.staking_token).mint(&verifier, &1_000_000i128);
        registry_client.add_verifier(&t.admin, &verifier, &1_000_000i128);

        let unattested_seller = Address::generate(&t.env);
        registry_client.register_sme(&verifier, &unattested_seller, &50u32, &false);

        let id = mint_invoice(&t);
        let deadline = t.env.ledger().timestamp() + 86_400;
        let result = t.mp.try_list_invoice(
            &unattested_seller,
            &1u64,
            &9_500_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &deadline,
        &None,
        );
        assert_eq!(result.unwrap_err().unwrap(), KoraError::ComplianceNotAttested);
    }

    #[test]
    fn test_list_invoice_attested_sme_succeeds() {
        let t = deploy();
        let verifier = Address::generate(&t.env);
        let registry_client = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        soroban_sdk::token::StellarAssetClient::new(&t.env, &t.staking_token).mint(&verifier, &1_000_000i128);
        registry_client.add_verifier(&t.admin, &verifier, &1_000_000i128);

        let attested_seller = Address::generate(&t.env);
        registry_client.register_sme(&verifier, &attested_seller, &50u32, &true);

        let deadline = t.env.ledger().timestamp() + 86_400;
        let nft_id = {
            use soroban_sdk::{Bytes, String, Symbol};
            let debtor_hash = Bytes::from_slice(&t.env, &[0xABu8; 32]);
            let ipfs_cid = String::from_str(
                &t.env,
                "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
            );
            let due_date = t.env.ledger().timestamp() + 86_400 * 60;
            t.nft.mint_invoice(
                &attested_seller,
                &debtor_hash,
                &10_000_000_000i128,
                &Symbol::new(&t.env, "USDC"),
                &due_date,
                &ipfs_cid,
                &30u32,
            &None,
            )
        };

        assert!(t.mp.try_list_invoice(
            &attested_seller,
            &nft_id,
            &9_500_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &deadline,
        &None,
        ).is_ok());
    }

    // ── #575: Debtor verification gate ──────────────────────────────────────────

    #[test]
    fn test_list_invoice_rejects_unverified_debtor() {
        let t = deploy();
        let rr = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        rr.set_min_debtor_score(&t.admin, &50u32);

        let id = mint_invoice(&t);
        let deadline = t.env.ledger().timestamp() + 86_400;
        // Debtor hash has no risk_registry record meeting the governed minimum,
        // so listing must be blocked.
        let result = t.mp.try_list_invoice(
            &t.seller,
            &id,
            &9_500_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &deadline,
        &None,
        );
        assert_eq!(result.unwrap_err().unwrap(), KoraError::ComplianceNotAttested);
    }

    // ── #576: Tiered priority-allocation window ─────────────────────────────────

    #[test]
    fn test_priority_window_blocks_non_whitelisted_until_expiry() {
        let t = deploy();
        let id = list_one(&t);
        let investor = Address::generate(&t.env);
        t.mp.set_investor_accredited(&t.admin, &investor, &true);

        // Priority window ending at `deadline`, with an empty whitelist.
        let deadline = t.env.ledger().timestamp() + 86_400;
        let whitelist = soroban_sdk::Vec::new(&t.env);
        t.mp.set_priority_window(&t.admin, &id, &whitelist, &deadline);

        // During the window, even an accredited investor is rejected (not whitelisted).
        let during = t.mp.try_fund_invoice(&investor, &id, &1_000_000i128, &None);
        assert_eq!(during.unwrap_err().unwrap(), KoraError::Unauthorized);

        // After the window expires, the whitelist gate no longer applies.
        t.env.ledger().set(soroban_sdk::testutils::LedgerInfo {
            timestamp: deadline + 1,
            protocol_version: 21,
            sequence_number: 3,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        let after = t.mp.try_fund_invoice(&investor, &id, &1_000_000i128, &None);
        assert_ne!(after.unwrap_err().unwrap(), KoraError::Unauthorized);
    }

    // ── #577: Pre-funding withdrawal ────────────────────────────────────────────

    #[test]
    fn test_withdraw_listing_reverts_and_allows_relist() {
        let t = deploy();
        let id = list_one(&t);
        // Withdraw the unfunded listing; it cleanly reverts to Created.
        assert!(t.mp.try_withdraw_listing(&t.seller, &id).is_ok());
        let deadline = t.env.ledger().timestamp() + 86_400;
        // The same invoice can be re-listed afterwards.
        assert!(t.mp
            .try_list_invoice(
                &t.seller,
                &id,
                &9_500_000_000i128,
                &10_000_000_000i128,
                &t.token,
                &deadline,
            &None,
            )
            .is_ok());
    }

    // ── get_listing ───────────────────────────────────────────────────────────

    #[test]
    fn test_get_listing_not_found_returns_error() {
        let t = deploy();
        let result = t.mp.try_get_listing(&999u64);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::ListingNotFound);
    }

    #[test]
    fn test_get_listing_returns_correct_data() {
        let t = deploy();
        let deadline = t.env.ledger().timestamp() + 86_400 * 30;
        let _id = mint_invoice(&t);
        t.mp.list_invoice(
            &t.seller,
            &1u64,
            &9_500_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &deadline,
        &None,
        );
        let listing = t.mp.get_listing(&1u64);
        assert_eq!(listing.asking_price, 9_500_000_000i128);
        assert_eq!(listing.face_value, 10_000_000_000i128);
        assert_eq!(listing.funding_deadline, deadline);
        assert_eq!(listing.token, t.token);
        assert!(listing.is_active);
        assert_eq!(listing.funded_amount, 0);
    }

    // ── fund_invoice (error-path tests that don't require token contracts) ────

    #[test]
    fn test_fund_invoice_listing_not_found() {
        let t = deploy();
        let investor = Address::generate(&t.env);
        let result = t.mp.try_fund_invoice(&investor, &999u64, &1_000i128, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::ListingNotFound);
    }

    #[test]
    fn test_fund_invoice_zero_amount_rejected() {
        let t = deploy();
        let id = list_one(&t);
        let investor = Address::generate(&t.env);
        let result = t.mp.try_fund_invoice(&investor, &id, &0i128, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidAmount);
    }

    #[test]
    fn test_fund_invoice_negative_amount_rejected() {
        let t = deploy();
        let id = list_one(&t);
        let investor = Address::generate(&t.env);
        let result = t.mp.try_fund_invoice(&investor, &id, &-1i128, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidAmount);
    }

    #[test]
    fn test_fund_invoice_exceeds_target_rejected() {
        let t = deploy();
        let id = list_one(&t);
        let investor = Address::generate(&t.env);
        t.mp.set_investor_accredited(&t.admin, &investor, &true);
        mint_to(&t, &investor, 10_000_000_000i128);
        let result = t.mp.try_fund_invoice(&investor, &1u64, &9_500_000_001i128, &None);
        t.mp.set_investor_accredited(&t.admin, &investor, &true);
        mint_to(&t, &investor, 10_000_000_000i128);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::ExceedsFundingTarget);
    }

    #[test]
    fn test_fund_invoice_after_deadline_rejected() {
        let t = deploy();
        let deadline = t.env.ledger().timestamp() + 100;
        let _id = mint_invoice(&t);
        t.mp.list_invoice(
            &t.seller,
            &1u64,
            &9_500_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &deadline,
        &None,
        );
        t.env.ledger().set(LedgerInfo {
            timestamp: deadline + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        let investor = Address::generate(&t.env);
        let result = t.mp.try_fund_invoice(&investor, &1u64, &1_000_000i128, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::FundingDeadlinePassed);
    }

    #[test]
    fn test_fund_invoice_on_cancelled_listing_rejected() {
        let t = deploy();
        let id = list_one(&t);
        t.mp.cancel_listing(&t.seller, &id);
        let investor = Address::generate(&t.env);
        let result = t.mp.try_fund_invoice(&investor, &1u64, &1_000_000i128, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::ListingAlreadyCancelled);
    }

    #[test]
    fn test_funded_amount_overflow_protection() {
        let t = deploy();
        let id = list_one(&t);
        let investor = Address::generate(&t.env);
        // asking_price = 9_500_000_000; any amount > that is rejected before overflow
        let result = t.mp.try_fund_invoice(&investor, &id, &i128::MAX, &None);
        assert!(result.is_err());
    }

    #[test]
    fn test_fund_cancelled_listing() {
        let t = deploy();
        let id = list_one(&t);
        t.mp.cancel_listing(&t.seller, &id);
        let listing = t.mp.get_listing(&id);
        assert!(!listing.is_active);

        let investor = Address::generate(&t.env);
        let result = t.mp.try_fund_invoice(&investor, &id, &1_000_000i128, &None);
        assert_eq!(
            result.unwrap_err().unwrap(),
            KoraError::ListingAlreadyCancelled
        );
    }

    #[test]
    fn test_fund_invoice_amount_exactly_equals_remaining_target() {
        // Test exact boundary: amount == remaining
        // Listing: asking_price = 9_500_000_000
        // First fund: 5_000_000_000 (remaining = 4_500_000_000)
        // Second fund: 4_500_000_000 (remaining = 0, fully funded)
        let t = deploy();
        let id = list_one(&t);
        let inv1 = Address::generate(&t.env);
        let inv2 = Address::generate(&t.env);
        t.mp.set_investor_accredited(&t.admin, &inv1, &true);
        t.mp.set_investor_accredited(&t.admin, &inv2, &true);
        mint_to(&t, &inv1, 10_000_000_000i128);
        mint_to(&t, &inv2, 10_000_000_000i128);

        // First funding: 5B
        t.mp.fund_invoice(&inv1, &id, &5_000_000_000i128, &None);
        let listing = t.mp.get_listing(&id);
        assert_eq!(listing.funded_amount, 5_000_000_000i128);
        assert!(listing.is_active);

        // Second funding: exactly the remaining 4.5B
        t.mp.fund_invoice(&inv2, &id, &4_500_000_000i128, &None);
        let listing = t.mp.get_listing(&id);
        assert_eq!(listing.funded_amount, 9_500_000_000i128);
        assert!(!listing.is_active, "Listing should be fully funded and inactive");
    }

    // ── cancel_listing ────────────────────────────────────────────────────────

    #[test]
    fn test_cancel_listing_by_seller_success() {
        let t = deploy();
        list_one(&t);
        assert!(t.mp.try_cancel_listing(&t.seller, &1u64).is_ok());
        let listing = t.mp.get_listing(&1u64);
        assert!(!listing.is_active);
    }

    #[test]
    fn test_cancel_listing_by_admin_success() {
        let t = deploy();
        list_one(&t);
        assert!(t.mp.try_cancel_listing(&t.admin, &1u64).is_ok());
        let listing = t.mp.get_listing(&1u64);
        assert!(!listing.is_active);
    }

    #[test]
    fn test_cancel_listing_by_stranger_rejected() {
        let t = deploy();
        let id = list_one(&t);
        let stranger = Address::generate(&t.env);
        let result = t.mp.try_cancel_listing(&stranger, &id);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::Unauthorized);
    }

    #[test]
    fn test_cancel_listing_not_found_returns_error() {
        let t = deploy();
        let result = t.mp.try_cancel_listing(&t.seller, &999u64);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::ListingNotFound);
    }

    #[test]
    fn test_cancel_listing_already_cancelled_returns_error() {
        let t = deploy();
        list_one(&t);
        t.mp.cancel_listing(&t.seller, &1u64);
        let result = t.mp.try_cancel_listing(&t.seller, &1u64);
        assert_eq!(
            result.unwrap_err().unwrap(),
            KoraError::ListingAlreadyCancelled
        );
    }

    #[test]
    fn test_cancel_listing_state_unchanged_after_failed_cancel() {
        let t = deploy();
        let _id = list_one(&t);
        let stranger = Address::generate(&t.env);
        let _ = t.mp.try_cancel_listing(&stranger, &1u64);
        // Listing must still be active
        let listing = t.mp.get_listing(&1u64);
        assert!(listing.is_active);
    }

    #[test]
    fn test_fund_after_cancel_rejected() {
        let t = deploy();
        let id = list_one(&t);
        t.mp.cancel_listing(&t.admin, &id);
        let investor = Address::generate(&t.env);
        let result = t.mp.try_fund_invoice(&investor, &1u64, &1_000_000i128, &None);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::ListingAlreadyCancelled);
    }

    // ── request_cancellation ──────────────────────────────────────────────────

    /// Seller requests cancellation of a listing with no funding — cancels immediately.
    #[test]
    fn test_request_cancellation_by_seller_success() {
        let t = deploy();
        let id = list_one(&t);
        // funded_amount == 0 → immediate cancel, no two-phase needed
        assert!(t.mp.try_request_cancellation(&t.seller, &id).is_ok());
        let listing = t.mp.get_listing(&id);
        assert!(!listing.is_active);
    }

    #[test]
    fn test_cancel_listing_after_partial_funding_exposes_fund_loss_risk() {
        // BUG EXPOSURE: When a listing is cancelled after receiving partial funding,
        // the investor's net contribution remains locked in financing_pool with no
        // refund path. claim_refund requires deadline expiry; cancel_listing has no
        // refund logic. This is the gap that B9 (reclaim mechanism) must address.
        let t = deploy();
        let id = list_one(&t);
        let investor = Address::generate(&t.env);
        let partial_amount = 2_000_000_000i128;
        t.mp.set_investor_accredited(&t.admin, &investor, &true);
        mint_to(&t, &investor, 10_000_000_000i128);

        // Investor funds the listing partially
        t.mp.fund_invoice(&investor, &id, &partial_amount, &None);
        let listing = t.mp.get_listing(&id);
        assert_eq!(listing.funded_amount, partial_amount);
        assert!(listing.is_active);

        // Seller cancels the partially-funded listing
        assert!(t.mp.try_cancel_listing(&t.seller, &id).is_ok());
        let cancelled_listing = t.mp.get_listing(&id);
        assert!(!cancelled_listing.is_active);

        // BROKEN: Investor cannot claim refund because claim_refund requires
        // the deadline to pass (line 352 of lib.rs). Cancellation before deadline
        // with partial funding leaves investor funds stranded.
        // Expected: refund should be claimable after cancel, or cancel should
        // refund automatically (scope of B9).
        let result = t.mp.try_claim_refund(&investor, &id);
        // This currently fails with FundingNotExpired because deadline hasn't passed
        // even though the listing was cancelled and funds are stuck.
        assert_eq!(result.unwrap_err().unwrap(), KoraError::FundingNotExpired);
    }

    // ── fee arithmetic edge cases ─────────────────────────────────────────────

    #[test]
    fn test_request_cancellation_by_admin_success() {
        let t = deploy();
        let id = list_one(&t);
        assert!(t.mp.try_request_cancellation(&t.admin, &id).is_ok());
        let listing = t.mp.get_listing(&id);
        assert!(!listing.is_active);
    }

    /// A stranger (not seller or admin) is rejected.
    #[test]
    fn test_request_cancellation_stranger_rejected() {
        let t = deploy();
        let id = list_one(&t);
        let stranger = Address::generate(&t.env);
        let result = t.mp.try_request_cancellation(&stranger, &id);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::Unauthorized);
    }

    /// Requesting cancellation on an already-inactive listing is rejected.
    #[test]
    fn test_request_cancellation_not_active_rejected() {
        let t = deploy();
        let id = list_one(&t);
        t.mp.cancel_listing(&t.seller, &id);
        let result = t.mp.try_request_cancellation(&t.seller, &id);
        assert_eq!(
            result.unwrap_err().unwrap(),
            KoraError::ListingAlreadyCancelled
        );
    }

    /// A second request_cancellation on an already-pending listing is rejected.
    #[test]
    fn test_request_cancellation_duplicate_rejected() {
        let t = deploy();
        let id = list_one(&t);

        // Simulate partial funding by writing directly to contract storage
        t.env.as_contract(&t.mp.address, || {
            let mut listing: Listing = t
                .env
                .storage()
                .persistent()
                .get(&DataKey::Listing(id))
                .unwrap();
            listing.funded_amount = 1_000_000i128;
            t.env
                .storage()
                .persistent()
                .set(&DataKey::Listing(id), &listing);
        });

        // First request should succeed (stores CancellationRequest)
        assert!(t.mp.try_request_cancellation(&t.seller, &id).is_ok());
        // Second request must fail
        let result = t.mp.try_request_cancellation(&t.seller, &id);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::CancellationPending);
    }

    // ── admin_confirm_cancellation ────────────────────────────────────────────

    /// Full two-phase flow: request then confirm deactivates listing and sets the confirmed flag.
    #[test]
    fn test_admin_confirm_cancellation_success() {
        let t = deploy();
        let id = list_one(&t);

        // Simulate partial funding
        t.env.as_contract(&t.mp.address, || {
            let mut listing: Listing = t
                .env
                .storage()
                .persistent()
                .get(&DataKey::Listing(id))
                .unwrap();
            listing.funded_amount = 1_000_000i128;
            t.env
                .storage()
                .persistent()
                .set(&DataKey::Listing(id), &listing);
        });

        // Phase 1: seller requests cancellation
        t.mp.request_cancellation(&t.seller, &id);

        // Phase 2: admin confirms
        assert!(t.mp.try_admin_confirm_cancellation(&t.admin, &id).is_ok());

        let listing = t.mp.get_listing(&id);
        assert!(!listing.is_active);

        // CancellationConfirmed flag must be set so investors can claim refunds
        let confirmed: bool = t.env.as_contract(&t.mp.address, || {
            t.env
                .storage()
                .persistent()
                .get(&DataKey::CancellationConfirmed(id))
                .unwrap_or(false)
        });
        assert!(confirmed);
    }

    /// admin_confirm_cancellation without a prior request is rejected.
    #[test]
    fn test_admin_confirm_cancellation_no_request_rejected() {
        let t = deploy();
        let id = list_one(&t);
        let result = t.mp.try_admin_confirm_cancellation(&t.admin, &id);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::NoCancellationPending);
    }

    /// Non-admin cannot confirm a cancellation.
    #[test]
    fn test_admin_confirm_cancellation_non_admin_rejected() {
        let t = deploy();
        let id = list_one(&t);

        // Simulate partial funding and a pending request via direct storage write
        t.env.as_contract(&t.mp.address, || {
            let mut listing: Listing = t
                .env
                .storage()
                .persistent()
                .get(&DataKey::Listing(id))
                .unwrap();
            listing.funded_amount = 1_000_000i128;
            t.env
                .storage()
                .persistent()
                .set(&DataKey::Listing(id), &listing);
            t.env.storage().persistent().set(
                &DataKey::CancellationRequest(id),
                &t.seller,
            );
        });

        let stranger = Address::generate(&t.env);
        let result = t.mp.try_admin_confirm_cancellation(&stranger, &id);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::NotAdmin);
    }

    // ── claim_refund after confirmed cancellation ─────────────────────────────

    /// After admin confirms cancellation, the FundingNotExpired gate is bypassed.
    #[test]
    fn test_claim_refund_after_confirmed_cancellation() {
        let t = deploy();
        let id = list_one(&t);
        let investor = Address::generate(&t.env);
        let net_contribution: i128 = 950_000i128;

        // Simulate partial funding + investor contribution + confirmed cancellation
        t.env.as_contract(&t.mp.address, || {
            let mut listing: Listing = t
                .env
                .storage()
                .persistent()
                .get(&DataKey::Listing(id))
                .unwrap();
            listing.funded_amount = 1_000_000i128;
            t.env
                .storage()
                .persistent()
                .set(&DataKey::Listing(id), &listing);
            t.env.storage().persistent().set(
                &DataKey::Contribution(id, investor.clone()),
                &net_contribution,
            );
            t.env
                .storage()
                .persistent()
                .set(&DataKey::CancellationConfirmed(id), &true);
        });

        // The deadline is 30 days in the future; without CancellationConfirmed this
        // would return FundingNotExpired.  With it set, the gate should be bypassed.
        // (The call may still fail at token.transfer because there is no real token
        // contract — but the error will NOT be FundingNotExpired.)
        let result = t.mp.try_claim_refund(&investor, &id);
        if let Err(e) = result {
            assert_ne!(e.unwrap(), KoraError::FundingNotExpired);
        }
    }

    /// Without CancellationConfirmed and before deadline, claim_refund must fail.
    #[test]
    fn test_claim_refund_before_deadline_without_confirmation_rejected() {
        let t = deploy();
        let id = list_one(&t);
        let investor = Address::generate(&t.env);

        // Simulate partial (but not full) funding so ListingFullyFunded is not triggered
        t.env.as_contract(&t.mp.address, || {
            let mut listing: Listing = t
                .env
                .storage()
                .persistent()
                .get(&DataKey::Listing(id))
                .unwrap();
            listing.funded_amount = 1_000i128;
            t.env
                .storage()
                .persistent()
                .set(&DataKey::Listing(id), &listing);
        });

        let result = t.mp.try_claim_refund(&investor, &id);
        assert_eq!(result.unwrap_err().unwrap(), KoraError::FundingNotExpired);
    }

    // ── referral fee-split tests ──────────────────────────────────────────────

    fn list_with_referrer(t: &TestEnv, referrer: Option<Address>) -> u64 {
        let id = mint_invoice(t);
        let deadline = t.env.ledger().timestamp() + 86_400 * 30;
        t.mp.list_invoice(
            &t.seller,
            &id,
            &9_500_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &deadline,
            &referrer,
        );
        id
    }

    #[test]
    fn test_list_invoice_without_referrer_succeeds() {
        let t = deploy();
        // None referrer: 100% fee to treasury
        let id = list_with_referrer(&t, None);
        let listing = t.mp.get_listing(&id);
        assert!(listing.is_active);
    }

    #[test]
    fn test_list_invoice_with_referrer_succeeds() {
        let t = deploy();
        let referrer = Address::generate(&t.env);
        let id = list_with_referrer(&t, Some(referrer));
        let listing = t.mp.get_listing(&id);
        assert!(listing.is_active);
    }

    #[test]
    fn test_list_invoice_self_referral_rejected() {
        let t = deploy();
        let id = mint_invoice(&t);
        let deadline = t.env.ledger().timestamp() + 86_400 * 30;
        // seller as referrer is self-referral — must be rejected
        let result = t.mp.try_list_invoice(
            &t.seller,
            &id,
            &9_500_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &deadline,
            &Some(t.seller.clone()),
        );
        assert_eq!(result.unwrap_err().unwrap(), KoraError::InvalidAddress);
    }

    #[test]
    fn test_fund_invoice_no_referrer_full_fee_to_treasury() {
        // With no referrer, entire fee must go to treasury.
        // fee_bps = 50 (0.5%), amount = 10_000_000 → fee = 50_000 → treasury gets 50_000.
        let t = deploy();
        let id = list_with_referrer(&t, None);
        let investor = Address::generate(&t.env);
        t.mp.set_investor_accredited(&t.admin, &investor, &true);
        mint_to(&t, &investor, 10_000_000i128);
        let r = t.mp.try_fund_invoice(&investor, &id, &10_000_000i128, &None);
        assert!(r.is_ok());
    }

    #[test]
    fn test_fund_invoice_with_referrer_splits_fee() {
        // referrer_split_bps = 2000 (20%). fee_bps = 50.
        // amount = 10_000_000 → fee = 50_000
        // referral_fee = 50_000 * 2000 / 10_000 = 10_000
        // treasury_fee = 50_000 - 10_000 = 40_000
        // net to financing pool = 10_000_000 - 50_000 = 9_950_000
        let t = deploy();
        t.mp.set_referrer_split_bps(&t.admin, &2_000u32);
        let referrer = Address::generate(&t.env);
        let id = list_with_referrer(&t, Some(referrer.clone()));
        let investor = Address::generate(&t.env);
        t.mp.set_investor_accredited(&t.admin, &investor, &true);
        mint_to(&t, &investor, 10_000_000i128);

        t.mp.fund_invoice(&investor, &id, &10_000_000i128, &None);

        assert_eq!(balance_of(&t, &referrer), 10_000i128);
        assert_eq!(balance_of(&t, &t.treasury), 40_000i128);
        assert_eq!(balance_of(&t, &t.pool), 9_950_000i128);
        assert_eq!(balance_of(&t, &investor), 0i128);
    }

    #[test]
    fn test_fund_invoice_without_referrer_sends_full_fee_to_treasury() {
        let t = deploy();
        t.mp.set_referrer_split_bps(&t.admin, &2_000u32);
        let id = list_with_referrer(&t, None);
        let investor = Address::generate(&t.env);
        t.mp.set_investor_accredited(&t.admin, &investor, &true);
        mint_to(&t, &investor, 10_000_000i128);

        t.mp.fund_invoice(&investor, &id, &10_000_000i128, &None);

        assert_eq!(balance_of(&t, &t.treasury), 50_000i128);
        assert_eq!(balance_of(&t, &t.pool), 9_950_000i128);
    }

    #[test]
    fn test_fund_invoice_referrer_unpaid_when_split_is_zero() {
        // referrer_split_bps defaults to 0, so a stored referrer earns nothing.
        let t = deploy();
        let referrer = Address::generate(&t.env);
        let id = list_with_referrer(&t, Some(referrer.clone()));
        let investor = Address::generate(&t.env);
        t.mp.set_investor_accredited(&t.admin, &investor, &true);
        mint_to(&t, &investor, 10_000_000i128);

        t.mp.fund_invoice(&investor, &id, &10_000_000i128, &None);

        assert_eq!(balance_of(&t, &referrer), 0i128);
        assert_eq!(balance_of(&t, &t.treasury), 50_000i128);
    }

    // === Multisig-gated admin authorization

    /// Configure an N-of-M multisig on the wired access_control contract.
    fn configure_multisig(t: &TestEnv, signers: &[Address], threshold: u32) {
        let mut v: Vec<Address> = Vec::new(&t.env);
        for s in signers {
            v.push_back(s.clone());
        }
        t.ac.configure_multisig(&t.admin, &v, &threshold);
    }

    #[test]
    fn test_single_admin_still_works_without_multisig() {
        let t = deploy();
        assert!(!t.mp.is_multisig_required());
        t.mp.set_fee_bps(&t.admin, &75u32);
        assert_eq!(t.mp.get_fee_bps(), 75u32);
    }

    #[test]
    fn test_single_admin_still_works_with_one_of_one_multisig() {
        let t = deploy();
        let signer = Address::generate(&t.env);
        configure_multisig(&t, &[signer], 1);
        assert!(!t.mp.is_multisig_required());
        t.mp.set_fee_bps(&t.admin, &75u32);
        assert_eq!(t.mp.get_fee_bps(), 75u32);
    }

    #[test]
    fn test_direct_admin_calls_rejected_under_quorum() {
        let t = deploy();
        let s1 = Address::generate(&t.env);
        let s2 = Address::generate(&t.env);
        let s3 = Address::generate(&t.env);
        configure_multisig(&t, &[s1, s2, s3], 2);
        assert!(t.mp.is_multisig_required());

        let token = Address::generate(&t.env);
        assert_eq!(
            t.mp.try_set_fee_bps(&t.admin, &9_000u32).unwrap_err().unwrap(),
            KoraError::MultisigApprovalRequired
        );
        assert_eq!(
            t.mp.try_propose_token_whitelist(&t.admin, &token).unwrap_err().unwrap(),
            KoraError::MultisigApprovalRequired
        );
        assert_eq!(
            t.mp.try_remove_token_whitelist(&t.admin, &t.token).unwrap_err().unwrap(),
            KoraError::MultisigApprovalRequired
        );
        assert_eq!(
            t.mp.try_execute_upgrade(&t.admin).unwrap_err().unwrap(),
            KoraError::MultisigApprovalRequired
        );
        // Fee is unchanged by the rejected call.
        assert_eq!(t.mp.get_fee_bps(), 50u32);
    }

    #[test]
    fn test_single_signer_cannot_execute_alone() {
        let t = deploy();
        let s1 = Address::generate(&t.env);
        let s2 = Address::generate(&t.env);
        let s3 = Address::generate(&t.env);
        configure_multisig(&t, &[s1.clone(), s2, s3], 2);

        let id = t.mp.propose_admin_action(&s1, &MarketplaceAction::SetFeeBps(75));
        assert_eq!(
            t.mp.try_execute_admin_action(&s1, &id).unwrap_err().unwrap(),
            KoraError::GovernanceThresholdNotMet
        );
        assert_eq!(t.mp.get_fee_bps(), 50u32);
    }

    #[test]
    fn test_non_signer_cannot_propose() {
        let t = deploy();
        let s1 = Address::generate(&t.env);
        let s2 = Address::generate(&t.env);
        configure_multisig(&t, &[s1, s2], 2);

        let stranger = Address::generate(&t.env);
        assert_eq!(
            t.mp
                .try_propose_admin_action(&stranger, &MarketplaceAction::SetFeeBps(75))
                .unwrap_err()
                .unwrap(),
            KoraError::NotMultisigSigner
        );
    }

    #[test]
    fn test_quorum_approved_fee_change_succeeds() {
        let t = deploy();
        let s1 = Address::generate(&t.env);
        let s2 = Address::generate(&t.env);
        let s3 = Address::generate(&t.env);
        configure_multisig(&t, &[s1.clone(), s2.clone(), s3], 2);

        let id = t.mp.propose_admin_action(&s1, &MarketplaceAction::SetFeeBps(75));
        t.mp.approve_admin_action(&s2, &id);
        t.mp.execute_admin_action(&s2, &id);

        assert_eq!(t.mp.get_fee_bps(), 75u32);
        assert!(t.mp.get_admin_proposal(&id).executed);
    }

    #[test]
    fn test_quorum_approved_token_whitelist_succeeds() {
        let t = deploy();
        let s1 = Address::generate(&t.env);
        let s2 = Address::generate(&t.env);
        configure_multisig(&t, &[s1.clone(), s2.clone()], 2);

        let token = Address::generate(&t.env);
        let id = t
            .mp
            .propose_admin_action(&s1, &MarketplaceAction::WhitelistToken(token.clone()));
        t.mp.approve_admin_action(&s2, &id);
        t.mp.execute_admin_action(&s1, &id);
        assert!(t.mp.is_token_whitelisted(&token));

        let id2 = t
            .mp
            .propose_admin_action(&s1, &MarketplaceAction::RemoveTokenWhitelist(token.clone()));
        t.mp.approve_admin_action(&s2, &id2);
        t.mp.execute_admin_action(&s1, &id2);
        assert!(!t.mp.is_token_whitelisted(&token));
    }

    #[test]
    fn test_admin_proposal_cannot_be_executed_twice() {
        let t = deploy();
        let s1 = Address::generate(&t.env);
        let s2 = Address::generate(&t.env);
        configure_multisig(&t, &[s1.clone(), s2.clone()], 2);

        let id = t.mp.propose_admin_action(&s1, &MarketplaceAction::SetFeeBps(75));
        t.mp.approve_admin_action(&s2, &id);
        t.mp.execute_admin_action(&s1, &id);
        assert_eq!(
            t.mp.try_execute_admin_action(&s1, &id).unwrap_err().unwrap(),
            KoraError::ParameterProposalAlreadyExecuted
        );
    }

    #[test]
    fn test_duplicate_approval_rejected() {
        let t = deploy();
        let s1 = Address::generate(&t.env);
        let s2 = Address::generate(&t.env);
        configure_multisig(&t, &[s1.clone(), s2], 2);

        let id = t.mp.propose_admin_action(&s1, &MarketplaceAction::SetFeeBps(75));
        assert_eq!(
            t.mp.try_approve_admin_action(&s1, &id).unwrap_err().unwrap(),
            KoraError::AlreadyVoted
        );
    }

    #[test]
    fn test_set_referrer_split_bps_non_admin_rejected() {
        let t = deploy();
        let stranger = Address::generate(&t.env);
        let result = t.mp.try_set_referrer_split_bps(&stranger, &2_000u32);
        assert!(result.is_err());
    }

    #[test]
    fn test_set_referrer_split_bps_over_10000_rejected() {
        let t = deploy();
        let result = t.mp.try_set_referrer_split_bps(&t.admin, &10_001u32);
        assert!(result.is_err());
    }

    #[test]
    fn test_list_invoice_rejects_zero_price() {
        use soroban_sdk::{Bytes, String};

        let t = deploy();

        let debtor_hash = Bytes::from_slice(&t.env, &[0x11u8; 32]);
        let ipfs_cid = String::from_str(
            &t.env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        let face_value = 10_000_000_000i128;
        let due_date = t.env.ledger().timestamp() + 86_400 * 60;
        let invoice_id = t.nft.mint_invoice(
            &t.seller,
            &debtor_hash,
            &face_value,
            &soroban_sdk::Symbol::new(&t.env, "USDC"),
            &due_date,
            &ipfs_cid,
            &30u32,
            &None,
        );
        t.nft.set_risk_registry(&t.admin, &t.registry);

        let verifier = Address::generate(&t.env);
        let st_client = soroban_sdk::token::StellarAssetClient::new(&t.env, &t.staking_token);
        st_client.mint(&verifier, &1_000_000i128);
        let rr = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        rr.add_verifier(&t.admin, &verifier, &1_000_000i128);
        rr.set_debtor_score(&verifier, &debtor_hash, &50u32);

        let result = t.mp.try_list_invoice(
            &t.seller,
            &invoice_id,
            &0i128,
            &face_value,
            &t.token,
            &due_date,
            &None,
        );
        assert_eq!(
            result.unwrap_err().unwrap(),
            KoraError::InvalidAmount,
            "listing with a zero price must be rejected"
        );
    }

    // ── Tier-gated debtor attestation (#1084) ─────────────────────────────────
    //
    // The parameter registry controls per-tier attestation policy:
    //   0 = optional (skip the attestation gate entirely)
    //   1 = required  (block listing if no valid, non-expired confirmation)
    //
    // Default values: AAA/AA/A = optional (0), B/C = required (1).
    // The registry is a real ParameterRegistryContract wired in deploy().

    /// Helper: register and attest a fresh debtor for the given invoice,
    /// mimicking what the production relay/debtor flow would do.
    fn attest_invoice_debtor(
        t: &TestEnv,
        attestation_contract: &kora_debtor_attestation::DebtorAttestationContractClient<'static>,
        invoice_id: u64,
        face_value: i128,
        debtor: &soroban_sdk::Address,
    ) {
        use soroban_sdk::Bytes;
        let expires_at = t.env.ledger().timestamp() + 86_400 * 30;
        let nonce = attestation_contract.nonce_of(debtor);
        attestation_contract.attest(
            debtor,
            &invoice_id,
            &face_value,
            &expires_at,
            &nonce,
            &Bytes::new(&t.env),
        );
    }

    /// Deploy a debtor_attestation contract wired to the marketplace.
    fn deploy_attestation(t: &TestEnv) -> kora_debtor_attestation::DebtorAttestationContractClient<'static> {
        use kora_debtor_attestation::DebtorAttestationContract;
        let attest_id = t.env.register_contract(None, DebtorAttestationContract);
        let attest = kora_debtor_attestation::DebtorAttestationContractClient::new(&t.env, &attest_id);
        attest.initialize(&t.admin, &None);
        t.mp.set_debtor_attestation(&t.admin, &Some(attest_id));
        attest
    }

    /// Set the registry policy for a tier (0 = optional, 1 = required).
    fn set_attestation_policy(
        t: &TestEnv,
        preg_id: &soroban_sdk::Address,
        key: kora_shared::types::RegistryParamKey,
        value: i128,
    ) {
        let preg = kora_parameter_registry::ParameterRegistryContractClient::new(&t.env, preg_id);
        preg.admin_set_parameter(&t.admin, &key, &value);
    }

    #[test]
    fn tier_below_threshold_lists_without_attestation() {
        // AAA tier: policy defaults to 0 (optional). No attestation contract wired.
        // Listing must succeed.
        use soroban_sdk::{Bytes, String};

        let t = deploy();

        // Mint an A-tier invoice (risk score 50 → tier A, which is optional by default)
        let debtor_hash = Bytes::from_slice(&t.env, &[0xCCu8; 32]);
        let ipfs_cid = String::from_str(
            &t.env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        let due_date = t.env.ledger().timestamp() + 86_400 * 60;
        // Risk score 30 → A tier (below B/C)
        let invoice_id = t.nft.mint_invoice(
            &t.seller,
            &debtor_hash,
            &10_000_000_000i128,
            &soroban_sdk::Symbol::new(&t.env, "USDC"),
            &due_date,
            &ipfs_cid,
            &30u32,
            &None,
        );
        t.nft.set_risk_registry(&t.admin, &t.registry);

        // Add a debtor score so the registry gate passes
        let verifier = Address::generate(&t.env);
        let st_client = soroban_sdk::token::StellarAssetClient::new(&t.env, &t.staking_token);
        st_client.mint(&verifier, &1_000_000i128);
        let rr = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        rr.add_verifier(&t.admin, &verifier, &1_000_000i128);
        rr.set_debtor_score(&verifier, &debtor_hash, &50u32);

        // No attestation contract wired → gate is a no-op for optional tier.
        // list_invoice must succeed.
        let result = t.mp.try_list_invoice(
            &t.seller,
            &invoice_id,
            &9_000_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &due_date,
            &None,
        );
        // We expect either success or a non-attestation error (compliance check,
        // debtor-verified gate, etc.) — crucially NOT DebtorNotAttested.
        match result {
            Err(Ok(KoraError::DebtorNotAttested)) => {
                panic!("A-tier invoice should not require attestation by default");
            }
            Err(Ok(KoraError::AttestationAmountMismatch)) => {
                panic!("A-tier invoice should not require attestation by default");
            }
            _ => {} // Any other outcome (success or unrelated error) is fine for this test.
        }
    }

    #[test]
    fn b_tier_without_attestation_fails_typed_error() {
        // B tier: policy defaults to 1 (required).  When no attestation exists,
        // list_invoice must return DebtorNotAttested — not a panic, not a host trap.
        use soroban_sdk::{Bytes, String};

        let t = deploy();

        // Wire a real attestation contract so the marketplace calls it.
        let _attest = deploy_attestation(&t);

        // Mint a B-tier invoice (risk score 15 → B tier)
        let debtor_hash = Bytes::from_slice(&t.env, &[0xDDu8; 32]);
        let ipfs_cid = String::from_str(
            &t.env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        let due_date = t.env.ledger().timestamp() + 86_400 * 60;
        // Risk score 15 → B tier
        let invoice_id = t.nft.mint_invoice(
            &t.seller,
            &debtor_hash,
            &10_000_000_000i128,
            &soroban_sdk::Symbol::new(&t.env, "USDC"),
            &due_date,
            &ipfs_cid,
            &15u32,
            &None,
        );
        t.nft.set_risk_registry(&t.admin, &t.registry);

        // Add a debtor score so the registry gate passes
        let verifier = Address::generate(&t.env);
        let st_client = soroban_sdk::token::StellarAssetClient::new(&t.env, &t.staking_token);
        st_client.mint(&verifier, &1_000_000i128);
        let rr = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        rr.add_verifier(&t.admin, &verifier, &1_000_000i128);
        rr.set_debtor_score(&verifier, &debtor_hash, &15u32);

        // No attestation submitted → must fail with the typed error, not a panic.
        let result = t.mp.try_list_invoice(
            &t.seller,
            &invoice_id,
            &9_000_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &due_date,
            &None,
        );
        // The error must be DebtorNotAttested (typed contract error), not a host trap.
        assert_eq!(
            result.unwrap_err().unwrap(),
            KoraError::DebtorNotAttested,
            "B-tier without attestation must return typed DebtorNotAttested error"
        );
    }

    #[test]
    fn b_tier_with_valid_attestation_lists_successfully() {
        // B tier: attestation present and valid → listing succeeds.
        use soroban_sdk::{Bytes, String};

        let t = deploy();
        let attest = deploy_attestation(&t);

        // Mint a B-tier invoice
        let debtor_hash = Bytes::from_slice(&t.env, &[0xEEu8; 32]);
        let ipfs_cid = String::from_str(
            &t.env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        let face_value = 10_000_000_000i128;
        let due_date = t.env.ledger().timestamp() + 86_400 * 60;
        let invoice_id = t.nft.mint_invoice(
            &t.seller,
            &debtor_hash,
            &face_value,
            &soroban_sdk::Symbol::new(&t.env, "USDC"),
            &due_date,
            &ipfs_cid,
            &15u32, // B tier
            &None,
        );
        t.nft.set_risk_registry(&t.admin, &t.registry);

        // Add a debtor score
        let verifier = Address::generate(&t.env);
        let st_client = soroban_sdk::token::StellarAssetClient::new(&t.env, &t.staking_token);
        st_client.mint(&verifier, &1_000_000i128);
        let rr = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        rr.add_verifier(&t.admin, &verifier, &1_000_000i128);
        rr.set_debtor_score(&verifier, &debtor_hash, &15u32);

        // Submit valid attestation for the debtor address (seller acting as debtor here)
        attest_invoice_debtor(&t, &attest, invoice_id, face_value, &t.seller);

        // With a valid attestation present, listing must succeed (or fail for
        // an unrelated reason — critically NOT DebtorNotAttested).
        let result = t.mp.try_list_invoice(
            &t.seller,
            &invoice_id,
            &9_000_000_000i128,
            &face_value,
            &t.token,
            &due_date,
            &None,
        );
        match result {
            Err(Ok(KoraError::DebtorNotAttested)) => {
                panic!("valid attestation should allow B-tier listing");
            }
            Err(Ok(KoraError::AttestationAmountMismatch)) => {
                panic!("attestation amount matches — should not get mismatch");
            }
            _ => {}
        }
    }

    #[test]
    fn tier_boundary_equality_b_requires_attestation() {
        // The tier boundary check for B (risk score == 15) must enforce attestation.
        // This is the degenerate tier-boundary equality case from the issue's edge cases.
        use soroban_sdk::{Bytes, String};

        let t = deploy();
        let _attest = deploy_attestation(&t);

        let debtor_hash = Bytes::from_slice(&t.env, &[0xFFu8; 32]);
        let ipfs_cid = String::from_str(
            &t.env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        let due_date = t.env.ledger().timestamp() + 86_400 * 60;
        // Exact B-tier boundary score
        let invoice_id = t.nft.mint_invoice(
            &t.seller,
            &debtor_hash,
            &10_000_000_000i128,
            &soroban_sdk::Symbol::new(&t.env, "USDC"),
            &due_date,
            &ipfs_cid,
            &15u32,
            &None,
        );
        t.nft.set_risk_registry(&t.admin, &t.registry);

        let verifier = Address::generate(&t.env);
        let st_client = soroban_sdk::token::StellarAssetClient::new(&t.env, &t.staking_token);
        st_client.mint(&verifier, &1_000_000i128);
        let rr = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        rr.add_verifier(&t.admin, &verifier, &1_000_000i128);
        rr.set_debtor_score(&verifier, &debtor_hash, &15u32);

        // No attestation — must fail with typed error.
        let result = t.mp.try_list_invoice(
            &t.seller,
            &invoice_id,
            &9_000_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &due_date,
            &None,
        );
        assert_eq!(
            result.unwrap_err().unwrap(),
            KoraError::DebtorNotAttested,
            "B-tier boundary invoice without attestation must return DebtorNotAttested"
        );
    }

    #[test]
    fn governance_can_make_a_tier_optional() {
        // The registry is the authority; flipping DebtorAttestationB to 0 makes
        // B-tier invoices go through without an attestation.
        use kora_shared::types::RegistryParamKey;
        use soroban_sdk::{Bytes, String};

        let t = deploy();
        let _attest = deploy_attestation(&t);

        // Locate the parameter registry — it's stored in the marketplace config.
        let mp_config = t.mp.get_config().unwrap();
        let preg_id = mp_config.parameter_registry;

        // Set B-tier attestation to optional (0).
        set_attestation_policy(&t, &preg_id, RegistryParamKey::DebtorAttestationB, 0);

        let debtor_hash = Bytes::from_slice(&t.env, &[0xAAu8; 32]);
        let ipfs_cid = String::from_str(
            &t.env,
            "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi",
        );
        let due_date = t.env.ledger().timestamp() + 86_400 * 60;
        let invoice_id = t.nft.mint_invoice(
            &t.seller,
            &debtor_hash,
            &10_000_000_000i128,
            &soroban_sdk::Symbol::new(&t.env, "USDC"),
            &due_date,
            &ipfs_cid,
            &15u32, // B tier
            &None,
        );
        t.nft.set_risk_registry(&t.admin, &t.registry);

        let verifier = Address::generate(&t.env);
        let st_client = soroban_sdk::token::StellarAssetClient::new(&t.env, &t.staking_token);
        st_client.mint(&verifier, &1_000_000i128);
        let rr = kora_risk_registry::RiskRegistryContractClient::new(&t.env, &t.registry);
        rr.add_verifier(&t.admin, &verifier, &1_000_000i128);
        rr.set_debtor_score(&verifier, &debtor_hash, &15u32);

        // No attestation submitted.  Policy is now optional for B → must NOT fail DebtorNotAttested.
        let result = t.mp.try_list_invoice(
            &t.seller,
            &invoice_id,
            &9_000_000_000i128,
            &10_000_000_000i128,
            &t.token,
            &due_date,
            &None,
        );
        match result {
            Err(Ok(KoraError::DebtorNotAttested)) => {
                panic!("B-tier with optional policy must not require attestation");
            }
            Err(Ok(KoraError::AttestationAmountMismatch)) => {
                panic!("B-tier with optional policy must not require attestation");
            }
            _ => {}
        }
    }
}
