#!/usr/bin/env bash
set -euo pipefail

HOST_NAME="com.shieldblock.ytdlp"
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_PATH="$REPO_DIR/target/release/yt-native-host"
EXT_ID="${1:-}"
if [[ "$EXT_ID" == "--extension-id" ]]; then EXT_ID="${2:-}"; fi

echo ""
echo "=== ShieldBlock Rust Native Host Installer (macOS / Linux) ==="

if [[ ! -x "$BIN_PATH" ]]; then
  echo "Building release binary with cargo..."
  (cd "$REPO_DIR" && cargo build --release)
fi

if [[ -z "$EXT_ID" ]]; then
  echo "Open ShieldBlock -> YouTube Setup (or chrome://extensions) and paste your 32-char Extension ID:"
  read -r -p "Extension ID: " EXT_ID
fi

if [[ ! "$EXT_ID" =~ ^[a-p]{32}$ ]]; then
  echo "Error: Invalid Chrome Extension ID '$EXT_ID'." >&2
  exit 1
fi

MANIFEST_JSON=$(cat <<EOF
{
  "name": "$HOST_NAME",
  "description": "ShieldBlock Rust native host for fast YouTube downloads",
  "path": "$BIN_PATH",
  "type": "stdio",
  "allowed_origins": [
    "chrome-extension://$EXT_ID/"
  ]
}
EOF
)

TARGETS=()
if [[ "$(uname -s)" == "Darwin" ]]; then
  BASE_DIRS=(
    "$HOME/Library/Application Support/Google/Chrome"
    "$HOME/Library/Application Support/Chromium"
    "$HOME/Library/Application Support/BraveSoftware/Brave-Browser"
    "$HOME/Library/Application Support/Microsoft Edge"
  )
  DEFAULT_DIR="$HOME/Library/Application Support/Google/Chrome"
else
  BASE_DIRS=(
    "$HOME/.config/google-chrome"
    "$HOME/.config/chromium"
    "$HOME/.config/BraveSoftware/Brave-Browser"
    "$HOME/.config/microsoft-edge"
  )
  DEFAULT_DIR="$HOME/.config/google-chrome"
fi

for dir in "${BASE_DIRS[@]}"; do
  [[ -d "$dir" ]] && TARGETS+=("$dir/NativeMessagingHosts")
done
[[ ${#TARGETS[@]} -eq 0 ]] && TARGETS+=("$DEFAULT_DIR/NativeMessagingHosts")

for tdir in "${TARGETS[@]}"; do
  mkdir -p "$tdir"
  printf '%s\n' "$MANIFEST_JSON" > "$tdir/$HOST_NAME.json"
  echo "Installed manifest: $tdir/$HOST_NAME.json"
done

echo "Done! Binary: $BIN_PATH"
