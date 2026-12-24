//! Isolated dispute fixture. The resolution and escrow APIs are independent:
//! the companion escrow uses a mock pool, never an invented resolution hook.
use kora_dispute_escrow::{DisputeEscrowContract, DisputeEscrowContractClient};
use kora_dispute_resolution::{DisputeResolutionContract, DisputeResolutionContractClient};
use kora_shared::types::MultisigConfig;
use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, EnvTestConfig, Ledger, LedgerInfo},
    token::StellarAssetClient,
    Address, Env, Vec,
};

#[contract]
pub struct FuzzDisputeAccess;

#[contractimpl]
impl FuzzDisputeAccess {
    // Fixture controls, deliberately outside the production authorization model.
    pub fn configure(env: Env, signer: Address, paused: bool, enabled: bool) {
        env.storage().instance().set(&0u32, &signer);
        env.storage().instance().set(&1u32, &paused);
        env.storage().instance().set(&2u32, &enabled);
    }

    pub fn is_paused(env: Env) -> bool {
        env.storage().instance().get(&1u32).unwrap()
    }

    pub fn get_multisig_config(env: Env) -> MultisigConfig {
        let mut signers = Vec::new(&env);
        if env.storage().instance().get::<_, bool>(&2u32).unwrap() {
            signers.push_back(env.storage().instance().get::<_, Address>(&0u32).unwrap());
        }
        MultisigConfig {
            signers,
            threshold: 1,
        }
    }
}
use super::pool::{FuzzDisputePool, FuzzDisputePoolClient};

/// Outcome of a dispute harness scenario.
///
/// On failure the result carries the contract error code and the name of the
/// call that produced it, so fuzz targets can report which step failed instead
/// of collapsing everything into a boolean.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisputeHarnessError {
    /// Contract error code returned by the failing call.
    pub error_code: u32,
    /// Name of the harness call that failed (e.g. `"initialize"`, `"resolve"`).
    pub call: &'static str,
}

pub type DisputeHarnessResult = Result<(), DisputeHarnessError>;

pub struct DisputeHarness {
    pub env: Env,
    pub resolution: DisputeResolutionContractClient<'static>,
    pub escrow: DisputeEscrowContractClient<'static>,
    pub access: FuzzDisputeAccessClient<'static>,
    pub pool: FuzzDisputePoolClient<'static>,
    pub token: Address,
    /// Admin (not a signer), governance signer/investor, payer, outsider.
    pub actors: [Address; 4],
}

impl DisputeHarness {
    pub fn deploy() -> Self {
        let mut env = Env::default();
        env.set_config(EnvTestConfig {
            capture_snapshot_at_drop: false,
        });
        env.mock_all_auths();
        env.ledger().set(LedgerInfo {
            timestamp: 100,
            protocol_version: 21,
            sequence_number: 1,
            network_id: Default::default(),
            base_reserve: 10,
            min_temp_entry_ttl: 1_000,
            min_persistent_entry_ttl: 1_000,
            max_entry_ttl: 1_000_000,
        });
        let actors: [Address; 4] = core::array::from_fn(|_| Address::generate(&env));
        let access_id = env.register_contract(None, FuzzDisputeAccess);
        let resolution_id = env.register_contract(None, DisputeResolutionContract);
        let escrow_id = env.register_contract(None, DisputeEscrowContract);
        let pool_id = env.register_contract(None, FuzzDisputePool);
        let access = FuzzDisputeAccessClient::new(&env, &access_id);
        let resolution = DisputeResolutionContractClient::new(&env, &resolution_id);
        let escrow = DisputeEscrowContractClient::new(&env, &escrow_id);
        let pool = FuzzDisputePoolClient::new(&env, &pool_id);
        let token = env
            .register_stellar_asset_contract_v2(actors[0].clone())
            .address();
        StellarAssetClient::new(&env, &token).mint(&actors[2], &1_000);
        access.configure(&actors[1], &false, &true);
        resolution.initialize(&actors[0], &access_id);
        pool.configure(&token, &actors[2], &actors[1], &escrow_id);
        escrow.initialize(&actors[0], &pool_id);
        Self {
            env,
            resolution,
            escrow,
            access,
            pool,
            token,
            actors,
        }
    }

    /// Runs the dispute scenario against the deployed fixture, invoking each
    /// contract call through its `try_*` variant and surfacing the contract
    /// error code together with the failing call name.
    pub fn run_dispute_scenario(&self) -> DisputeHarnessResult {
        let admin = &self.actors[0];
        let signer = &self.actors[1];
        let payer = &self.actors[2];
        let outsider = &self.actors[3];

        // Fixture access controls.
        self.access
            .try_configure(signer, &false, &true)
            .map_err(|e| DisputeHarnessError {
                error_code: contract_error_code(&e),
                call: "configure",
            })?;

        // Resolution contract initialization.
        self.resolution
            .try_initialize(admin, &self.access.address)
            .map_err(|e| DisputeHarnessError {
                error_code: contract_error_code(&e),
                call: "initialize",
            })?;

        // Escrow pool configuration and escrow initialization.
        self.pool
            .try_configure(&self.token, payer, signer, &self.escrow.address)
            .map_err(|e| DisputeHarnessError {
                error_code: contract_error_code(&e),
                call: "pool_configure",
            })?;
        self.escrow
            .try_initialize(admin, &self.pool.address)
            .map_err(|e| DisputeHarnessError {
                error_code: contract_error_code(&e),
                call: "escrow_initialize",
            })?;

        // Dispute resolution flow: open, then resolve.
        let dispute_id = self
            .resolution
            .try_open_dispute(payer, &1u32, &100i128)
            .map_err(|e| DisputeHarnessError {
                error_code: contract_error_code(&e),
                call: "open_dispute",
            })?;
        self.resolution
            .try_resolve(admin, &dispute_id, &true)
            .map_err(|e| DisputeHarnessError {
                error_code: contract_error_code(&e),
                call: "resolve",
            })?;

        // Outsider must not be able to resolve; a rejection here is expected
        // and is not treated as a harness failure.
        let _ = self.resolution.try_resolve(outsider, &dispute_id, &true);

        Ok(())
    }
}

/// Extracts the numeric contract error code from a Soroban `try_*` error.
fn contract_error_code<E: core::fmt::Debug>(err: &E) -> u32 {
    // Soroban wraps contract errors in `InvokeError::Contract(code)`; the
    // debug representation is stable enough for fuzz reporting and avoids
    // depending on the exact error enum shape.
    let rendered = format!("{err:?}");
    if let Some(rest) = rendered.split("Contract(").nth(1) {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(code) = digits.parse::<u32>() {
            return code;
        }
    }
    0
}
