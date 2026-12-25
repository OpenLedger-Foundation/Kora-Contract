# Fractionalizer Contract

The `fractionalizer` contract splits a single underlying asset (a Stellar asset contract or any token implementing the SAC interface) into fungible fractional shares, and lets holders redeem those shares back for the underlying asset. It tracks per-holder share balances, the total supply of shares, and the underlying asset backing them.

This document describes the public API, storage layout, invariants and error codes implemented in `src/lib.rs`.

---

## Overview

- **Underlying asset**: a token contract address (`asset`) that the fractionalizer holds on behalf of share holders.
- **Shares**: a fungible balance per holder, tracked internally by the contract (the contract does not deploy a separate share token).
- **Deposit / mint**: a depositor transfers underlying tokens into the contract and receives shares at the current exchange rate.
- **Redeem / burn**: a holder burns shares and receives the proportional amount of underlying tokens back.
- **Admin**: an address set at initialization that can configure contract parameters.

All amounts are `i128`, matching the Stellar Asset Contract convention.

---

## Typed client and initialization

The crate exposes a generated typed client (`FractionalizerClient`) via `#[contractclient]`, which is the recommended way to call the contract from Rust:

```rust
use fractionalizer::{FractionalizerClient, FractionalizerError};

let client = FractionalizerClient::new(&env, &contract_id);
```

### `initialize`

```rust
pub fn initialize(
    env: Env,
    admin: Address,
    asset: Address,
) -> Result<(), FractionalizerError>
```

Sets up the contract exactly once.

| Argument | Type | Description |
| --- | --- | --- |
| `admin` | `Address` | Address allowed to perform admin-only operations. Must authorize the call. |
| `asset` | `Address` | Address of the underlying token contract. |

**Returns**: `Ok(())` on success.

**Errors**:
- `FractionalizerError::AlreadyInitialized` — the contract has already been initialized.

**Notes**:
- `admin` must have authorized the invocation (`admin.require_auth()`).
- Initialization stores `DataKey::Admin` and `DataKey::Asset`, and sets the share supply to zero.

---

## Entry points

### `deposit`

```rust
pub fn deposit(
    env: Env,
    from: Address,
    amount: i128,
) -> Result<i128, FractionalizerError>
```

Transfers `amount` of the underlying asset from `from` into the contract and mints the corresponding number of shares to `from`.

| Argument | Type | Description |
| --- | --- | --- |
| `from` | `Address` | Depositor; must authorize the call. Shares are credited to this address. |
| `amount` | `i128` | Amount of underlying asset to deposit. Must be positive. |

**Returns**: the number of shares minted to `from`.

**Errors**:
- `FractionalizerError::NotInitialized` — contract has not been initialized.
- `FractionalizerError::InvalidAmount` — `amount <= 0`.
- `FractionalizerError::MaxSharesExceeded` — minting would push total shares above `MAX_SHARES`.
- Any error propagated from the underlying token's `transfer` call.

**Notes**:
- `from.require_auth()` is enforced.
- The underlying transfer is performed before share balances are updated.

---

### `redeem`

```rust
pub fn redeem(
    env: Env,
    from: Address,
    shares: i128,
) -> Result<i128, FractionalizerError>
```

Burns `shares` from `from` and transfers the proportional amount of the underlying asset back to `from`.

| Argument | Type | Description |
| --- | --- | --- |
| `from` | `Address` | Share holder; must authorize the call. |
| `shares` | `i128` | Number of shares to burn. Must be positive and not exceed the caller's balance. |

**Returns**: the amount of underlying asset transferred to `from`.

**Errors**:
- `FractionalizerError::NotInitialized` — contract has not been initialized.
- `FractionalizerError::InvalidAmount` — `shares <= 0`.
- `FractionalizerError::InsufficientShares` — `from` does not hold at least `shares`.
- Any error propagated from the underlying token's `transfer` call.

**Notes**:
- `from.require_auth()` is enforced.
- Share balance and total supply are decremented before the underlying transfer.

---

### `balance_of`

```rust
pub fn balance_of(env: Env, owner: Address) -> i128
```

Returns the share balance of `owner`. Returns `0` if the address has never held shares.

| Argument | Type | Description |
| --- | --- | --- |
| `owner` | `Address` | Address whose share balance is queried. |

**Returns**: the share balance as `i128`.

**Errors**: none. This is a read-only view and does not require authorization.

---

### `total_shares`

```rust
pub fn total_shares(env: Env) -> i128
```

