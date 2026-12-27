# yt-dpl-lite-rs (`yt-native-host`)

A lightweight, single-binary **Rust Chrome Native Messaging host** for fast YouTube audio and video downloads — built with zero Python and zero Node.js runtime dependencies for the **ShieldBlock** browser extension.

---

## Overview

Browser extensions cannot run native binaries or merge separate high-resolution video and audio tracks directly. `yt-native-host` bridges that gap as a minimal on-demand stdio process started by Chrome/Edge/Chromium only during active YouTube downloads and automatically cleaned up when idle or disconnected.

### Architecture & Download Pipeline

```mermaid
flowchart LR
    EXT["Browser Extension<br/>(Chrome / Edge)"] -- "4-byte LE JSON<br/>(stdin)" --> MAIN["src/main.rs<br/>Command Loop &amp; Task Registry"]
    MAIN -- "spawn worker thread" --> DL["src/download.rs<br/>InnerTube Resolver &amp; Downloader"]
    DL --> RES["Multi-Client Resolve<br/>VISIONOS → ANDROID → WEB (+cookies)"]
    RES --> FMT["Format Selector<br/>best / height / audio-m4a"]
    FMT -- "Direct URL" --> CHUNK["8 MiB Resumable<br/>Range Chunks"]
    FMT -- "SABR / URL-less" --> SABR["src/sabr.rs<br/>UMP / Protobuf Streamer"]
    CHUNK --> FFMPEG["ffmpeg<br/>MP4 Merge &amp; Clip Trim"]
    SABR --> FFMPEG
    FFMPEG --> OUT["~/Downloads<br/>Title [Tag].mp4 / .m4a"]
    DL -- "PROGRESS / DONE / ERROR<br/>(stdout)" --> EXT
```

---

## Key Functions & Capabilities

### 1. Multi-Client YouTube Stream Resolution (`src/download.rs`)
- **Client fallback chain (`resolve_video`)**:
  1. **`VISIONOS`** — fetches watch-page `INNERTUBE_API_KEY` + `VISITOR_DATA` and requests classic direct stream URLs.
  2. **`ANDROID`** (`20.10.38`) — fallback when `VISIONOS` is unavailable.
  3. **`WEB` + Browser Cookies** — uses cookies forwarded from the browser (`chrome.cookies`) to handle signed-in or age-gated videos.
- Surfaces human-readable `playabilityStatus` errors (`playability_error`) instead of generic JSON parse failures.
- Includes best-effort `signatureCipher` deciphering (`fetch_player_js`, `decipher_signature`, `decipher_format_url`) for reverse/slice/swap operations.

### 2. Format & Audio Track Selection (`select_formats`)
- **Original Audio Track Priority (`audio_track_rank` / `sort_audio_formats`)**: On multi-language or auto-dubbed YouTube videos, audio tracks are ranked before bitrate so the **original** track (`acont=original`, `audioTrack.id` ending in `.4`, or `original` in `displayName`) is always preferred over dubbed, auto-dubbed, and descriptive tracks. Single-language and unlabelled tracks fall back to `audioIsDefault` and then highest bitrate.
- **`audio-m4a`**: Selects the highest-ranked/highest-bitrate `audio/mp4` (AAC) stream and saves directly as `.m4a` with zero re-encoding.
- **Numeric height (`"1080"`, `"720"`, `"480"`, `"360"`) or `"best"`**: Selects the best matching video track plus the highest-ranked audio track, then merges them into `.mp4` via `ffmpeg`.
- **Progress Reporting (`send_progress`)**: Estimates total size from `contentLength` (falling back to `length`) and clamps reported progress cleanly to `0–100%`.

### 3. Resumable Chunked & SABR Downloading
- **Direct Range Downloader (`download_bytes_chunks`)**: Streams downloads directly to disk in **8 MiB bounded Range chunks** with per-chunk retries, partial-file resume on retry, cancellation checks (`AtomicBool`), and automatic temp-file cleanup on completion.
- **SABR / UMP Downloader (`src/sabr.rs`)**: Lightweight hand-written Protobuf + UMP varint encoder/decoder (`encode_msg`, `decode_msg`, `read_ump_varint`, `Dl::run`) for streams exposed via `serverAbrStreamingUrl`.

### 4. FFmpeg Merging & Clip Trimming (`run_ffmpeg`)
- Merges separate adaptive video + audio streams into a single seekable `.mp4`.
- Supports optional `startTime` and `endTime` (`parse_timestamp`, e.g. `"1:23"` or `"90"`) to download/trim only the requested clip range.

