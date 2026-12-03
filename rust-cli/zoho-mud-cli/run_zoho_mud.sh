#!/data/data/com.termux/files/usr/bin/bash
set -euo pipefail

# --- Paths ---
PROJECT_DIR="${PROJECT_DIR:-$HOME/zoho-mud-cli}"
DATA_DIR="${DATA_DIR:-$HOME/zoho_mud_data}"
ENV_FILE="${ENV_FILE:-$HOME/.env.zoho}"
BIN_PATH="$PROJECT_DIR/target/release/zoho-mud-cli"

# --- Termux Build & Runtime Tuning ---
export TMPDIR="${PREFIX:-/data/data/com.termux/files/usr}/tmp"
mkdir -p "$TMPDIR" "$DATA_DIR"

# Keep parallel rustc/linker memory pressure safe on Android
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

# --- Load Zoho Books Credentials (if present) ---
if [[ -f "$ENV_FILE" ]]; then
  set -a
  # shellcheck disable=SC1090
  source "$ENV_FILE"
  set +a
fi

export ZOHO_ORG_ID="${ZOHO_ORG_ID:-org_demo}"
export ZOHO_ACCOUNTS_URL="${ZOHO_ACCOUNTS_URL:-https://accounts.zoho.com}"
export ZOHO_API_DOMAIN="${ZOHO_API_DOMAIN:-https://www.zohoapis.com}"

# --- Build Release Binary if Missing or --rebuild Passed ---
REBUILD=0
PASS_ARGS=()
for arg in "$@"; do
  if [[ "$arg" == "--rebuild" ]]; then
    REBUILD=1
  else
    PASS_ARGS+=("$arg")
  fi
done

if [[ ! -x "$BIN_PATH" || "$REBUILD" -eq 1 ]]; then
  echo "[termux] Building zoho-mud-cli (CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS)..."
  (
    cd "$PROJECT_DIR"
    cargo build --release
  )
fi

# --- Optional: Seed OAuth into redb on First Run ---
SEED_FLAG=()
if [[ "${SEED_OAUTH:-0}" == "1" ]]; then
  SEED_FLAG+=(--seed-oauth)
fi

exec "$BIN_PATH" \
  --data-dir "$DATA_DIR" \
  --org-id "$ZOHO_ORG_ID" \
  "${SEED_FLAG[@]}" \
  "${PASS_ARGS[@]}"
