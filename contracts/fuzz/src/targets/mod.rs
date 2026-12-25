//! One module per contract. Each exposes `run(&[u8])`, which decodes the input
//! as a sequence of `Op`s and applies them to a fresh [`crate::harness::Protocol`]
//! via the generated `try_*` client methods.
//!
//! `try_*` is deliberate: a returned `Err` is a contract correctly rejecting bad
//! input and is ignored. Only a panic (host trap surfaced as unwind, arithmetic
//! overflow under debug assertions, an `unwrap` on absent state) escapes `run`
//! and is reported as a finding.

pub mod access_control;
pub mod dispute_resolution;
pub mod financing_pool;
pub mod invoice_nft;
pub mod marketplace;
/// Targeted fee-calculation and tiered-fee fuzzing harness.
/// Asserts INV-FEE-1 through INV-FEE-7 across the full valid input space.
/// See the module-level doc-comment for the invariant descriptions.
pub mod marketplace_fee;
pub mod price_oracle;
pub mod risk_registry;
pub mod secondary_market;
pub mod treasury;

/// Decode up to [`crate::MAX_OPS`] operations from `data` and apply each with
/// `f`. Stops when the buffer is exhausted or an `Op` fails to decode.
pub(crate) fn drive<Op, F>(data: &[u8], mut f: F)
where
    Op: for<'a> arbitrary::Arbitrary<'a>,
    F: FnMut(Op),
{
    let mut u = arbitrary::Unstructured::new(data);
    for _ in 0..crate::MAX_OPS {
        if u.is_empty() {
            return;
        }
        match Op::arbitrary(&mut u) {
            Ok(op) => f(op),
            Err(_) => return,
        }
    }
}

/// Invoke a target's `run` function through the harness panic-capture helper,
/// annotating any panic with the target name and a dump of the failing input.
///
/// The target's `run(&[u8])` signature is unchanged; this only routes the
/// invocation through [`crate::harness::run_target`] so failures are reported
/// with enough context to reproduce them.
pub(crate) fn dispatch<F>(name: &str, data: &[u8], run: F)
where
    F: FnOnce(&[u8]) + std::panic::UnwindSafe,
{
    crate::harness::run_target(name, data, run);
}

/// Dispatch a target by name, resolving it to the corresponding module's
/// `run` function. Unknown names are reported as a harness error rather than
/// silently ignored.
pub(crate) fn dispatch_by_name(name: &str, data: &[u8]) {
    match name {
        "access_control" => dispatch(name, data, access_control::run),
        "dispute_resolution" => dispatch(name, data, dispute_resolution::run),
        "financing_pool" => dispatch(name, data, financing_pool::run),
        "invoice_nft" => dispatch(name, data, invoice_nft::run),
        "marketplace" => dispatch(name, data, marketplace::run),
        "marketplace_fee" => dispatch(name, data, marketplace_fee::run),
        "price_oracle" => dispatch(name, data, price_oracle::run),
        "risk_registry" => dispatch(name, data, risk_registry::run),
        "secondary_market" => dispatch(name, data, secondary_market::run),
        "treasury" => dispatch(name, data, treasury::run),
        other => crate::harness::report_unknown_target(other, data),
    }
}

/// All known target names, in a stable order.
pub(crate) const TARGET_NAMES: &[&str] = &[
    "access_control",
    "dispute_resolution",
    "financing_pool",
    "invoice_nft",
    "marketplace",
    "marketplace_fee",
    "price_oracle",
    "risk_registry",
    "secondary_market",
    "treasury",
];