#!/usr/bin/env bash
# =============================================================================
# Kora Protocol — WASM Size Budget Checker (#795)
# Checks built WASMs against per-contract budgets in wasm-budgets.json.
# Optionally emits a WASM size trend report (deltas vs a baseline) for PR
# comments (#1190).
# =============================================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

BUDGET_FILE="${1:-$ROOT_DIR/wasm-budgets.json}"
WASM_DIR="${2:-$ROOT_DIR/target/wasm32-unknown-unknown/release}"
PR_LABELS="${3:-}"

# Optional baseline directory (e.g. main branch artifacts) for trend deltas.
BASELINE_WASM_DIR="${BASELINE_WASM_DIR:-}"
# Optional path to write the markdown trend report to.
SIZE_REPORT_FILE="${SIZE_REPORT_FILE:-}"

# Typed error codes for fail-closed behavior.
ERR_MISSING_BUDGET="E_WASM_SIZE_MISSING_BUDGET"
ERR_MISSING_WASM="E_WASM_SIZE_MISSING_WASM"
ERR_BAD_BASELINE="E_WASM_SIZE_BAD_BASELINE"
ERR_OVER_BUDGET="E_WASM_SIZE_OVER_BUDGET"

echo "=== Kora Protocol — WASM Size Budget Checker ==="

if [ ! -f "$BUDGET_FILE" ]; then
  echo "ERROR [$ERR_MISSING_BUDGET]: Budget configuration file not found: $BUDGET_FILE"
  exit 1
fi

# Fail closed if a baseline directory was requested but is missing/empty.
if [ -n "$BASELINE_WASM_DIR" ]; then
  if [ ! -d "$BASELINE_WASM_DIR" ]; then
    echo "ERROR [$ERR_BAD_BASELINE]: Baseline WASM directory not found: $BASELINE_WASM_DIR"
    exit 1
  fi
  if [ -z "$(ls -A "$BASELINE_WASM_DIR" 2>/dev/null)" ]; then
    echo "ERROR [$ERR_BAD_BASELINE]: Baseline WASM directory is empty: $BASELINE_WASM_DIR"
    exit 1
  fi
fi

CONTRACTS="access_control invoice_nft risk_registry treasury financing_pool marketplace price_oracle tranche dispute_resolution dispute_escrow governance governance_voting parameter_registry debtor_attestation secondary_market referral_rewards verifier_nomination fractionalizer vesting"
HAS_OVERAGE=0
HAS_MISSING=0

# Trend report rows are accumulated here and emitted at the end.
TREND_ROWS=""
TOTAL_DELTA=0

resolve_wasm() {
  local dir="$1" c="$2"
  local wasm="$dir/kora_${c}.optimized.wasm"
  [ -f "$wasm" ] || wasm="$dir/kora_${c}.wasm"
  echo "$wasm"
}

echo "| Contract | Size (bytes) | Budget (bytes) | Status |"
echo "|---|---|---|---|"

for c in $CONTRACTS; do
  wasm="$(resolve_wasm "$WASM_DIR" "$c")"

  if [ ! -f "$wasm" ]; then
    if [ "${REQUIRE_ALL_WASMS:-0}" = "1" ]; then
      echo "ERROR [$ERR_MISSING_WASM]: Missing release WASM for kora_${c}"
      HAS_MISSING=1
    fi
    continue
  fi

  sz=$(wc -c < "$wasm" | tr -d ' \n\r')

  budget=$(python3 -c "import json; d=json.load(open('$BUDGET_FILE')); print(d['budgets'].get('$c', d.get('default_budget_bytes', 122880)))")

  if [ "$sz" -gt "$budget" ]; then
    overage=$((sz - budget))
    echo "| \`kora_${c}\` | $sz B | $budget B | ❌ OVER BUDGET (+${overage} B) |"
    HAS_OVERAGE=1
  else
    under=$((budget - sz))
    echo "| \`kora_${c}\` | $sz B | $budget B | ✓ OK (${under} B under) |"
  fi

  # Compute delta vs baseline when a baseline directory is provided.
  if [ -n "$BASELINE_WASM_DIR" ]; then
    base_wasm="$(resolve_wasm "$BASELINE_WASM_DIR" "$c")"
    if [ -f "$base_wasm" ]; then
      base_sz=$(wc -c < "$base_wasm" | tr -d ' \n\r')
      delta=$((sz - base_sz))
      TOTAL_DELTA=$((TOTAL_DELTA + delta))
      if [ "$delta" -gt 0 ]; then
        delta_str="+${delta} B"
      elif [ "$delta" -lt 0 ]; then
        delta_str="${delta} B"
      else
        delta_str="0 B"
      fi
      TREND_ROWS="${TREND_ROWS}| \`kora_${c}\` | ${base_sz} B | ${sz} B | ${delta_str} |
"
    else
      TREND_ROWS="${TREND_ROWS}| \`kora_${c}\` | n/a | ${sz} B | new |
"
    fi
  fi
done

# Emit the trend report (stdout and/or file) when a baseline was provided.
if [ -n "$BASELINE_WASM_DIR" ]; then
  if [ "$TOTAL_DELTA" -gt 0 ]; then
    total_str="+${TOTAL_DELTA} B"
  elif [ "$TOTAL_DELTA" -lt 0 ]; then
    total_str="${TOTAL_DELTA} B"
  else
    total_str="0 B"
  fi

  REPORT="### WASM Size Trend Report (vs baseline)

| Contract | Baseline | Current | Delta |
|---|---|---|---|
${TREND_ROWS}| **Total** | | | **${total_str}** |
"

  echo ""
  echo "$REPORT"

  if [ -n "$SIZE_REPORT_FILE" ]; then
    printf '%s\n' "$REPORT" > "$SIZE_REPORT_FILE"
  fi
fi

if [ "$HAS_MISSING" -eq 1 ]; then
  echo "FAILED [$ERR_MISSING_WASM]: Required release artifacts are missing."
  exit 1
fi

if [ "$HAS_OVERAGE" -eq 1 ]; then
  echo ""
  echo "Checking WASM size increase approval labels..."
  if echo "$PR_LABELS" | grep -q "wasm-size-increase-approved"; then
    echo "✓ OVERRIDE APPROVED: Label 'wasm-size-increase-approved' present."
    exit 0
  else
    echo "❌ FAILED [$ERR_OVER_BUDGET]: One or more contracts exceeded their WASM size budget."
    echo "To request a budget increase, apply label 'wasm-size-increase-approved' to PR and update wasm-budgets.json."
    exit 1
  fi
fi

echo ""
echo "✓ All contracts within WASM size budgets."
exit 0
