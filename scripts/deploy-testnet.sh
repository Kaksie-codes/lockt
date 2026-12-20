#!/usr/bin/env bash
# Deploy Lockt to Stellar testnet and prove it works with two real sales.
#
#   ./scripts/deploy-testnet.sh            # deploy + smoke test
#   SKIP_SMOKE=1 ./scripts/deploy-testnet.sh
#
# What it does:
#   1. Creates (or reuses) five testnet identities and funds them with friendbot.
#   2. Issues two test assets, USDC and NGN, from a Lockt-owned issuer account and
#      wraps each in its Stellar Asset Contract (SAC). These are NOT Circle's USDC
#      or a real naira token: they exist so anyone can mint demo funds.
#   3. Builds both contracts, deploys the escrow, allows both assets, and uploads
#      the passkey account code (the app deploys one account per user from it).
#   4. Smoke test: one sale settled by the buyer confirming, one settled by the
#      confirm window running out (release_after_timeout).
#   5. Writes every contract id and transaction hash to deployments/testnet.json.
#
# Keys live in the stellar CLI config (~/.config/stellar), never in this repo.

set -euo pipefail

NET=testnet
FEE_BPS=100 # 1% platform fee, under the contract's 5% cap
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/deployments/testnet.json"
WASM="$ROOT/target/wasm32v1-none/release/lockt_escrow.wasm"

ADMIN=lockt-admin     # admin and platform fee address
ARBITER=lockt-arbiter # decides disputes
ISSUER=lockt-issuer   # issues the test USDC and NGN
SELLER=lockt-seller
BUYER=lockt-buyer

log() { printf '\n\033[1;32m==>\033[0m %s\n' "$*" >&2; }

# Run a stellar command, echo its stdout, and remember the tx hash it signed.
# Retries only when the RPC couldn't be reached at all ("Connect"), so the
# transaction never left this machine. Any other failure stops the script: a
# blind retry after a real submit could, for example, create a link twice.
LAST_TX=""
run() {
  local err attempt
  err="$(mktemp)"
  for attempt in 1 2 3 4; do
    if stellar "$@" 2>"$err"; then break; fi
    if grep -q 'error (Connect)' "$err" && [[ $attempt -lt 4 ]]; then
      echo "  RPC unreachable, retrying ($attempt)..." >&2
      sleep $((attempt * 5))
      continue
    fi
    cat "$err" >&2
    rm -f "$err"
    return 1
  done
  LAST_TX="$(grep -oiE 'transaction(:| hash is)? *[0-9a-f]{64}|tx/[0-9a-f]{64}|signing transaction: *[0-9a-f]{64}' "$err" | grep -oE '[0-9a-f]{64}' | tail -1 || true)"
  rm -f "$err"
}

addr() { stellar keys address "$1"; }

invoke() { # invoke <source> <fn> [args...]
  local src="$1" fn="$2"
  shift 2
  run contract invoke --network "$NET" --source "$src" --id "$ESCROW" -- "$fn" "$@"
}

# ---------------------------------------------------------------- identities
log "Identities"
for who in $ADMIN $ARBITER $ISSUER $SELLER $BUYER; do
  if ! stellar keys address "$who" >/dev/null 2>&1; then
    stellar keys generate "$who" --network "$NET" --fund >/dev/null
  else
    stellar keys fund "$who" --network "$NET" >/dev/null 2>&1 || true
  fi
  echo "  $who  $(addr "$who")" >&2
done
ISSUER_G="$(addr $ISSUER)"

# ---------------------------------------------------------------- assets
log "Test assets (issued by $ISSUER_G)"
declare -A SAC
for code in USDC NGN; do
  asset="$code:$ISSUER_G"
  id="$(stellar contract id asset --network "$NET" --asset "$asset")"
  # Deploying a SAC twice fails; only deploy if it isn't on-chain yet.
  if ! stellar contract info interface --network "$NET" --id "$id" >/dev/null 2>&1; then
    run contract asset deploy --network "$NET" --source "$ISSUER" --asset "$asset" >/dev/null
  fi
  SAC[$code]="$id"
  echo "  $code SAC  $id" >&2

  # Everyone who will hold or receive the asset needs a trustline, including the
  # fee address: a release fails if fee_to can't receive the fee.
  for who in $ADMIN $SELLER $BUYER; do
    stellar tx new change-trust --network "$NET" --source "$who" --line "$asset" >/dev/null 2>&1 || true
  done
done

# ---------------------------------------------------------------- escrow
log "Build + deploy escrow"
(cd "$ROOT" && stellar contract build >/dev/null)
run contract deploy --network "$NET" --source "$ADMIN" --wasm "$WASM" --alias lockt-escrow \
  -- --admin "$(addr $ADMIN)" --arbiter "$(addr $ARBITER)" --fee_to "$(addr $ADMIN)" --fee_bps "$FEE_BPS" \
  >"$ROOT/.deploy-id"
ESCROW="$(tr -d '[:space:]' <"$ROOT/.deploy-id")"
rm -f "$ROOT/.deploy-id"
DEPLOY_TX="$LAST_TX"
echo "  escrow  $ESCROW" >&2

# Passkey accounts: upload the code once; the app deploys one instance per user.
run contract upload --network "$NET" --source "$ADMIN" \
  --wasm "$ROOT/target/wasm32v1-none/release/lockt_passkey_account.wasm" >"$ROOT/.wasm-hash"
