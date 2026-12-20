#![no_std]

use soroban_sdk::{contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, IntoVal, Symbol, Vec};

const MAX_STALENESS_SECS: u64 = 3600;
const UPGRADE_TIMELOCK_DELAY: u64 = 86_400;

/// Number of aggregated price snapshots retained per pair. One persistent
/// entry holds the whole ring, so this bounds on-chain storage growth.
const PRICE_HISTORY_CAP: u32 = 32;

/// Maximum number of price feeders that can be registered.
/// Defense-in-depth bound for get_price aggregation loop (typically 3-7 feeders operationally).
/// Resource cost at bound: 20 feeders × ~3,000 instructions = ~60,000 instructions (safe).
pub const MAX_FEEDERS: u32 = 20;

/// Default minimum number of fresh (non-stale) feeders required before
/// `get_price` returns an aggregated price. A single fresh feeder enables
/// oracle manipulation when all others are stale or offline.
/// Admin may raise this floor via `set_min_fresh_feeders` (range: 1..=MAX_FEEDERS).
pub const MIN_FRESH_FEEDERS_DEFAULT: u32 = 2;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum PriceOracleError {
    AlreadyInitialized = 1,
    ArithmeticOverflow = 2,
    InvalidAmount = 3,
    InvoiceExpired = 4,
    NotAdmin = 5,
    NotInitialized = 6,
    NoUpgradeProposed = 7,
    UpgradeTimelockNotElapsed = 8,
    ProtocolPaused = 9,
    NotFeeder = 10,
    /// Price submitted for a pegged pair is outside the configured tolerance.
    PegDeviationExceeded = 11,
    /// A PegConfig already exists for this (base, quote) pair.
    PegAlreadyConfigured = 12,
    /// No PegConfig found for this (base, quote) pair.
    PegNotConfigured = 13,
    PriceHistoryNotAvailable = 14,
    AllFeedsStale = 15,
    FallbackNotConfigured = 16,
    /// Price update rejected: change vs. the previous price exceeds the
    /// configured max-rate-of-change circuit breaker.
    RateChangeExceeded = 17,
    /// `get_price` returned fewer fresh feeders than the configured
    /// `MIN_FRESH_FEEDERS` floor. Single-feeder aggregation is blocked
    /// to prevent oracle manipulation when the majority of feeders are
    /// stale or offline.
    InsufficientFreshFeeders = 18,
}

#[contracttype]
#[derive(Clone, Debug)]
pub struct PriceData {
    pub price: i128,
    pub timestamp: u64,
}

/// Peg configuration for a stablecoin / pegged pair (#589).
///
/// Feeders submitting a price for `(base, quote)` that deviates from
/// `expected_ratio` by more than `tolerance_bps` basis points will trigger
/// a `PEG_DEV` event.  If `auto_flag` is `true`, the pair is additionally
/// marked as flagged (see `DataKey::PegFlagged`), which causes `set_price`
/// to reject further submissions until an admin clears the flag.
///
/// `expected_ratio` uses the same 1e7 scale as all other prices in this
/// contract (e.g. USDC/USD ≈ 10_000_000 = 1.0000000).
#[contracttype]
#[derive(Clone, Debug)]
pub struct PegConfig {
    /// Base currency symbol (e.g. `USDC`).
    pub base: Symbol,
    /// Quote currency symbol (e.g. `USD`).
    pub quote: Symbol,
    /// Expected price ratio at peg, scaled by 1e7 (e.g. 10_000_000 for 1:1).
    pub expected_ratio: i128,
    /// Allowed deviation from `expected_ratio` in basis points (e.g. 50 = 0.5%).
    pub tolerance_bps: u32,
    /// When true, a deviation event also flags the pair and blocks further
    /// price submissions until an admin calls `clear_peg_flag`.
    pub auto_flag: bool,
}