Returns the total number of shares currently outstanding.

**Returns**: the total share supply as `i128`. Returns `0` before any deposit.

**Errors**: none.

---

### `asset`

```rust
pub fn asset(env: Env) -> Address
```

Returns the address of the underlying token contract.

**Returns**: the `Address` stored under `DataKey::Asset`.

**Errors**:
- `FractionalizerError::NotInitialized` — contract has not been initialized.

---

### `admin`

```rust
pub fn admin(env: Env) -> Address
```

Returns the current admin address.

**Returns**: the `Address` stored under `DataKey::Admin`.

**Errors**:
- `FractionalizerError::NotInitialized` — contract has not been initialized.

---

### `set_admin`

```rust
pub fn set_admin(
    env: Env,
    new_admin: Address,
) -> Result<(), FractionalizerError>
```

Transfers the admin role to `new_admin`.

| Argument | Type | Description |
| --- | --- | --- |
| `new_admin` | `Address` | Address that becomes the new admin. |

**Returns**: `Ok(())` on success.

**Errors**:
- `FractionalizerError::NotInitialized` — contract has not been initialized.
- `FractionalizerError::Unauthorized` — the caller is not the current admin.

**Notes**:
- The current admin must authorize the call.

---

## Storage

All persistent state is stored under the `DataKey` enum.

| `DataKey` variant | Value type | Description |
| --- | --- | --- |
| `Admin` | `Address` | Current admin address. |
| `Asset` | `Address` | Underlying token contract address. |
| `TotalShares` | `i128` | Total number of shares outstanding. |
| `Balance(Address)` | `i128` | Share balance for a given holder. |

Storage is accessed through the contract's instance/persistent storage helpers; missing entries are treated as zero for balances and total shares, and as unset for `Admin`/`Asset`.

---

## Invariants

- **Initialization is one-shot**: `initialize` may only succeed once. Subsequent calls return `AlreadyInitialized`.
- **Share supply accounting**: `TotalShares` equals the sum of all `Balance(Address)` entries. Every mint increments both the holder balance and `TotalShares`; every burn decrements both.
- **Bounded supply**: `TotalShares` must never exceed `MAX_SHARES`. A deposit that would exceed the cap fails with `MaxSharesExceeded`.
- **Positive amounts**: `deposit` and `redeem` reject non-positive amounts with `InvalidAmount`.
- **No overdraft**: `redeem` never allows a holder's balance to go negative; insufficient balances fail with `InsufficientShares`.
- **Backing**: the contract's underlying token balance is expected to cover the outstanding shares at the current exchange rate. Redemptions transfer only what the contract holds.
- **Authorization**: every state-changing entry point that acts on behalf of an address requires that address's authorization (`require_auth`).

---

## Error codes

`FractionalizerError` is a `#[contracterror]` enum. The numeric codes are stable and part of the contract's public interface.

| Code | Variant | Meaning |
| --- | --- | --- |
| 1 | `AlreadyInitialized` | `initialize` was called on an already-initialized contract. |
| 2 | `NotInitialized` | The contract has not been initialized yet. |
| 3 | `Unauthorized` | Caller is not permitted to perform the operation (e.g. non-admin calling `set_admin`). |
| 4 | `InvalidAmount` | Amount argument is zero or negative. |
| 5 | `InsufficientShares` | Caller does not hold enough shares to redeem the requested amount. |
| 6 | `MaxSharesExceeded` | Operation would push total shares above `MAX_SHARES`. |

---

## Examples

### Initialize and deposit

```rust
use soroban_sdk::{Address, Env};
use fractionalizer::FractionalizerClient;

let env = Env::default();
let client = FractionalizerClient::new(&env, &contract_id);

client.initialize(&admin, &asset);
let minted = client.deposit(&user, &1_000);
assert_eq!(minted, 1_000);
assert_eq!(client.balance_of(&user), 1_000);
assert_eq!(client.total_shares(), 1_000);
```

### Redeem shares

```rust
let redeemed = client.redeem(&user, &500);
assert_eq!(redeemed, 500);
assert_eq!(client.balance_of(&user), 500);
assert_eq!(client.total_shares(), 500);
```

### Query state

```rust
let asset = client.asset();
let admin = client.admin();
let supply = client.total_shares();
```

### Handling errors

```rust
match client.try_deposit(&user, &0) {
    Err(Ok(e)) if e == FractionalizerError::InvalidAmount => { /* handle */ }
    _ => { /* success or unexpected error */ }
}