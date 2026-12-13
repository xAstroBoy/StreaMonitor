# StreaMonitor

[![Build & Release](https://github.com/xAstroBoy/StreaMonitor/actions/workflows/build.yml/badge.svg)](https://github.com/xAstroBoy/StreaMonitor/actions/workflows/build.yml)

Monitors live cam sites and records shows automatically. Written in Rust: one
process runs the monitor, the recorder, a web dashboard and a desktop app.

The previous C++ (and Python-port) implementation is kept in git under the tag
`cpp-final`.

## Download

Grab a build from the [Releases](https://github.com/xAstroBoy/StreaMonitor/releases) page.

| Platform | File | Contents |
|---|---|---|
| Windows | `StreaMonitor-Windows-x64.zip` | StreaMonitor, StreaDLNA, Sorter, StripHelper, ThumbnailTool |
| Linux | `StreaMonitor-Linux-x64.tar.gz` | headless `streamonitor` (console + web dashboard) |
| Docker | `ghcr.io/xastroboy/streamonitor` | headless, see below |

**No FFmpeg needed.** StreaMonitor records, joins and repairs recordings and
makes previews in-process (pure Rust demuxers and Matroska/MP4/MPEG-TS
muxers). An `ffmpeg_path` left in an older `app_config.json` is ignored.
StripHelper transcodes natively (NVENC on NVIDIA GPUs, otherwise Media
Foundation or OpenH264). Every recording is tagged with the model, site,
start time and source URL (the URL is left out in incognito mode). An
interrupted recording stays playable, and is repaired the next time
StreaMonitor starts.

The HEVC decoder (`crates/sm-hevc`), `crates/sm-decode` and StripHelper contain
code ported from FFmpeg and are licensed LGPL-2.1-or-later; see the `NOTICE`
file in each.

## Running

| Command | What it does |
|---|---|
| `StreaMonitor` | desktop app + web dashboard (http://localhost:5000) |
| `StreaMonitor --minimized` | same, starting hidden in the tray (used by *Start with Windows*) |
| `StreaMonitor --cli` | headless: interactive console + web dashboard |
| `StreaMonitor --cli --help` | all console options |

Settings live in `app_config.json` and the model list in `config.json`, next to
the exe (or in `STRMNTR_CONFIG_DIR`). Files written by the C++ build load as-is.

**Change the web password** (`web_username` / `web_password`, default
`admin`/`admin`): the dashboard listens on the whole network by default.

## Features

- **18 sites**: StripChat (+VR), Chaturbate, CamSoda, Flirt4Free, DreamCam (+VR),
  Streamate, BongaCams, Cam4, Cams.com, MyFreeCams, XLoveCam, FanslyLive,
  Cherry.tv, Amateur.tv, SexChat.hu, ManyVids.
- **One file per show**: brief drops, CDN switches and token expiry are ridden
  out for `resume_grace_sec` (default 120 s) and the recording continues in the
  same file.
- **Browser-grade HTTP**: requests use a real browser TLS/HTTP2 fingerprint
  (needed by Chaturbate's CDN), with proxy pools (HTTP/HTTPS/SOCKS4/4a/5/5h).
- **Live previews**: grid thumbnails, and a smooth live view with audio when a
  preview window is open.
- **Contact sheets** after each recording (skips black/frozen frames).
- **Cross-site groups**, mobile/desktop folder sorting, chunking by size or
  duration, concurrent-recording limit, per-site request pacing.
- **Notifications** (webhooks / commands) and a **post-processing** command.
- **Web dashboard**: live updates over WebSocket, works with thousands of models,
  light/dark, mobile-friendly.
- **Refuses DRM-protected streams** instead of saving garbage.

## Tools

| Tool | Purpose |
|---|---|
| **StreaDLNA** | DLNA/UPnP server for TVs and VR players. Several servers in one process (default "StreaMonitor" on 8200 and "Movies" on 8201), curated browse tree (Live now, Recent, Models, VR/Mobile/Normal, Pipeline, Folders), streams recordings while they are still being written, shows per-device stalls. Admin page answers on this PC only unless `admin_password` is set. |
| **Sorter** | Sorts finished recordings into `Model/Year/Month/{VR,NO VR}` and maintains symlink views. |
| **StripHelper** | Merges, repairs and tags recordings; Explorer context menu. |
| **ThumbnailTool** | Batch contact sheets, cover embedding and VR tagging. |

## Docker

```sh
cp .env.example .env        # set STRMNTR_PASSWORD at least
docker compose up -d
docker attach streamonitor  # console (detach: Ctrl+P, Ctrl+Q)
```

Settings and the model list go to `./config`, recordings to `./downloads`.

## Building

Requires stable Rust. The HTTP stack builds BoringSSL, which needs **NASM** and
**libclang** (on Windows: NASM and LLVM; `.cargo/config.toml` holds default
paths, override with `ASM_NASM` and `LIBCLANG_PATH`).

```sh
cargo build --release -p streamonitor          # desktop + CLI
cargo build --release -p streamonitor --no-default-features   # headless only
cargo build --release -p strea-dlna -p sorter -p strip-helper -p thumbnail-tool
cargo test --workspace
cargo test -p sm-sites --test live -- --ignored   # live probes against every site
cargo run -p sm-sites --example probe -- --all     # same, as a table
```

The web dashboard (Svelte) is prebuilt into `crates/sm-web/ui`. To change it:
`cd crates/sm-web/frontend && npm install && npm run build`.

### Layout

| Crate | Role |
|---|---|
| `sm-core` | shared types, settings, site/recorder/control contracts |
| `sm-net` | HTTP client (browser impersonation), proxy pool, HLS parser, Mouflon |
| `sm-sites` | one plugin per site |
| `sm-media` | TS/fMP4/MKV demuxers, timestamp repair, MKV/MP4/TS muxers, file join |
| `sm-recorder` | HLS recorder (native muxer), previews, contact sheets |
| `sm-app` | bot loop, manager, groups, notifications, CLI |
| `sm-web` | web server and dashboard |
| `sm-gui` | desktop app (egui) |
| `streamonitor` | the `StreaMonitor` executable |
| `tools/*` | StreaDLNA, Sorter, StripHelper, ThumbnailTool |