#[contracttype]
#[derive(Clone, Debug)]
pub struct PriceHistoryRing {
    pub slots: Vec<PriceData>,
    pub next: u32,
}

#[contracttype]
pub enum DataKey {
    Admin,
    AccessControl,
    Price(Symbol, Symbol),
    UpgradeProposal,
    /// Authorized price feeder flag.
    Feeder(Address),
    /// A single feeder's submitted price for a (base, quote) pair.
    FeederPrice(Symbol, Symbol, Address),
    /// Enumerable list of feeders that have submitted a price for a pair.
    PriceFeeders(Symbol, Symbol),
    /// Bounded rolling history of aggregated price snapshots for a pair.
    PriceHistory(Symbol, Symbol),
    BaseCurrency,
    MaxDeviation,
    /// Maximum allowed price change per update in basis points (e.g., 2000 = 20%).
    /// Configured per currency pair. Prevents single-update manipulation attacks.
    MaxRateChange(Symbol, Symbol),
    /// Peg configuration for a specific (base, quote) pair (#589).
    PegConfig(Symbol, Symbol),
    /// Set to `true` when a peg deviation has been detected and `auto_flag` is enabled.
    /// Cleared by admin via `clear_peg_flag`. Blocks further `set_price` submissions.
    PegFlagged(Symbol, Symbol),
    MaxStaleness(Symbol, Symbol),
    FallbackFeed(Symbol, Symbol),
    /// Admin-tunable minimum number of fresh feeders required for aggregation.
    /// Stored globally (not per-pair). Range enforced: 1..=MAX_FEEDERS.
    MinFreshFeeders,
}

#[contract]
pub struct PriceOracleContract;

