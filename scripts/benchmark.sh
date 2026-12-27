#!/usr/bin/env bash
set -euo pipefail

# Benchmark yt-native-host vs yt-dlp on the same URL
# Reports average speed MB/s and time-to-complete for 3 runs

HOST_BINARY="target/release/yt-native-host.exe"
YT_DLP="yt-dlp"
URL="https://www.youtube.com/watch?v=dQw4w9WgXcQ"
OUTPUT_DIR="/tmp/bench"
mkdir -p "$OUTPUT_DIR"

# Warm up the host
cargo build --release 2>/dev/null
[ -f "$HOST_BINARY" ] || { echo "HOST_BINARY not found at $HOST_BINARY"; exit 1; }
"$HOST_BINARY" PING < /dev/null > /dev/null 2>&1 || true

run_one() {
  local out="$OUTPUT_DIR/host-$1.mp4"
  local t0=$(date +%s%3N)
  timeout 120 "$HOST_BINARY" START --taskId B --url "$URL" --quality best --out "$out" 2>&1 || true
  local t1=$(date +%s%3N)
  if [ -f "$out" ]; then
    local size=$(du -h "$out" | cut -f1)
    local dur_ms=$((t1 - t0))
    local dur_s=$((dur_ms / 1000))
    [ "$dur_s" -eq 0 ] && dur_s=1
    echo "$size / $dur_s s = $(awk "BEGIN {printf \"%.2f\", $size/$dur_s/1024/1024}") MB/s"
  else
    echo "FAIL: $out not produced"
  fi
}

echo "=== 3 runs of yt-native-host ==="
s1=$(run_one 1)
s2=$(run_one 2)
s3=$(run_one 3)
echo "$s1; $s2; $s3"

echo ""
echo "=== yt-dlp baseline (single run) ==="
out_dlp="$OUTPUT_DIR/dlp.mp4"
timeout 120 "$YT_DLP" -f "bestvideo[ext!=webm]+bestaudio[ext!=webm]"/mp4 -o "$out_dlp" "$URL" 2>&1 || true
if [ -f "$out_dlp" ]; then
  size=$(du -h "$out_dlp" | cut -f1)
  t0=$(date +%s%3N)
  # wait for write to settle
  sleep 1
  t1=$(date +%s%3N)
  dur_s=$(( (t1 - t0) / 1000 ))
  [ "$dur_s" -eq 0 ] && dur_s=1
  echo "$size / $dur_s s = $(awk "BEGIN {printf \"%.2f\", $size/$dur_s/1024/1024}") MB/s"
else
  echo "yt-dlp FAIL: $out_dlp not produced"
fi
