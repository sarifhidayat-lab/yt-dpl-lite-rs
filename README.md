# yt-dpl-lite-rs (`yt-native-host`)

A lightweight, zero-Python, zero-Node **Rust Chrome Native Messaging host** for fast YouTube downloads in the ShieldBlock extension (`C:\code\ad-blocker-extension`).

## Features
- **Protocol**: Chrome Native Messaging (stdio, 4-byte LE uint32 length-prefixed JSON):
  - Inbound: `PING`, `START {taskId, url, quality, startTime?, endTime?, cookies?}`, `CANCEL {taskId}`, `OPEN_PATH {filePath, showInFolder}`
  - Outbound: `PROGRESS`, `DONE {filePath, filename}`, `ERROR`, `CANCELLED`
- **Multi-Client Resolver**: `VISIONOS` (classic direct URLs) → `ANDROID` → `WEB` (with browser cookies forwarded from `chrome.cookies` for age-gated/login videos).
- **Resumable Chunked Downloads**: 8 MiB bounded Range chunks with retries, streaming disk writes, and automatic temp cleanup.
- **Qualities & Clips**: `"best"`, numeric heights (`"1080"`, `"720"`, `"480"`, `"360"`), `"audio-m4a"`, plus optional `startTime`/`endTime` clip trimming and `.mp4` merging via `ffmpeg`.
- **Cross-Platform**: Windows (`explorer.exe /select`), macOS (`open -R`), and Linux (`xdg-open`).

## Build & Install

### Windows (PowerShell)
```powershell
cargo build --release
powershell -ExecutionPolicy Bypass -File scripts\install-host.ps1 -ExtensionId <YOUR_32_CHAR_EXTENSION_ID>
```

### macOS & Linux
```bash
cargo build --release
chmod +x scripts/install-host.sh scripts/uninstall-host.sh
./scripts/install-host.sh <YOUR_32_CHAR_EXTENSION_ID>
```

### Uninstall
- **Windows**: `powershell -ExecutionPolicy Bypass -File scripts\uninstall-host.ps1`
- **macOS / Linux**: `./scripts/uninstall-host.sh`
