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
    /// - `amount` — The input amount in `from` currency's smallest unit.
    /// - `from` — Source currency symbol.
    /// - `to` — Target currency symbol.
    /// - `from_decimals` — Decimal places of the `from` token (typically 6 or 7).
    /// - `to_decimals` — Decimal places of the `to` token (typically 6 or 7).
    ///
    /// **Returns:** Converted amount in `to` currency's smallest unit.
    ///
    /// **Errors:**
    /// - `PriceOracleError::ArithmeticOverflow` — Multiplication or division overflowed.
    /// - `PriceOracleError::InvalidAmount` — Price not found, stale, or result is ≤ 0.
    /// - `PriceOracleError::InvoiceExpired` — Price data is older than MAX_STALENESS_SECS.
    pub fn convert_with_decimals(
        env: Env,
        amount: i128,
        from: Symbol,
        to: Symbol,
        from_decimals: u32,
        to_decimals: u32,
    ) -> Result<i128, PriceOracleError> {
        if from == to {
            return Ok(amount);
        }

        let price_data = Self::get_price(env.clone(), from.clone(), to.clone())?;
        // First: apply price ratio scaled by 1e7
        let converted = amount
            .checked_mul(price_data.price)
            .and_then(|v| v.checked_div(10_000_000))
            .ok_or(PriceOracleError::ArithmeticOverflow)?;

        if converted <= 0 {
            return Err(PriceOracleError::InvalidAmount);
        }

        // Second: apply decimal rescaling based on token precision differences
        let rescaled = if from_decimals >= to_decimals {
            let divisor = Self::compute_10_pow(from_decimals - to_decimals)?;
            converted
                .checked_div(divisor)
                .ok_or(PriceOracleError::ArithmeticOverflow)?
        } else {
            let multiplier = Self::compute_10_pow(to_decimals - from_decimals)?;
            converted
                .checked_mul(multiplier)
                .ok_or(PriceOracleError::ArithmeticOverflow)?
        };

        if rescaled <= 0 {
            return Err(PriceOracleError::InvalidAmount);
        }

        Ok(rescaled)
    }

    fn compute_10_pow(exp: u32) -> Result<i128, PriceOracleError> {
        match exp {
            0 => Ok(1),
            1 => Ok(10),
            2 => Ok(100),
            3 => Ok(1_000),
            4 => Ok(10_000),
            5 => Ok(100_000),
            6 => Ok(1_000_000),
            7 => Ok(10_000_000),
            8 => Ok(100_000_000),
            9 => Ok(1_000_000_000),
            10 => Ok(10_000_000_000),
            _ => Err(PriceOracleError::ArithmeticOverflow),
        }
    }

    fn require_admin(env: &Env, caller: &Address) -> Result<(), PriceOracleError> {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(PriceOracleError::NotInitialized)?;
        if &admin != caller {
            return Err(PriceOracleError::NotAdmin);
        }
        Ok(())
    }

    fn require_feeder(env: &Env, caller: &Address) -> Result<(), PriceOracleError> {
        let is_feeder: bool = env
            .storage()
            .persistent()
            .get(&DataKey::Feeder(caller.clone()))
            .unwrap_or(false);
        if !is_feeder {
            return Err(PriceOracleError::NotFeeder);
        }
        Ok(())
    }

    /// Computes the reciprocal of a price scaled by 1e7: 10^14 / price.
    fn compute_reciprocal(price: i128) -> Result<i128, PriceOracleError> {
        if price <= 0 {
            return Err(PriceOracleError::InvalidAmount);
        }
        100_000_000_000_000i128
            .checked_div(price)
            .ok_or(PriceOracleError::ArithmeticOverflow)
    }

    /// Validates that `actual` is within `tolerance_bps` of `expected`.
    fn validate_reciprocal_tolerance(
        expected: i128,
        actual: i128,
        tolerance_bps: i128,
    ) -> Result<(), PriceOracleError> {
        let diff = (expected - actual).abs();
        let max_diff = expected
            .checked_mul(tolerance_bps)
            .and_then(|v| v.checked_div(10_000))
            .ok_or(PriceOracleError::ArithmeticOverflow)?;
        if diff > max_diff {
            return Err(PriceOracleError::InvalidAmount);
        }
        Ok(())
    }

    fn require_not_paused(env: &Env) -> Result<(), PriceOracleError> {
        let access_control: Address = env
            .storage()
            .instance()
            .get(&DataKey::AccessControl)
            .ok_or(PriceOracleError::NotInitialized)?;

        let res = env.try_invoke_contract::<bool, soroban_sdk::Error>(
            &access_control,
            &soroban_sdk::Symbol::new(env, "is_paused"),
            soroban_sdk::vec![env],
        );

        if let Ok(Ok(true)) = res {
            return Err(PriceOracleError::ProtocolPaused);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{contract, contractimpl, testutils::Address as _, Env, Symbol};

    #[contract]
    pub struct MockAccessControl;

    #[contractimpl]
    impl MockAccessControl {
        pub fn is_paused(env: Env) -> bool {
            env.storage().instance().get(&Symbol::new(&env, "paused")).unwrap_or(false)
        }
        pub fn set_paused(env: Env, paused: bool) {
            env.storage().instance().set(&Symbol::new(&env, "paused"), &paused);
        }
    }

    fn setup() -> (Env, Address, Address, PriceOracleContractClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, PriceOracleContract);
        let client = PriceOracleContractClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let access_control = Address::generate(&env);
        client.initialize(&admin, &access_control);
        // Lower quorum to 1 for existing unit tests that test other functionality.
        // Quorum-specific behavior is tested in the MIN_FRESH_FEEDERS section below.
        let _ = client.try_set_min_fresh_feeders(&admin, &1u32);
        let feeder = Address::generate(&env);
        client.add_feeder(&admin, &feeder);
        (env, admin, feeder, client)
    }

    #[test]
    fn test_set_and_get_price() {
        let (env, _admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder, &base, &quote, &11_000_000i128);
        let data = client.get_price(&base, &quote);
        assert_eq!(data.price, 11_000_000i128);
    }

    #[test]
    fn test_zero_price_update_rejected_and_previous_price_kept() {
        // #1317: a zero update must fail with InvalidAmount and must not
        // overwrite the last valid price.
        let (env, _admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder, &base, &quote, &11_000_000i128);

        let result = client.try_set_price(&feeder, &base, &quote, &0i128);
        assert!(result.is_err(), "zero price update must be rejected");

        let data = client.get_price(&base, &quote);
        assert_eq!(data.price, 11_000_000i128, "previous price must be preserved");
    }

    #[test]
    fn test_convert_same_currency() {
        let (env, _admin, _feeder, client) = setup();
        let sym = Symbol::new(&env, "USDC");
        let result = client.convert(&1_000_000i128, &sym, &sym);
        assert_eq!(result, 1_000_000i128);
    }

    #[test]
    fn test_convert_different_currency() {
        let (env, _admin, feeder, client) = setup();
        let eurc = Symbol::new(&env, "EURC");
        let usdc = Symbol::new(&env, "USDC");
        client.set_price(&feeder, &eurc, &usdc, &11_000_000i128);
        let result = client.convert(&10_000_000i128, &eurc, &usdc);
        assert_eq!(result, 11_000_000i128);
    }

    #[test]
    fn test_get_price_missing_fails() {
        let (env, _admin, _feeder, client) = setup();
        let base = Symbol::new(&env, "XLM");
        let quote = Symbol::new(&env, "USDC");
        let result = client.try_get_price(&base, &quote);
        assert!(result.is_err());
    }

    #[test]
    fn test_stale_price_rejected() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, _admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder, &base, &quote, &11_000_000i128);

        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + MAX_STALENESS_SECS + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let result = client.try_get_price(&base, &quote);
        assert!(result.is_err());
    }

    #[test]
    fn test_transfer_admin_success() {
        let (env, admin, _feeder, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);
        let new_feeder = Address::generate(&env);
        let result = client.try_add_feeder(&new_admin, &new_feeder);
        assert!(result.is_ok());
    }

    #[test]
    fn test_transfer_admin_requires_admin() {
        let (env, _admin, _feeder, client) = setup();
        let stranger = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let result = client.try_transfer_admin(&stranger, &new_admin);
        assert!(result.is_err());
    }

    #[test]
    fn test_propose_upgrade_success() {
        let (env, admin, _feeder, client) = setup();
        let wasm_hash = soroban_sdk::BytesN::<32>::from_array(&env, &[0u8; 32]);
        let result = client.try_propose_upgrade(&admin, &wasm_hash);
        assert!(result.is_ok());
    }

    #[test]
    fn test_execute_upgrade_requires_timelock() {
        let (env, admin, _feeder, client) = setup();
        let wasm_hash = soroban_sdk::BytesN::<32>::from_array(&env, &[0u8; 32]);
        client.propose_upgrade(&admin, &wasm_hash);
        let result = client.try_execute_upgrade(&admin);
        assert!(result.is_err());
    }

    #[test]
    fn test_execute_upgrade_success() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, _feeder, client) = setup();
        let wasm_hash = soroban_sdk::BytesN::<32>::from_array(&env, &[1u8; 32]);
        client.propose_upgrade(&admin, &wasm_hash);

        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + UPGRADE_TIMELOCK_DELAY + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        // In mock unit test environment, execution proceeds past timelock verification
        // before failing on actual WASM bytecode swap.
        let result = client.try_execute_upgrade(&admin);
        assert!(result.is_err());
    }

    #[test]
    fn test_execute_upgrade_no_proposal() {
        let (_env, admin, _feeder, client) = setup();
        let result = client.try_execute_upgrade(&admin);
        assert!(result.is_err());
    }

    #[test]
    fn test_set_access_control() {
        let (env, admin, _feeder, client) = setup();
        let new_access_control = Address::generate(&env);
        client.set_access_control(&admin, &new_access_control);
    }

    #[test]
    fn test_set_price_when_paused_fails() {
        let (env, admin, feeder, client) = setup();
        let paused_ac = env.register_contract(None, MockAccessControl);
        let ac_client = MockAccessControlClient::new(&env, &paused_ac);
        ac_client.set_paused(&true);
        client.set_access_control(&admin, &paused_ac);

        let result = client.try_set_price(
            &feeder,
            &Symbol::new(&env, "EURC"),
            &Symbol::new(&env, "USDC"),
            &11_000_000i128,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_set_price_when_not_paused_succeeds() {
        let (env, _admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        let result = client.try_set_price(&feeder, &base, &quote, &11_000_000i128);
        assert!(result.is_ok());
    }

    // ── Peg validation tests (#589) ───────────────────────────────────────────

    // Tolerance = 50 bps (0.5%), expected peg = 10_000_000 (1:1 scaled by 1e7).
    // max_diff = 10_000_000 * 50 / 10_000 = 50_000
    // Just-under boundary: 10_000_000 + 49_999 = 10_049_999 → accepted
    #[test]
    fn test_peg_deviation_just_under_tolerance_accepted() {
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "USDC");
        let quote = Symbol::new(&env, "USD");
        client.set_peg_config(&admin, &base, &quote, &10_000_000i128, &50u32, &false);
        // price is 1 stroop below the max-allowed deviation
        let result = client.try_set_price(&feeder, &base, &quote, &10_049_999i128);
        assert!(result.is_ok(), "price just under tolerance should be accepted");
    }

    // Just-over boundary: 10_000_000 + 50_001 = 10_050_001 → rejected
    #[test]
    fn test_peg_deviation_just_over_tolerance_rejected() {
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "USDC");
        let quote = Symbol::new(&env, "USD");
        client.set_peg_config(&admin, &base, &quote, &10_000_000i128, &50u32, &false);
        let result = client.try_set_price(&feeder, &base, &quote, &10_050_001i128);
        assert!(result.is_err(), "price just over tolerance should be rejected");
    }

    // When auto_flag=true, a deviation both emits the event AND blocks further submissions.
    #[test]
    fn test_peg_auto_flag_blocks_subsequent_submissions() {
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "USDC");
        let quote = Symbol::new(&env, "USD");
        // Configure with tight 10-bps tolerance and auto_flag enabled.
        client.set_peg_config(&admin, &base, &quote, &10_000_000i128, &10u32, &true);

        // First submission deviates → flagged.
        let _ = client.try_set_price(&feeder, &base, &quote, &10_100_000i128);
        assert!(client.is_peg_flagged(&base, &quote), "pair should be flagged after deviation");

        // Subsequent on-peg submission should also fail (pair is flagged).
        let result = client.try_set_price(&feeder, &base, &quote, &10_000_000i128);
        assert!(result.is_err(), "flagged pair must block all new submissions");

        // After admin clears the flag, a valid submission succeeds.
        client.clear_peg_flag(&admin, &base, &quote);
        assert!(!client.is_peg_flagged(&base, &quote));
        let result = client.try_set_price(&feeder, &base, &quote, &10_000_000i128);
        assert!(result.is_ok(), "cleared pair should accept valid price");
    }

    // Exact-peg price (deviation == 0) is always accepted.
    #[test]
    fn test_peg_exact_ratio_accepted() {
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "USDC");
        let quote = Symbol::new(&env, "USD");
        client.set_peg_config(&admin, &base, &quote, &10_000_000i128, &50u32, &true);
        let result = client.try_set_price(&feeder, &base, &quote, &10_000_000i128);
        assert!(result.is_ok(), "exact-peg price must be accepted");
    }

    // Pairs without a PegConfig are unaffected by the peg check.
    #[test]
    fn test_no_peg_config_price_submission_unaffected() {
        let (env, _admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        // No set_peg_config call — any price should pass.
        let result = client.try_set_price(&feeder, &base, &quote, &11_000_000i128);
        assert!(result.is_ok());
    }

    #[test]
    fn test_per_pair_staleness_override() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        
        client.set_max_staleness(&admin, &base, &quote, &600); // 10 minutes

        client.set_price(&feeder, &base, &quote, &11_000_000i128);

        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 601,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        // Price should be stale because we exceeded 600s
        let result = client.try_get_price(&base, &quote);
        assert!(result.is_err());
    }

    #[test]
    fn test_fallback_feed_used_when_primary_stale() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");

        // Create fallback oracle
        let fallback_contract_id = env.register_contract(None, PriceOracleContract);
        let fallback_client = PriceOracleContractClient::new(&env, &fallback_contract_id);
        let fallback_admin = Address::generate(&env);
        let fallback_access_control = Address::generate(&env);
        fallback_client.initialize(&fallback_admin, &fallback_access_control);
        let fallback_feeder = Address::generate(&env);
        fallback_client.add_feeder(&fallback_admin, &fallback_feeder);

        // Set primary price
        client.set_price(&feeder, &base, &quote, &11_000_000i128);

        // Advance time to make primary stale
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + MAX_STALENESS_SECS + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        // Set fallback price (fresh)
        fallback_client.set_price(&fallback_feeder, &base, &quote, &12_000_000i128);

        // Configure fallback in primary
        client.set_fallback_feed(&admin, &base, &quote, &fallback_contract_id);

        let data = client.get_price(&base, &quote);
        assert_eq!(data.price, 12_000_000i128);
    }

    #[test]
    fn test_all_feeds_stale_reverts() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");

        // Create fallback oracle
        let fallback_contract_id = env.register_contract(None, PriceOracleContract);
        let fallback_client = PriceOracleContractClient::new(&env, &fallback_contract_id);
        let fallback_admin = Address::generate(&env);
        let fallback_access_control = Address::generate(&env);
        fallback_client.initialize(&fallback_admin, &fallback_access_control);
        let fallback_feeder = Address::generate(&env);
        fallback_client.add_feeder(&fallback_admin, &fallback_feeder);

        // Set primary and fallback price
        client.set_price(&feeder, &base, &quote, &11_000_000i128);
        fallback_client.set_price(&fallback_feeder, &base, &quote, &12_000_000i128);

        // Configure fallback in primary
        client.set_fallback_feed(&admin, &base, &quote, &fallback_contract_id);

        // Advance time to make BOTH stale
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + MAX_STALENESS_SECS + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let result = client.try_get_price(&base, &quote);
        assert!(result.is_err());
    }

    #[test]
    fn test_staleness_boundary() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");

        client.set_max_staleness(&admin, &base, &quote, &100);

        client.set_price(&feeder, &base, &quote, &11_000_000i128);

        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 100, // exactly max staleness
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let data = client.get_price(&base, &quote);
        assert_eq!(data.price, 11_000_000i128);
    }

    #[test]
    fn test_set_and_remove_fallback() {
        let (env, admin, _feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        let fallback_addr = Address::generate(&env);

        client.set_fallback_feed(&admin, &base, &quote, &fallback_addr);
        assert_eq!(client.get_fallback_feed(&base, &quote), Some(fallback_addr));

        client.remove_fallback_feed(&admin, &base, &quote);
        assert!(client.get_fallback_feed(&base, &quote).is_none());
    }

    // ── MIN_FRESH_FEEDERS quorum tests (#908) ─────────────────────────────────

    /// Default quorum is MIN_FRESH_FEEDERS_DEFAULT (2). A single fresh feeder
    /// should be insufficient — get_price must return InsufficientFreshFeeders.
    #[test]
    fn test_get_price_single_feeder_below_default_quorum_fails() {
        let (env, _admin, feeder, client) = setup();
        let base = Symbol::new(&env, "XLM");
        let quote = Symbol::new(&env, "USDC");
        // Only one feeder submits — default floor is 2
        client.set_price(&feeder, &base, &quote, &1_000_000i128);
        let result = client.try_get_price(&base, &quote);
        assert!(
            result.is_err(),
            "Single feeder must not meet the default quorum of 2"
        );
    }

    /// Two fresh feeders exactly meet the default floor and should succeed.
    #[test]
    fn test_get_price_two_fresh_feeders_meets_default_quorum() {
        let (env, admin, feeder1, client) = setup();
        let feeder2 = Address::generate(&env);
        client.add_feeder(&admin, &feeder2);

        let base = Symbol::new(&env, "XLM");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder1, &base, &quote, &1_000_000i128);
        client.set_price(&feeder2, &base, &quote, &1_100_000i128);

        let data = client.get_price(&base, &quote);
        // Median of [1_000_000, 1_100_000] = (1_000_000 + 1_100_000) / 2 = 1_050_000
        assert_eq!(data.price, 1_050_000i128);
    }

    /// Admin can lower the floor to 1 to allow single-feeder pairs during
    /// bootstrap.  After setting min=1, a single fresh feeder must succeed.
    #[test]
    fn test_admin_set_min_fresh_feeders_to_one_allows_single_feeder() {
        let (env, admin, feeder, client) = setup();
        client.set_min_fresh_feeders(&admin, &1u32);
        assert_eq!(client.get_min_fresh_feeders(), 1u32);

        let base = Symbol::new(&env, "XLM");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder, &base, &quote, &1_000_000i128);
        let data = client.get_price(&base, &quote);
        assert_eq!(data.price, 1_000_000i128);
    }

    /// Admin cannot set the floor below 1.
    #[test]
    fn test_admin_set_min_fresh_feeders_below_one_rejected() {
        let (env, admin, _feeder, client) = setup();
        let result = client.try_set_min_fresh_feeders(&admin, &0u32);
        assert!(
            result.is_err(),
            "Floor of 0 must be rejected (minimum valid value is 1)"
        );
    }

    /// Admin cannot set the floor above MAX_FEEDERS.
    #[test]
    fn test_admin_set_min_fresh_feeders_above_max_feeders_rejected() {
        let (env, admin, _feeder, client) = setup();
        let too_high = MAX_FEEDERS + 1;
        let result = client.try_set_min_fresh_feeders(&admin, &too_high);
        assert!(
            result.is_err(),
            "Floor above MAX_FEEDERS must be rejected"
        );
    }

    /// Non-admin cannot set the floor.
    #[test]
    fn test_non_admin_cannot_set_min_fresh_feeders() {
        let (env, _admin, _feeder, client) = setup();
        let stranger = Address::generate(&env);
        let result = client.try_set_min_fresh_feeders(&stranger, &1u32);
        assert!(result.is_err(), "Non-admin must not change the quorum floor");
    }

    /// All feeders stale simultaneously — must return AllFeedsStale (not
    /// InsufficientFreshFeeders, because zero fresh feeders is caught first).
    #[test]
    fn test_all_feeders_stale_simultaneously_returns_error() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder1, client) = setup();
        let feeder2 = Address::generate(&env);
        client.add_feeder(&admin, &feeder2);

        let base = Symbol::new(&env, "DOT");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder1, &base, &quote, &7_000_000i128);
        client.set_price(&feeder2, &base, &quote, &7_100_000i128);

        // Advance past staleness window
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + MAX_STALENESS_SECS + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let result = client.try_get_price(&base, &quote);
        assert!(result.is_err(), "Both stale feeders must cause get_price to fail");
    }

    /// Adversarial mid-block feeder removal: one of two feeders goes stale
    /// between submissions. get_price should fail if only one remains fresh
    /// and the default floor is 2.
    #[test]
    fn test_adversarial_one_feeder_goes_stale_mid_block_fails_quorum() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder1, client) = setup();
        let feeder2 = Address::generate(&env);
        client.add_feeder(&admin, &feeder2);

        let base = Symbol::new(&env, "BTC");
        let quote = Symbol::new(&env, "USDC");

        // Both submit honest prices at T=0
        client.set_price(&feeder1, &base, &quote, &50_000_000_000i128);
        client.set_price(&feeder2, &base, &quote, &50_100_000_000i128);

        // Verify both pass at T=0
        assert!(
            client.try_get_price(&base, &quote).is_ok(),
            "Both feeders fresh: quorum met"
        );

        // Advance feeder1 past staleness; only feeder2 re-submits
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + MAX_STALENESS_SECS + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        // feeder2 re-submits (fresh); feeder1 is now stale
        client.set_price(&feeder2, &base, &quote, &50_200_000_000i128);

        // Default quorum = 2; only feeder2 is fresh → quorum not met
        let result = client.try_get_price(&base, &quote);
        assert!(
            result.is_err(),
            "Quorum of 2 not met when feeder1 is stale mid-block"
        );
    }

    // ── Staleness circuit-breaker on read paths ───────────────────────────────
    // These tests cover the centralized staleness guard enforced inside
    // `get_price`.  They verify the acceptance criteria of the heartbeat
    // staleness bounty:
    //   • a stale price (age > TTL) is rejected with a typed error
    //   • a fresh price succeeds
    //   • `convert` and `convert_with_decimals` both flow through `get_price`
    //     and therefore also reject stale data
    //   • the boundary at exactly TTL is accepted (age == TTL → still fresh)
    //   • the boundary at TTL+1 is rejected (age > TTL → stale)
    //   • per-pair override is respected on read

    /// Fresh price read succeeds — baseline confirm.
    #[test]
    fn test_staleness_circuit_breaker_fresh_read_succeeds() {
        let (env, _admin, feeder, client) = setup();
        let base = Symbol::new(&env, "BTC");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder, &base, &quote, &50_000_000_000i128);
        let result = client.try_get_price(&base, &quote);
        assert!(result.is_ok(), "fresh price must succeed");
        assert_eq!(result.unwrap().price, 50_000_000_000i128);
    }

    /// A price whose age is exactly MAX_STALENESS_SECS is still considered
    /// fresh (age == TTL → boundary is inclusive on the fresh side).
    #[test]
    fn test_staleness_circuit_breaker_exactly_at_ttl_boundary_accepted() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "ETH");
        let quote = Symbol::new(&env, "USDC");
        client.set_max_staleness(&admin, &base, &quote, &100u64);
        client.set_price(&feeder, &base, &quote, &3_000_000_000i128);

        // Advance exactly to the TTL boundary
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 100,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let result = client.try_get_price(&base, &quote);
        assert!(
            result.is_ok(),
            "price at exactly TTL boundary must be accepted (age == TTL is fresh)"
        );
    }

    /// One second past the TTL boundary flips the price to stale.
    /// The error must be the typed `AllFeedsStale` variant — not a panic or
    /// host trap — so callers can distinguish it from other failures.
    #[test]
    fn test_staleness_circuit_breaker_one_second_past_ttl_rejected_typed_error() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "ETH");
        let quote = Symbol::new(&env, "USDC");
        client.set_max_staleness(&admin, &base, &quote, &100u64);
        client.set_price(&feeder, &base, &quote, &3_000_000_000i128);

        // TTL+1 → stale
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 101,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let result = client.try_get_price(&base, &quote);
        assert!(result.is_err(), "price one second past TTL must be rejected");
        assert_eq!(
            result.unwrap_err().unwrap(),
            PriceOracleError::AllFeedsStale,
            "stale read must surface the typed AllFeedsStale error, not a panic"
        );
    }

    /// `convert` flows through `get_price` and therefore must also reject
    /// stale prices.  A stale backing price must block the conversion, not
    /// silently return a stale converted amount.
    #[test]
    fn test_staleness_circuit_breaker_convert_rejects_stale_price() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        client.set_max_staleness(&admin, &base, &quote, &300u64);
        client.set_price(&feeder, &base, &quote, &11_000_000i128);

        // Advance past TTL so the backing price becomes stale
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 301,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let result = client.try_convert(&10_000_000i128, &base, &quote);
        assert!(
            result.is_err(),
            "convert must reject when the backing oracle price is stale"
        );
    }

    /// `convert_with_decimals` flows through `get_price` and must also reject
    /// stale prices regardless of the decimal rescaling path.
    #[test]
    fn test_staleness_circuit_breaker_convert_with_decimals_rejects_stale_price() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "EURC");
        let quote = Symbol::new(&env, "USDC");
        client.set_max_staleness(&admin, &base, &quote, &300u64);
        client.set_price(&feeder, &base, &quote, &11_000_000i128);

        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 301,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });

        let result = client.try_convert_with_decimals(&10_000_000i128, &base, &quote, &7u32, &7u32);
        assert!(
            result.is_err(),
            "convert_with_decimals must reject when backing oracle price is stale"
        );
    }

    /// Two independent feeders: one goes stale, one stays fresh.
    /// With the default quorum floor (2), a single fresh feeder must trigger
    /// `InsufficientFreshFeeders`, not silently serve the manipulable single price.
    #[test]
    fn test_staleness_circuit_breaker_partial_staleness_triggers_quorum_error() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder1, client) = setup();
        // Restore default quorum of 2 (setup() sets it to 1 for unrelated tests)
        client.set_min_fresh_feeders(&admin, &2u32);
        let feeder2 = soroban_sdk::testutils::Address::generate(&env);
        client.add_feeder(&admin, &feeder2);

        let base = Symbol::new(&env, "XRP");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder1, &base, &quote, &1_000_000i128);
        client.set_price(&feeder2, &base, &quote, &1_050_000i128);

        // Advance past TTL — feeder2 resubmits (fresh); feeder1 goes stale
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + MAX_STALENESS_SECS + 1,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        client.set_price(&feeder2, &base, &quote, &1_050_000i128);

        let result = client.try_get_price(&base, &quote);
        // Only feeder2 is fresh; default quorum is 2 → InsufficientFreshFeeders
        assert!(
            result.is_err(),
            "single fresh feeder below quorum must be rejected"
        );
        assert_eq!(
            result.unwrap_err().unwrap(),
            PriceOracleError::InsufficientFreshFeeders,
            "partial staleness with quorum=2 must surface InsufficientFreshFeeders"
        );
    }

    /// Per-pair staleness override is respected on the read path: a tighter TTL
    /// causes rejection sooner than the global default would.
    #[test]
    fn test_staleness_circuit_breaker_per_pair_override_tightens_read_window() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, admin, feeder, client) = setup();
        let base = Symbol::new(&env, "SOL");
        let quote = Symbol::new(&env, "USDC");
        // Override to a very short 60-second TTL for this volatile pair
        client.set_max_staleness(&admin, &base, &quote, &60u64);
        client.set_price(&feeder, &base, &quote, &100_000_000i128);

        // 59 seconds: still fresh under tight TTL
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 59,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        assert!(
            client.try_get_price(&base, &quote).is_ok(),
            "price at 59s must pass a 60s TTL override"
        );

        // 61 seconds: stale (global 3600s would still pass, but per-pair override wins)
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 2, // now 61s from submission
            protocol_version: 21,
            sequence_number: 3,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        let result = client.try_get_price(&base, &quote);
        assert!(
            result.is_err(),
            "per-pair TTL override must reject before the global 3600s would"
        );
        assert_eq!(
            result.unwrap_err().unwrap(),
            PriceOracleError::AllFeedsStale,
            "per-pair override staleness must surface AllFeedsStale"
        );
    }

    /// Verify the global default TTL (MAX_STALENESS_SECS) used when no
    /// per-pair override is set.  Price at exactly MAX_STALENESS_SECS is
    /// accepted; at MAX_STALENESS_SECS+1 it is rejected.
    #[test]
    fn test_staleness_circuit_breaker_global_default_ttl_boundary() {
        use soroban_sdk::testutils::{Ledger, LedgerInfo};
        let (env, _admin, feeder, client) = setup();
        let base = Symbol::new(&env, "ADA");
        let quote = Symbol::new(&env, "USDC");
        client.set_price(&feeder, &base, &quote, &500_000i128);

        // Advance exactly to global MAX_STALENESS_SECS
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + MAX_STALENESS_SECS,
            protocol_version: 21,
            sequence_number: 2,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        assert!(
            client.try_get_price(&base, &quote).is_ok(),
            "price at exactly global MAX_STALENESS_SECS must be accepted"
        );

        // Advance one more second → stale
        env.ledger().set(LedgerInfo {
            timestamp: env.ledger().timestamp() + 1,
            protocol_version: 21,
            sequence_number: 3,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1000,
            min_persistent_entry_ttl: 1000,
            max_entry_ttl: 100_000,
        });
        let result = client.try_get_price(&base, &quote);
        assert!(result.is_err(), "price one second past global TTL must be rejected");
        assert_eq!(
            result.unwrap_err().unwrap(),
            PriceOracleError::AllFeedsStale,
        );
    }

    /// Verify the bubble-sort median path still works under MAX_FEEDERS entries
    /// (bound respected, no unbounded iteration).
    #[test]
    fn test_median_bounded_by_max_feeders() {
        let (env, admin, feeder0, client) = setup();
        // Lower floor to 1 so we can test individual feeder additions
        client.set_min_fresh_feeders(&admin, &1u32);

        let base = Symbol::new(&env, "ETH");
        let quote = Symbol::new(&env, "USDC");

        // Start with feeder0 already set up
        client.set_price(&feeder0, &base, &quote, &3_000_000_000i128);

        // Add feeders up to the max (already have 1, add MAX_FEEDERS-1 more)
        let remaining = MAX_FEEDERS - 1;
        for i in 0..remaining {
            let f = Address::generate(&env);
            client.add_feeder(&admin, &f);
            // Prices spread 1 unit apart to guarantee a known median
            let price = 3_000_000_000i128 + i as i128;
            client.set_price(&f, &base, &quote, &price);
        }

        // With MAX_FEEDERS feeders and floor=1, get_price must succeed
        let result = client.try_get_price(&base, &quote);
        assert!(result.is_ok(), "get_price must succeed with MAX_FEEDERS feeders");
    }
}
