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

/// Invoke a target's `run` function through the harness panic-context wrapper
/// so that a panic prints the target name and a hex dump of the raw input
/// before re-panicking.
pub(crate) fn run_target(target: &str, data: &[u8], run: fn(&[u8])) {
    crate::harness::with_panic_context(target, data, || run(data));
}