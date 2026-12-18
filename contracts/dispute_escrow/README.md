# Dispute Escrow Contract

## Overview

The `dispute_escrow` contract manages escrowed funds tied to disputes. It allows an escrow to be created, funded, released, or refunded, and tracks the state of each dispute escrow on-chain.

## Storage Keys

| Key | Type | Description |
| --- | --- | --- |
| `DataKey::Escrow(u64)` | `Escrow` | Stores the escrow record (parties, amount, token, status) for a given dispute id. |
| `DataKey::Admin` | `Address` | Stores the contract administrator address. |

## Entry Points

### `initialize(env, admin)`

Sets the contract administrator. Can only be called once; subsequent calls fail with `AlreadyInitialized`.

### `create_escrow(env, dispute_id, depositor, beneficiary, token, amount)`

Creates a new escrow for `dispute_id` with the given depositor, beneficiary, token, and amount. Fails with `EscrowAlreadyExists` if an escrow already exists for that dispute id, and with `InvalidAmount` if `amount` is not positive.

### `fund_escrow(env, dispute_id)`

Transfers the escrowed `amount` of `token` from the depositor to the contract. Fails with `EscrowNotFound` if no escrow exists, and with `InvalidState` if the escrow is not in the `Created` state.

### `release_escrow(env, dispute_id)`

Releases the escrowed funds to the beneficiary. Only the admin may call this. Fails with `EscrowNotFound` if no escrow exists, `Unauthorized` if the caller is not the admin, and `InvalidState` if the escrow is not in the `Funded` state.

### `refund_escrow(env, dispute_id)`

Refunds the escrowed funds back to the depositor. Only the admin may call this. Fails with `EscrowNotFound` if no escrow exists, `Unauthorized` if the caller is not the admin, and `InvalidState` if the escrow is not in the `Funded` state.

### `get_escrow(env, dispute_id)`

Returns the `Escrow` record for `dispute_id`. Fails with `EscrowNotFound` if no escrow exists.

## Error Codes

| Variant | Code | Trigger |
| --- | --- | --- |
| `AlreadyInitialized` | 1 | `initialize` is called when an admin is already set. |
| `Unauthorized` | 2 | A privileged entry point is called by an address other than the admin. |
| `EscrowNotFound` | 3 | An operation references a `dispute_id` with no stored escrow. |
| `EscrowAlreadyExists` | 4 | `create_escrow` is called for a `dispute_id` that already has an escrow. |
| `InvalidAmount` | 5 | `create_escrow` is called with a non-positive amount. |
| `InvalidState` | 6 | An operation is attempted on an escrow whose current state does not permit it. |
