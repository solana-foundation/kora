#!/usr/bin/env bash
set -euo pipefail

: "${KORA_API_KEY:?KORA_API_KEY must be set}"
: "${KORA_PRIVATE_KEY:?KORA_PRIVATE_KEY must be set}"
: "${SOLANA_DEVNET_RPC_URL:?SOLANA_DEVNET_RPC_URL must be set}"

cd "$(dirname "$0")/../server"
RPC_URL="$SOLANA_DEVNET_RPC_URL" exec kora --config kora.toml rpc start --signers-config signers.toml
