# Dispute Resolution Contract

Handles disputes raised against defaulted invoices, evidence submission, and
resolution (all-or-nothing or split) via governance.

## Error codes

All contract entry points return `Result<_, DisputeResolutionError>`. The
numeric codes below map to the `DisputeResolutionError` enum in
`src/lib.rs`.

| Code | Variant | Trigger condition | Caller action to avoid it |
|------|---------|-------------------|---------------------------|
| 1 | `AlreadyInitialized` | `initialize` is called when an admin is already stored. | Call `initialize` exactly once, before any other entry point. |
| 2 | `NotInitialized` | An entry point requires contract state that has not been set up (or an unmapped shared error was converted). | Call `initialize` before invoking other entry points. |
| 3 | `NotAdmin` | Caller is not the configured admin for an admin-gated operation. | Invoke the operation from the stored admin address. |
| 4 | `DisputeNotFound` | `submit_evidence`, `resolve_dispute`, or `resolve_dispute_split` references an `invoice_id` with no stored dispute. | Open the dispute with `open_dispute` first, and pass the correct `invoice_id`. |
| 5 | `DisputeAlreadyOpen` | `open_dispute` is called for an `invoice_id` that already has a dispute record. | Do not re-open; submit evidence or resolve the existing dispute instead. |
| 6 | `DisputeAlreadyResolved` | `submit_evidence`, `resolve_dispute`, or `resolve_dispute_split` targets a dispute already marked resolved. | Check the dispute's `resolved` flag before acting; only act on open disputes. |
| 7 | `DisputeWindowExpired` | Resolution is attempted after `opened_at + 7 days`. | Resolve the dispute within the 7-day dispute window from when it was opened. |
| 8 | `NotDisputeChallenger` | `submit_evidence` is called by an address other than the dispute's original challenger. | Submit evidence from the challenger address that opened the dispute. |
| 9 | `InvalidCid` | `submit_evidence` receives an `evidence_cid` that fails IPFS CID validation. | Provide a well-formed IPFS CID string. |
| 10 | `ProtocolPaused` | `open_dispute` is called while the protocol is paused. | Wait until the protocol is unpaused before opening disputes. |
| 11 | `NoUpgradeProposed` | An upgrade-related call is made with no pending upgrade proposal. | Propose an upgrade before attempting to execute or cancel it. |
| 12 | `UpgradeTimelockNotElapsed` | An upgrade is executed before the timelock delay has elapsed. | Wait for the upgrade timelock delay to pass before executing. |
| 13 | `InvalidAmount` | An amount argument is out of the accepted range (e.g. zero or negative). | Pass a positive, valid amount. |
| 14 | `ArithmeticOverflow` | A calculation overflows its integer type. | Use inputs that keep intermediate arithmetic within bounds. |
| 15 | `NotGovernance` | `resolve_dispute` / `resolve_dispute_split` is called by an address that is neither a configured multisig signer nor the admin fallback. | Resolve disputes through the governance proposal/execution workflow. |
| 16 | `DisputeNotOpen` | An operation requires an open dispute but the dispute is not in the open state. | Ensure the dispute is open (not resolved) before performing the operation. |
| 17 | `InvalidSplit` | `resolve_dispute_split` receives `challenger_bps` and `payer_bps` that do not sum to `10_000`. | Pass basis points that sum to exactly `10_000` (100%). |
