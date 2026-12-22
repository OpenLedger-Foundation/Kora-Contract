# Financing Pool

The financing pool contract manages investor deposits, invoice financing, and repayment collection for cross-border trade receivables.

## Overview

Investors deposit funds into a pool. SMEs draw financing against verified invoices. When an invoice is repaid, principal plus yield flows back to the pool and is distributed to investors. If an invoice is not repaid, it eventually transitions to a `defaulted` state.

## Pool Configuration

Pool parameters are set at initialization (`initialize`) and can be read back as a
single snapshot via the `get_config` view, which returns a `PoolConfig`:

| Field | Type | Description |
| --- | --- | --- |
| `grace_period_seconds` | `u64` | Seconds after the invoice (or installment) due date during which the pool cannot yet be marked defaulted via `mark_default`. |
| `late_penalty_bps` | `u32` | Flat, one-time late-penalty rate, in basis points (1 bps = 0.01%) of the invoice face value, applied the first time a repayment is made after the due date. This is not a per-day accrual. When a `parameter_registry` is wired via `set_parameter_registry`, the registry's `LatePenaltyBps` key overrides this bootstrap value. |
| `late_penalty_treasury_split_bps` | `u32` | Portion (0-10 000 bps) of each applied late penalty routed to the treasury; the remainder is added to `total_owed` for investors. Defaults to 5 000 (50%) and is updated via `set_late_penalty_split`. |
| `max_position_bps` | `u32` | Maximum share (0-10 000 bps) any single investor may hold in a pool. When a `parameter_registry` is wired, the registry's `MaxPositionBps` key overrides this bootstrap value. |

`get_config` is a read-only view (no auth required) that aggregates the existing
individual getters (`get_grace_period`, `get_late_penalty_bps`,
`get_late_penalty_split`, `get_max_position_bps`); it introduces no new storage.

There is no `max_late_fee_bps` field and no capped, per-day fee-accrual model —
see "Late Penalty" below for what is actually implemented.

## Grace Period

Invoices do **not** transition straight to `defaulted` once the due date passes. Instead:

1. On the due date, the invoice (or installment) becomes eligible for a late penalty on next repayment, but `mark_default` still rejects with `GracePeriodActive` until `grace_period_seconds` has elapsed past the due date.
2. During the grace period, `mark_default` cannot be called; the admin must wait.
3. After the grace period has fully elapsed, the admin may call `mark_default` to close the pool as defaulted.

This protects SMEs facing minor, common payment delays from an immediate default flag, which would otherwise damage their on-chain reputation and future access to financing.

## Late Penalty

Unlike a daily-accruing fee, the late penalty is a **flat, one-time** charge:

```
penalty = face_value * late_penalty_bps / 10_000
treasury_cut = penalty * late_penalty_treasury_split_bps / 10_000
investor_cut = penalty - treasury_cut
```

- The penalty is applied **at most once per pool** (`pool.penalty_applied` guards against re-applying it on subsequent partial repayments), the first time a repayment lands after the due date (lump-sum) or an installment's own due date (installment schedules).
- `investor_cut` is added directly to `pool.total_owed`; `treasury_cut` is tracked separately and forwarded during yield distribution.
- There is no accrual over time and no cap — the penalty is always exactly `late_penalty_bps` of face value, once.
- All arithmetic uses checked operations; overflow is handled explicitly rather than silently wrapping.

### Out of Scope

Compounding interest and per-day fee accrual are not implemented. The penalty, when it applies, is a single flat charge on face value.

## Repayment Flow

1. **Before due date** — repay face value plus yield, no penalty.
2. **After due date, first repayment** — the flat late penalty (above) is applied once and added to `total_owed`, then repayment proceeds.
3. **After due date, grace period not yet elapsed** — repayment still succeeds (the grace period only gates `mark_default`, not `repay`/`repay_partial`).
4. **After grace period, unpaid** — the admin may call `mark_default` to close the pool as defaulted and distribute any partial repayment pro-rata.

## Edge Cases

- **Penalty applied once** — `pool.penalty_applied` ensures a pool is never charged the late penalty twice, even across multiple partial repayments.
- **Zero penalty rate** — if `late_penalty_bps` is 0 (or overridden to 0 via the registry), no penalty is applied regardless of lateness.
- **Checked arithmetic** — all penalty and total-owed computations use checked math and fail safely on overflow.

## Testing

Tests should cover, at minimum:

- `get_config` reflecting the values passed to `initialize`, and reflecting updates made via `set_late_penalty_split`.
- The late penalty being applied exactly once per pool, split correctly between treasury and investors.
- `mark_default` rejecting with `GracePeriodActive` before the grace period elapses, and succeeding after.