PASSKEY_WASM="$(tr -d '[:space:]' <"$ROOT/.wasm-hash")"
rm -f "$ROOT/.wasm-hash"
PASSKEY_UPLOAD_TX="$LAST_TX"
echo "  passkey account wasm  $PASSKEY_WASM" >&2

invoke "$ADMIN" set_asset --asset "${SAC[USDC]}" --allowed true >/dev/null
ALLOW_USDC_TX="$LAST_TX"
invoke "$ADMIN" set_asset --asset "${SAC[NGN]}" --allowed true >/dev/null
ALLOW_NGN_TX="$LAST_TX"

SMOKE_JSON="null"
if [[ -z "${SKIP_SMOKE:-}" ]]; then
  log "Smoke test"
  # 100 test USDC for the buyer (7 decimals).
  stellar tx new payment --network "$NET" --source "$ISSUER" --destination "$(addr $BUYER)" \
    --asset "USDC:$ISSUER_G" --amount 1000000000 >/dev/null 2>&1

  item_ref() { printf '%s' "$1" | sha256sum | cut -d' ' -f1; }
  AMOUNT=250000000 # 25 USDC

  # Sale 1: the buyer confirms.
  invoke "$SELLER" create_link --seller "$(addr $SELLER)" --asset "${SAC[USDC]}" --amount "$AMOUNT" \
    --ship_window 3600 --confirm_window 60 --item_ref "$(item_ref 'smoke-1: ankara two-piece, size M')" >"$ROOT/.id"
  L1="$(tr -d '[:space:]"' <"$ROOT/.id")"; L1_CREATE="$LAST_TX"
  invoke "$BUYER" pay --link_id "$L1" --buyer "$(addr $BUYER)" >/dev/null; L1_PAY="$LAST_TX"
  invoke "$SELLER" mark_shipped --link_id "$L1" >/dev/null; L1_SHIP="$LAST_TX"
  invoke "$BUYER" confirm --link_id "$L1" >/dev/null; L1_CONFIRM="$LAST_TX"
  echo "  link $L1 released by confirm" >&2

  # Sale 2: the buyer goes silent; anyone releases after the confirm window.
  invoke "$SELLER" create_link --seller "$(addr $SELLER)" --asset "${SAC[USDC]}" --amount "$AMOUNT" \
    --ship_window 3600 --confirm_window 60 --item_ref "$(item_ref 'smoke-2: leather sandals, size 42')" >"$ROOT/.id"
  L2="$(tr -d '[:space:]"' <"$ROOT/.id")"; L2_CREATE="$LAST_TX"
  rm -f "$ROOT/.id"
  invoke "$BUYER" pay --link_id "$L2" --buyer "$(addr $BUYER)" >/dev/null; L2_PAY="$LAST_TX"
  invoke "$SELLER" mark_shipped --link_id "$L2" >/dev/null; L2_SHIP="$LAST_TX"
  echo "  waiting 70s for link $L2's confirm window to end..." >&2
  sleep 70
  # Called by the arbiter account here only to show it needs no buyer or seller signature.
  invoke "$ARBITER" release_after_timeout --link_id "$L2" >/dev/null; L2_RELEASE="$LAST_TX"
  echo "  link $L2 released by timeout" >&2

  SMOKE_JSON=$(cat <<JSON
{
    "amount_stroops": $AMOUNT,
    "confirmed_sale": { "link_id": $L1, "create": "$L1_CREATE", "pay": "$L1_PAY", "mark_shipped": "$L1_SHIP", "confirm": "$L1_CONFIRM" },
    "timeout_sale": { "link_id": $L2, "create": "$L2_CREATE", "pay": "$L2_PAY", "mark_shipped": "$L2_SHIP", "release_after_timeout": "$L2_RELEASE" }
  }
JSON
)
fi

# ---------------------------------------------------------------- record
mkdir -p "$(dirname "$OUT")"
cat >"$OUT" <<JSON
{
  "network": "$NET",
  "deployed_at": "$(date -u +%Y-%m-%dT%H:%M:%SZ)",
  "escrow": "$ESCROW",
  "passkey_account_wasm": "$PASSKEY_WASM",
  "fee_bps": $FEE_BPS,
  "accounts": {
    "admin_and_fee_to": "$(addr $ADMIN)",
    "arbiter": "$(addr $ARBITER)",
    "issuer": "$ISSUER_G",
    "demo_seller": "$(addr $SELLER)",
    "demo_buyer": "$(addr $BUYER)"
  },
  "assets": {
    "USDC": { "classic": "USDC:$ISSUER_G", "sac": "${SAC[USDC]}", "note": "Lockt test asset, not Circle USDC" },
    "NGN":  { "classic": "NGN:$ISSUER_G",  "sac": "${SAC[NGN]}",  "note": "Lockt test asset, not a real naira token" }
  },
  "txs": { "deploy": "$DEPLOY_TX", "upload_passkey_account": "$PASSKEY_UPLOAD_TX", "allow_usdc": "$ALLOW_USDC_TX", "allow_ngn": "$ALLOW_NGN_TX" },
  "smoke": $SMOKE_JSON
}
JSON
log "Wrote $OUT"
cat "$OUT"