### 5. Cross-Platform Output & File Explorer Integration
- Saves to `~/Downloads` (or `%USERPROFILE%\Downloads` on Windows) using `%(title).80s [Tag].%(ext)s`.
- Sanitizes illegal filesystem characters (`sanitize_filename`) and auto-deduplicates collisions (`(1)`, `(2)`, ...).
- `OPEN_PATH` opens the file or reveals it in the native file manager:
  - **Windows**: `explorer.exe /select,"<path>"` (via `CommandExt::raw_arg`)
  - **macOS**: `open -R "<path>"` (Finder)
  - **Linux**: `xdg-open "<parent_dir>"`

---

## Native Messaging Protocol

Uses Chrome's standard stdio framing (`src/native.rs`): a **4-byte little-endian `u32` length prefix** followed by UTF-8 JSON (frames capped at 10 MiB for safety).

### Extension → Host (stdin)
| Command | Payload | Behavior |
| :--- | :--- | :--- |
| `PING` | `{"type": "PING"}` | Replies `{"ok": true, "version": "0.1.0"}` |
| `START` | `{"type": "START", "taskId": "...", "url": "https://...", "quality": "best\|1080\|720\|480\|360\|audio-m4a", "startTime": "0:30", "endTime": "2:00", "cookies": [{"name": "...", "value": "..."}]}` | Spawns a worker thread to resolve, download, and (if needed) merge/trim |
| `CANCEL` | `{"type": "CANCEL", "taskId": "..."}` | Sets the task's `AtomicBool` cancel flag and replies `CANCELLED` |
| `OPEN_PATH` | `{"type": "OPEN_PATH", "filePath": "...", "showInFolder": true}` | Opens the file or highlights it in Explorer/Finder/file manager; replies `{"ok": true\|false}` |

### Host → Extension (stdout)
| Event | Payload |
| :--- | :--- |
| `PROGRESS` | `{"type": "PROGRESS", "taskId": "...", "progress": 42, "speedMBps": 8.4, "detail": "..."}` |
| `DONE` | `{"type": "DONE", "taskId": "...", "filePath": "...", "filename": "..."}` |
| `ERROR` | `{"type": "ERROR", "taskId": "...", "error": "..."}` |
| `CANCELLED` | `{"type": "CANCELLED", "taskId": "..."}` |

When Chrome closes `stdin`, `main()` drains any final queued replies and signals all active download threads to stop cleanly so no orphan processes remain.

---

## Project Structure

```text
yt-dpl-lite-rs/
├── Cargo.toml                  # Crate config (serde, serde_json, reqwest blocking+json)
├── Cargo.lock                  # Locked dependency graph
├── .gitignore                  # Excludes /target/, local host manifest, and local cargo config
├── README.md                   # Documentation
├── src/
│   ├── main.rs                 # Entry point, stdio framing loop, task cancel registry, OPEN_PATH
│   ├── native.rs               # 4-byte LE length-prefixed JSON frame writer (write_frame)
│   ├── download.rs             # InnerTube resolver, format picker, chunked downloader, cipher decipher, ffmpeg merge/clip
│   └── sabr.rs                 # Minimal Protobuf + UMP varint SABR stream client
└── scripts/
    ├── install-host.ps1        # Windows installer (builds release, writes BOM-free UTF-8 manifest, sets HKCU Chrome/Edge keys)
    ├── uninstall-host.ps1      # Windows uninstaller (removes HKCU registry keys and generated manifest)
    ├── install-host.sh         # macOS & Linux installer (Chrome, Chromium, Brave, Edge)
    └── uninstall-host.sh       # macOS & Linux uninstaller
```

---

## Prerequisites

- **Rust** (stable toolchain, 2021 edition)
- **FFmpeg** on `PATH` *(optional for `.m4a` audio-only; required for 1080p/4K `.mp4` merging and Clip trimming)*:
  - Windows: `winget install Gyan.FFmpeg`
  - macOS: `brew install ffmpeg`
  - Ubuntu / Debian: `sudo apt install ffmpeg`

---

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

### Run Tests
```bash
cargo test
```

### Verify Connection (Optional)
Open **ShieldBlock → YouTube Setup** (in the popup footer or Settings top tab) and click **Test Connection** — it should display **Connected ✓ (`0.1.0`)**.

### Uninstall
- **Windows**: `powershell -ExecutionPolicy Bypass -File scripts\uninstall-host.ps1`
- **macOS / Linux**: `./scripts/uninstall-host.sh`