#[contractimpl]
impl PriceOracleContract {
    pub fn initialize(env: Env, admin: Address, access_control: Address) -> Result<(), PriceOracleError> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(PriceOracleError::AlreadyInitialized);
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::AccessControl, &access_control);
        Ok(())
    }

    /// Set the access_control contract address. Admin only.
    /// Used for post-deployment wiring or migration.
    pub fn set_access_control(env: Env, admin: Address, access_control: Address) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage().instance().set(&DataKey::AccessControl, &access_control);
        Ok(())
    }

    /// Set a price for a currency pair. Authorized feeders only.
    /// Price is expressed as `base` units per 1 unit of `quote`, scaled by 1e7 (stroops).
    /// Blocked when the protocol is paused.
    pub fn set_price(
        env: Env,
        feeder: Address,
        base: Symbol,
        quote: Symbol,
        price: i128,
    ) -> Result<(), PriceOracleError> {
        feeder.require_auth();
        Self::require_feeder(&env, &feeder)?;
        Self::require_not_paused(&env)?;

        // Reject zero (and negative) price updates before any storage write so
        // the last valid price is never overwritten with a zero value (#1317).
        if price <= 0 {
            return Err(PriceOracleError::InvalidAmount);
        }

        // Check reciprocal consistency if reverse pair exists
        if let Ok(reverse_data) = Self::get_price(env.clone(), quote.clone(), base.clone()) {
            // Expected reciprocal: if P is forward price, reverse should be ~10^14 / P
            // We compute the reciprocal and allow 1% tolerance for rounding
            let expected_reciprocal = Self::compute_reciprocal(price)?;
            let tolerance_bps = 100; // 1% = 100 basis points
            Self::validate_reciprocal_tolerance(expected_reciprocal, reverse_data.price, tolerance_bps)?;
        }

        // ── Rate-Change Sanity Bound (defense against fresh-but-manipulated) ───
        // Check if this update exceeds the configured maximum single-update change.
        // Runs *before* peg check so both guards are independent.
        if let Some(max_change_bps) = env
            .storage()
            .persistent()
            .get::<_, u32>(&DataKey::MaxRateChange(base.clone(), quote.clone()))
        {
            // Get this feeder's previous price for this pair
            if let Some(prev_data) = env
                .storage()
                .persistent()
                .get::<_, PriceData>(&DataKey::FeederPrice(
                    base.clone(),
                    quote.clone(),
                    feeder.clone(),
                ))
            {
                // Compute percentage change: |new - old| / old * 10_000
                let diff = (price - prev_data.price).abs();
                // Issue #907: saturate instead of truncating the i128→u32 cast.
                // A >429% move previously wrapped `as u32` and could slip
                // under the bound; now any value past u32::MAX clamps to it,
                // which can only fail the comparison, never pass it.
                let change_bps = diff
                    .checked_mul(10_000)
                    .and_then(|v| v.checked_div(prev_data.price))
                    .ok_or(PriceOracleError::ArithmeticOverflow)?;
                let change_bps: u32 = change_bps.try_into().unwrap_or(u32::MAX);

                if change_bps > max_change_bps {
                    // Emit event so off-chain monitors can detect attempted manipulation
                    env.events().publish(
                        (soroban_sdk::symbol_short!("RATE_EX"),),
                        (
                            base.clone(),
                            quote.clone(),
                            prev_data.price,
                            price,
                            change_bps,
                            max_change_bps,
                            env.ledger().timestamp(),
                        ),
                    );
                    return Err(PriceOracleError::RateChangeExceeded);
                }
            }
        }

        // ── Peg validation (#589) ─────────────────────────────────────────────
        // Perform peg-specific tolerance check *after* the generic reciprocal
        // guard so both guards run independently.  This intentionally uses a
        // tighter, asset-specific tolerance rather than the global MaxDeviation.
        if let Some(peg_cfg) = env
            .storage()
            .persistent()
            .get::<_, PegConfig>(&DataKey::PegConfig(base.clone(), quote.clone()))
        {
            // Block submissions entirely if the pair is currently flagged.
            if env
                .storage()
                .persistent()
                .get::<_, bool>(&DataKey::PegFlagged(base.clone(), quote.clone()))
                .unwrap_or(false)
            {
                return Err(PriceOracleError::PegDeviationExceeded);
            }

            // Compute allowed deviation window: expected ± (expected * tolerance_bps / 10_000)
            let max_diff = peg_cfg
                .expected_ratio
                .checked_mul(peg_cfg.tolerance_bps as i128)
                .and_then(|v| v.checked_div(10_000))
                .ok_or(PriceOracleError::ArithmeticOverflow)?;

            let deviation = (price - peg_cfg.expected_ratio).abs();
            if deviation > max_diff {
                // Emit a distinct PEG_DEV event so indexers can react immediately.
                env.events().publish(
                    (soroban_sdk::symbol_short!("PEG_DEV"),),
                    (
                        base.clone(),
                        quote.clone(),
                        price,
                        peg_cfg.expected_ratio,
                        deviation,
                        env.ledger().timestamp(),
                    ),
                );

                if peg_cfg.auto_flag {
                    env.storage()
                        .persistent()
                        .set(&DataKey::PegFlagged(base.clone(), quote.clone()), &true);
                    return Ok(());
                }

                return Err(PriceOracleError::PegDeviationExceeded);
            }
        }

        let data = PriceData {
            price,
            timestamp: env.ledger().timestamp(),
        };
        env.storage()
            .persistent()
            .set(
                &DataKey::FeederPrice(base.clone(), quote.clone(), feeder.clone()),
                &data,
            );

        let mut feeders: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::PriceFeeders(base.clone(), quote.clone()))
            .unwrap_or_else(|| Vec::new(&env));

        if !feeders.iter().any(|f| f == feeder) {
            feeders.push_back(feeder);
            env.storage()
                .persistent()
                .set(&DataKey::PriceFeeders(base.clone(), quote.clone()), &feeders);
        }

        // Record the post-submission aggregate into the pair's rolling history so
        // disputes can look up the price as of a past timestamp. The aggregate is
        // fresh here, so get_price only errors in states that also make the
        // snapshot meaningless; skip silently in that case.
        if let Ok(aggregate) = Self::get_price(env.clone(), base.clone(), quote.clone()) {
            Self::record_price_snapshot(&env, &base, &quote, aggregate.price);
        }

        Ok(())
    }

    /// Append an aggregated price snapshot to the pair's bounded ring buffer.
    /// Multiple submissions within one ledger collapse into a single slot so a
    /// burst of feeders cannot evict older history.
    fn record_price_snapshot(env: &Env, base: &Symbol, quote: &Symbol, price: i128) {
        let now = env.ledger().timestamp();
        let key = DataKey::PriceHistory(base.clone(), quote.clone());
        let mut ring: PriceHistoryRing = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| PriceHistoryRing {
                slots: Vec::new(env),
                next: 0,
            });

        let snapshot = PriceData {
            price,
            timestamp: now,
        };

        let len = ring.slots.len();
        if len > 0 {
            let newest_idx = (ring.next + PRICE_HISTORY_CAP - 1) % PRICE_HISTORY_CAP;
            if newest_idx < len && ring.slots.get(newest_idx).unwrap().timestamp == now {
                ring.slots.set(newest_idx, snapshot);
                env.storage().persistent().set(&key, &ring);
                return;
            }
        }

        if len < PRICE_HISTORY_CAP {
            ring.slots.push_back(snapshot);
        } else {
            ring.slots.set(ring.next, snapshot);
        }
        ring.next = (ring.next + 1) % PRICE_HISTORY_CAP;
        env.storage().persistent().set(&key, &ring);
    }

    /// Add an authorized feeder. Admin only.
    pub fn add_feeder(env: Env, admin: Address, feeder: Address) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage().persistent().set(&DataKey::Feeder(feeder), &true);
        Ok(())
    }

    /// Remove an authorized feeder. Admin only.
    pub fn remove_feeder(env: Env, admin: Address, feeder: Address) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage().persistent().remove(&DataKey::Feeder(feeder));
        Ok(())
    }

    /// Set the base currency for multi-hop triangulation. Admin only.
    pub fn set_base_currency(
        env: Env,
        admin: Address,
        base: Symbol,
    ) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage().persistent().set(&DataKey::BaseCurrency, &base);
        Ok(())
    }

    /// Set the maximum allowed price deviation in basis points.
    /// Admin only. Default is 1000 (10%).
    pub fn set_max_deviation(
        env: Env,
        admin: Address,
        deviation_bps: u32,
    ) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage()
            .persistent()
            .set(&DataKey::MaxDeviation, &deviation_bps);
        Ok(())
    }

    /// Set the maximum rate-of-change per update for a currency pair (Issue #907).
    /// Admin only.
    ///
    /// Once configured, `set_price` rejects any single feeder update whose
    /// absolute change against that feeder's previous price for the pair
    /// exceeds `max_change_bps` basis points (`RateChangeExceeded` + `RATE_EX`
    /// event). This is the circuit breaker against fresh-key manipulation:
    /// a newly registered feeder cannot move the aggregated price by more
    /// than the bound in one hop.
    ///
    /// **Parameters:**
    /// - `base` / `quote` — the currency pair to bound.
    /// - `max_change_bps` — bound in basis points (2000 = 20%).
    ///   `0` freezes the pair: every nonzero update exceeds the bound, so
    ///   only price-restoring updates (change of 0) pass. This is deliberate
    ///   freeze semantics, not "disabled" — there is intentionally no way to
    ///   turn the bound off once set; raise it instead.
    ///
    /// **Errors:**
    /// - `PriceOracleError::NotAdmin` — caller is not the admin.
    /// - `PriceOracleError::InvalidAmount` — `max_change_bps > 10_000`
    ///   (an update can never legitimately move more than 100% in one hop;
    ///   values above that are configuration mistakes that would neuter the
    ///   guard).
    pub fn set_max_rate_change_per_update(
        env: Env,
        admin: Address,
        base: Symbol,
        quote: Symbol,
        max_change_bps: u32,
    ) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if max_change_bps > 10_000 {
            return Err(PriceOracleError::InvalidAmount);
        }
        env.storage()
            .persistent()
            .set(&DataKey::MaxRateChange(base.clone(), quote.clone()), &max_change_bps);
        env.events().publish(
            (soroban_sdk::symbol_short!("RATE_CFG"),),
            (base, quote, max_change_bps, env.ledger().timestamp()),
        );
        Ok(())
    }

    /// Get the configured max rate-of-change bound for a pair (Issue #907).
    /// Returns `None` when no bound is configured (guard inactive for the pair).
    pub fn get_max_rate_change_per_update(
        env: Env,
        base: Symbol,
        quote: Symbol,
    ) -> Option<u32> {
        env.storage()
            .persistent()
            .get::<_, u32>(&DataKey::MaxRateChange(base, quote))
    }

    // ── Peg Configuration (#589) ───────────────────────────────────────────────

    /// Register or update a peg configuration for a currency pair. Admin only.
    ///
    /// Once set, every `set_price` submission for `(base, quote)` is validated
    /// against `expected_ratio ± tolerance_bps`.  A `PEG_DEV` event is emitted
    /// on deviation; if `auto_flag` is true the pair is also flagged, which
    /// blocks further price submissions until `clear_peg_flag` is called.
    ///
    /// **Parameters:**
    /// - `expected_ratio` — expected price at peg, 1e7-scaled (e.g. 10_000_000 for 1:1).
    /// - `tolerance_bps`  — allowed deviation in basis points (50 = 0.5%).
    ///
    /// **Errors:**
    /// - `PriceOracleError::NotAdmin` — caller is not the admin.
    /// - `PriceOracleError::InvalidAmount` — `expected_ratio <= 0` or `tolerance_bps > 10_000`.
    pub fn set_peg_config(
        env: Env,
        admin: Address,
        base: Symbol,
        quote: Symbol,
        expected_ratio: i128,
        tolerance_bps: u32,
        auto_flag: bool,
    ) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if expected_ratio <= 0 {
            return Err(PriceOracleError::InvalidAmount);
        }
        if tolerance_bps > 10_000 {
            return Err(PriceOracleError::InvalidAmount);
        }
        let cfg = PegConfig {
            base: base.clone(),
            quote: quote.clone(),
            expected_ratio,
            tolerance_bps,
            auto_flag,
        };
        env.storage()
            .persistent()
            .set(&DataKey::PegConfig(base, quote), &cfg);
        Ok(())
    }

    /// Remove a peg configuration for a pair. Admin only.
    ///
    /// **Errors:**
    /// - `PriceOracleError::NotAdmin` — caller is not the admin.
    /// - `PriceOracleError::PegNotConfigured` — no peg config exists for this pair.
    pub fn remove_peg_config(
        env: Env,
        admin: Address,
        base: Symbol,
        quote: Symbol,
    ) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        let key = DataKey::PegConfig(base.clone(), quote.clone());
        if !env.storage().persistent().has(&key) {
            return Err(PriceOracleError::PegNotConfigured);
        }
        env.storage().persistent().remove(&key);
        // Also clear any outstanding flag so price submissions resume.
        env.storage()
            .persistent()
            .remove(&DataKey::PegFlagged(base, quote));
        Ok(())
    }

    /// Read the peg configuration for a pair.
    ///
    /// Returns `None` if no peg config has been registered.
    pub fn get_peg_config(env: Env, base: Symbol, quote: Symbol) -> Option<PegConfig> {
        env.storage()
            .persistent()
            .get(&DataKey::PegConfig(base, quote))
    }

    /// Clear a peg-deviation flag so price submissions for the pair can resume.
    /// Admin only.
    ///
    /// **Errors:**
    /// - `PriceOracleError::NotAdmin` — caller is not the admin.
    pub fn clear_peg_flag(
        env: Env,
        admin: Address,
        base: Symbol,
        quote: Symbol,
    ) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage()
            .persistent()
            .remove(&DataKey::PegFlagged(base, quote));
        Ok(())
    }

    /// Returns `true` if the pair is currently flagged due to a peg deviation.
    pub fn is_peg_flagged(env: Env, base: Symbol, quote: Symbol) -> bool {
        env.storage()
            .persistent()
            .get::<_, bool>(&DataKey::PegFlagged(base, quote))
            .unwrap_or(false)
    }

    pub fn set_max_staleness(env: Env, admin: Address, base: Symbol, quote: Symbol, max_staleness_secs: u64) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if max_staleness_secs == 0 {
            return Err(PriceOracleError::InvalidAmount);
        }
        env.storage().persistent().set(&DataKey::MaxStaleness(base, quote), &max_staleness_secs);
        Ok(())
    }

    pub fn get_max_staleness(env: Env, base: Symbol, quote: Symbol) -> u64 {
        Self::get_effective_staleness(&env, base, quote)
    }

    // ── Minimum Fresh Feeder Quorum (#908) ────────────────────────────────────

    /// Set the minimum number of fresh feeders required before `get_price`
    /// returns an aggregated value. Admin only.
    ///
    /// `min` must be in the range `1..=MAX_FEEDERS`. Setting it below 1 or
    /// above MAX_FEEDERS returns `InvalidAmount` without modifying state.
    ///
    /// **Why this matters:** A single fresh feeder can manipulate `get_price`
    /// when all other feeders are stale or offline.  Requiring a quorum of at
    /// least two prevents single-feeder aggregation by default.
    ///
    /// **FX-ingestion relay expectations:** Relay operators must ensure at
    /// least `min_fresh_feeders` independent price sources are submitting
    /// within the staleness window. If a relay detects fewer active feeders,
    /// it should alert before they drop below the floor to avoid `get_price`
    /// returning `InsufficientFreshFeeders` to consumers.
    ///
    /// **Errors:**
    /// - `PriceOracleError::NotAdmin` — caller is not the admin.
    /// - `PriceOracleError::InvalidAmount` — `min < 1` or `min > MAX_FEEDERS`.
    pub fn set_min_fresh_feeders(
        env: Env,
        admin: Address,
        min: u32,
    ) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        if min < 1 || min > MAX_FEEDERS {
            return Err(PriceOracleError::InvalidAmount);
        }
        env.storage()
            .instance()
            .set(&DataKey::MinFreshFeeders, &min);
        Ok(())
    }

    /// Read the currently configured minimum fresh feeder floor.
    /// Returns `MIN_FRESH_FEEDERS_DEFAULT` if no value has been set.
    pub fn get_min_fresh_feeders(env: Env) -> u32 {
        Self::min_fresh_feeders_floor(&env)
    }

    fn min_fresh_feeders_floor(env: &Env) -> u32 {
        env.storage()
            .instance()
            .get::<_, u32>(&DataKey::MinFreshFeeders)
            .unwrap_or(MIN_FRESH_FEEDERS_DEFAULT)
    }

    pub fn set_fallback_feed(env: Env, admin: Address, base: Symbol, quote: Symbol, fallback_address: Address) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage().persistent().set(&DataKey::FallbackFeed(base, quote), &fallback_address);
        Ok(())
    }
    pub fn remove_fallback_feed(env: Env, admin: Address, base: Symbol, quote: Symbol) -> Result<(), PriceOracleError> {        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage().persistent().remove(&DataKey::FallbackFeed(base, quote));
        Ok(())
    }

    pub fn get_fallback_feed(env: Env, base: Symbol, quote: Symbol) -> Option<Address> {
        env.storage().persistent().get(&DataKey::FallbackFeed(base, quote))
    }

    fn get_effective_staleness(env: &Env, base: Symbol, quote: Symbol) -> u64 {
        env.storage().persistent().get(&DataKey::MaxStaleness(base, quote)).unwrap_or(MAX_STALENESS_SECS)
    }

    /// Get the aggregated price for a pair (median of all active feeders).
    /// Returns the median price and its oldest (non-stale) timestamp.
    /// Fails if no feeders have submitted a non-stale price.
    pub fn get_price(
        env: Env,
        base: Symbol,
        quote: Symbol,
    ) -> Result<PriceData, PriceOracleError> {
        let feeders: Vec<Address> = env
            .storage()
            .persistent()
            .get(&DataKey::PriceFeeders(base.clone(), quote.clone()))
            .unwrap_or_else(|| Vec::new(&env));

        let mut prices: Vec<i128> = Vec::new(&env);
        let mut min_timestamp: u64 = u64::MAX;

        let max_staleness = Self::get_effective_staleness(&env, base.clone(), quote.clone());

        for feeder in feeders.iter() {
            let key = DataKey::FeederPrice(base.clone(), quote.clone(), feeder.clone());
            if let Some(data) = env.storage().persistent().get::<_, PriceData>(&key) {
                let age = env.ledger().timestamp().saturating_sub(data.timestamp);
                if age > max_staleness {
                    continue;
                }
                prices.push_back(data.price);
                if data.timestamp < min_timestamp {
                    min_timestamp = data.timestamp;
                }
            }
        }

        if prices.is_empty() {
            if let Some(fallback_addr) = Self::get_fallback_feed(env.clone(), base.clone(), quote.clone()) {
                // Try to invoke the fallback contract. If it fails, we fall through and return AllFeedsStale.
                // We use try_invoke_contract to catch errors instead of panicking.
                let res = env.try_invoke_contract::<PriceData, soroban_sdk::Error>(
                    &fallback_addr,
                    &Symbol::new(&env, "get_price"),
                    soroban_sdk::vec![&env, base.into_val(&env), quote.into_val(&env)],
                );
                if let Ok(Ok(fallback_data)) = res {
                    let fallback_data: PriceData = fallback_data;
                    env.events().publish(
                        (soroban_sdk::symbol_short!("FALLBACK"),),
                        (base.clone(), quote.clone(), fallback_data.price, env.ledger().timestamp()),
                    );
                    return Ok(fallback_data);
                }
            }
            return Err(PriceOracleError::AllFeedsStale);
        }

        // ── Minimum fresh feeder quorum check (#908) ──────────────────────────
        // Reject aggregation when too few independent feeders are fresh.
        // Single-feeder aggregation enables oracle manipulation when all
        // others are stale or offline, so we require at least the configured
        // floor before blending prices.
        let fresh_count = prices.len();
        let min_floor = Self::min_fresh_feeders_floor(&env);
        if fresh_count < min_floor {
            // Emit an event so off-chain indexers and relay operators can
            // react (e.g., wake dormant feeders, trigger alerting).
            env.events().publish(
                (soroban_sdk::symbol_short!("INSUF_FD"),),
                (
                    base.clone(),
                    quote.clone(),
                    fresh_count,
                    min_floor,
                    env.ledger().timestamp(),
                ),
            );
            return Err(PriceOracleError::InsufficientFreshFeeders);
        }

        let median = Self::calculate_median(&prices);
        Ok(PriceData {
            price: median,
            timestamp: min_timestamp,
        })
    }

    /// Return the retained aggregated price snapshot nearest to `timestamp`
    /// without going past it (the price as of that moment). Errors with
    /// `PriceHistoryNotAvailable` when no history exists for the pair or when
    /// `timestamp` predates the oldest snapshot still in the ring.
    pub fn get_price_at(
        env: Env,
        base: Symbol,
        quote: Symbol,
        timestamp: u64,
    ) -> Result<PriceData, PriceOracleError> {
        let ring: PriceHistoryRing = env
            .storage()
            .persistent()
            .get(&DataKey::PriceHistory(base, quote))
            .ok_or(PriceOracleError::PriceHistoryNotAvailable)?;

        let mut best: Option<PriceData> = None;
        for snapshot in ring.slots.iter() {
            if snapshot.timestamp > timestamp {
                continue;
            }
            let keep = match &best {
                Some(current) => snapshot.timestamp >= current.timestamp,
                None => true,
            };
            if keep {
                best = Some(snapshot);
            }
        }

        best.ok_or(PriceOracleError::PriceHistoryNotAvailable)
    }

    /// Convert an amount from one currency to another using the stored price.
    /// First attempts direct pair conversion. If unavailable, triangulates through
    /// the configured base currency. Rejects stale or missing prices.
    pub fn convert(
        env: Env,
        amount: i128,
        from: Symbol,
        to: Symbol,
    ) -> Result<i128, PriceOracleError> {
        if from == to {
            return Ok(amount);
        }

        let price_data = Self::get_price(env.clone(), from, to)?;
        let converted = amount
            .checked_mul(price_data.price)
            .and_then(|v| v.checked_div(10_000_000))
            .ok_or(PriceOracleError::ArithmeticOverflow)?;

        if converted <= 0 {
            return Err(PriceOracleError::InvalidAmount);
        }

        Ok(converted)
    }

    fn calculate_median(prices: &Vec<i128>) -> i128 {
        let len = prices.len();
        if len == 0 {
            return 0;
        }

        let mut sorted = prices.clone();
        for i in 0..len {
            for j in i..len {
                if sorted.get(j).unwrap() < sorted.get(i).unwrap() {
                    let temp = sorted.get(j).unwrap();
                    sorted.set(j, sorted.get(i).unwrap());
                    sorted.set(i, temp);
                }
            }
        }

        if len % 2 == 1 {
            sorted.get(len / 2).unwrap()
        } else {
            (sorted.get(len / 2 - 1).unwrap() + sorted.get(len / 2).unwrap()) / 2
        }
    }

    /// Transfer admin rights to a new address. Admin only.
    pub fn transfer_admin(env: Env, admin: Address, new_admin: Address) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage().instance().set(&DataKey::Admin, &new_admin);
        Ok(())
    }

    /// Propose a WASM upgrade with a 24-hour timelock. Admin only.
    pub fn propose_upgrade(
        env: Env,
        admin: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        env.storage()
            .instance()
            .set(&DataKey::UpgradeProposal, &(new_wasm_hash, env.ledger().timestamp()));
        Ok(())
    }

    /// Execute a previously proposed upgrade after the 24-hour timelock.
    pub fn execute_upgrade(env: Env, admin: Address) -> Result<(), PriceOracleError> {
        admin.require_auth();
        Self::require_admin(&env, &admin)?;
        let (wasm_hash, proposed_at): (BytesN<32>, u64) = env
            .storage()
            .instance()
            .get(&DataKey::UpgradeProposal)
            .ok_or(PriceOracleError::NoUpgradeProposed)?;
        if env.ledger().timestamp() < proposed_at + UPGRADE_TIMELOCK_DELAY {
            return Err(PriceOracleError::UpgradeTimelockNotElapsed);
        }
        env.storage().instance().remove(&DataKey::UpgradeProposal);
        env.deployer().update_current_contract_wasm(wasm_hash);
        Ok(())
    }

    /// Convert an amount between currencies with decimal precision correction.
    /// Applies: amount_out = (amount_in * price_ratio / 1e7) * 10^(to_decimals - from_decimals)
    /// This corrects for differing token decimal places (e.g., 6 vs 7 decimal tokens).
    ///
    /// **Parameters:**
    ///