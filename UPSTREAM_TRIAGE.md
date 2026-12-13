# Upstream triage: lossless1024/StreaMonitor vs. the Rust port

Snapshot: 2026-12-13. Covers all 97 open issues and 14 open PRs of
`lossless1024/StreaMonitor`, issues closed since ~June 2026, and the fixes
that only exist in the `whimsical-c4lic0/StreaMonitor` fork (PRs 16, 20, 37,
39, 42), because upstream issues point at them.

"Status in Rust" comes from reading `rust/crates/*/src` on this date. Nothing
was tested against live sites. Rows marked *verify* are code-reading
conclusions that need a live check.

Legend: **done** = already handled, **partial** = handled but with a gap,
**missing** = not handled.

## Priority order

1. **CB recording is broken for everyone since 2026-12-11/12** (#387, #388,
   #389). The Rust recorder fetches playlists and segments with plain
   `reqwest`, which is exactly what the CDN now rejects. See R1.
2. **MFC**: age-gate cookie (#380, PR #383) and the playlist move to CMAF
   (fork PR 20). See S1, S2.
3. **CamSoda**: CDN rejects FFmpeg's TLS (PR #378, #387 comments). See S3.
4. **Stripchat**: 418 fallback and id re-resolve (#370, PR #377); key
   supply (#359, #283). See S4, N1, N2.

---

## sm-recorder

| ID | Items | Type | Summary | Status | Fix spec |
|----|-------|------|---------|--------|----------|
| R1 | #387 #388 #389, fork PR 42, fork issues 40/41 | site breakage | Since ~2026-12-11 `*.live.mmcdn.com` answers 403 to any client without a browser TLS/HTTP2 fingerprint (ffmpeg, curl/Schannel, streamlink all 403; curl_cffi `impersonate="chrome"` gets 200 over HTTP/3). Since the morning of 2026-12-12 the requests also need player-page headers, otherwise the body is `w3: Forbidden`. The playlist URL is bound to the client that obtained it: changing User-Agent gives `w3: session_duplicated`. `w3: claims_denied` means the show ended or went private, not a block. Changing IP does not help. | **missing** | `sm-recorder/src/http.rs` `ReqwestFetcher` is plain `reqwest` with `cfg.user_agent`; `sm_recorder::record` never receives `RecorderOptions::fetcher`, so every playlist/segment GET for CB goes out with a non-browser fingerprint and a UA different from the one the plugin used for `get_edge_hls_url_ajax`. Fix: (1) add a `Fetcher` backed by `sm_net::HttpClient` (wreq + emulation) and make it the default, or have `sm-app` pass it via `RecorderOptions::fetcher`; it must reuse the plugin's client settings (same emulation profile/UA, same proxy, same cookie jar). (2) Send `Referer: https://chaturbate.com/` (fork relay uses exactly this; add `Origin: https://chaturbate.com` too) on every playlist, init and segment request, through `StreamSource.headers`. (3) Treat a 403 whose body starts with `w3:` as a classified error: `claims_denied` -> stream ended (`Gone`), `session_duplicated`/`Forbidden` -> ask the site for a fresh stream (`fresh_stream`) and log the reason. (4) Forward `Range` only for segments, never for playlists (fork relay retries a playlist that came back 206 without Range). |
| R2 | #381 #369 #346 #342, PR #376, fork PR 13 | site breakage | CB LL-HLS/CMAF master (`/v1/edge/streams/origin.<room>.<ulid>/llhls.m3u8?token=<JWE>`) lists audio separately: `#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio_aac_128",...,URI="/v1/edge/.../chunklist_6_audio_<n>_llhls.m3u8?session=<uuid>"` and video variants carry `AUDIO="audio_aac_96"`. Variant URIs are absolute paths, so they must be resolved against the master URL (upstream bug was string concatenation). Recording only the video chunklist gives no audio; muxing both without alignment gives drift. | **done** | `sm-net/src/m3u8.rs` parses `EXT-X-MEDIA` and `AUDIO=`, `SiteBase::select_resolution` fills `StreamSource.audio_url`, `feeder.rs` runs a second track with its own `EXT-X-MAP`. Keep A/V aligned by `#EXT-X-PROGRAM-DATE-TIME`, which is what the upstream local-master fix relies on. *Verify* drift on a long recording once R1 is fixed. |
| R3 | #363, #342 (later comments) | site behaviour | CB LL-HLS changes the `session=` value mid-stream; chunklists can stall (no new segments for minutes) or return 403 on reload; upstream gets 30 s files in a loop and recordings stuck for hours without `-rw_timeout`. | **partial**, *verify* | The feeder has stall detection and `fresh_master_url` (CB overrides it). Gap: `Chaturbate::fresh_master_url` builds a brand-new `HttpClient::new()` with no proxy, so the new token is issued to a different client/exit than the one that then fetches it (see R1: tokens are client-bound). Use the plugin's own client. Also re-resolve both video and audio chunklists from the new master, not just the video one. |
| R4 | #349 #58 #115 #71 #43 #42 #236 #221 | reliability | Upstream: FFmpeg hangs forever, MP4 without moov after a crash, leftover 0-byte `.tmp.ts`. | **done** | Own feeder + `FfmpegTuning` stall settings + MKV/TS containers. No action. |
| R5 | #214 #232 #80 #61 #53 | feature | Split by time / size. | **done** | `segment_time`, `chunk_size_mb`, `chunk_duration_min`. *Verify* that SC (playlist-rewrite path) honours them, since #214 was SC-specific upstream. |
| R6 | PR #332 | perf | Upstream native HLS loop re-requested the playlist with no sleep when nothing was new. | **done** | Feeder paces reloads. No action. |
| R7 | PR #200, closed #358 | n/a | `-readrate 1.3` causes skipped frames. | **done** | Only relevant to the FFmpeg-direct path (`ffmpeg_read_rate`, default off). Keep default off. |
| R8 | #322 #53 #65 | feature | Contact sheet after recording. | **done** | `thumbnail.rs`. |
| R9 | #92 | bug | MFC master has two 1920x1080 variants (7 328 000 and 4 928 000 bps); upstream picked the wrong one for 60 fps streams. | *verify* | In `m3u8::select_variant`, when several variants share the wanted height prefer higher FRAME-RATE, then higher BANDWIDTH. |
| R10 | closed #353 | bug | BongaCams master has `#EXT-X-STREAM-INF` without `BANDWIDTH`; the Python m3u8 library threw. | *verify* | `parse_master` reads BANDWIDTH with a default of 0, so it should pass. Add a unit test with a BANDWIDTH-less STREAM-INF line. |

## sm-sites

| ID | Items | Type | Summary | Status | Fix spec |
|----|-------|------|---------|--------|----------|
| S1 | #380, PR #383, #237 #98 #94 | site breakage | `https://share.myfreecams.com/<user>` returns HTTP 200 and the tracking URL but omits the `class="campreview"` element unless the visitor accepted the 18+ prompt. The gate is the cookie `gw` on `.myfreecams.com`; the server only checks that it is present. Without it every model reads as offline. | **missing** (fallback path only) | `myfreecams.rs::share_page`: send `Cookie: gw=true`. The primary path (`api-edge.myfreecams.com/usernameLookup/<user>`) is not affected, so this only bites when the lookup fails. |
| S2 | fork issue 19, fork PR 20, fork issue 43 | site breakage | MFC moved from `https://previews.myfreecams.com/hls/NxServer/{sid}/ngrp:mfc_{a}{mid}.f4v_mobile_mhp1080_previewurl/playlist.m3u8` to `https://edgevideo.myfreecams.com/llhls/NxServer/{sid}/ngrp:mfc_{a}{mid}.f4v_cmaf/playlist_cmaf.m3u8` (`mid = 100000000 + model id`, `a = "a_"` when `is-wzobs` is true). The new master is CMAF with separate audio and video chunklists (`chunklist_<x>_session<n>_ao_b500000_cmaf.m3u8`, `..._vo_b1200000_cmaf.m3u8`). With the old URL every live model was reported **private**. | **missing**, *verify live* | Rust builds `https://edgevideo.myfreecams.com/hls/NxServer/{server}/ngrp:mfc_{phase}_{id}.f4v_mobile/playlist.m3u8` (lookup path) and the old `previews...` URL (share path), and `check_status` returns `Private` when the GET fails, which is the exact symptom reported. Change: try the `llhls/.../.f4v_cmaf/playlist_cmaf.m3u8` URL first, fall back to the current one; the split audio is already handled by `select_resolution`. Do not map "playlist GET failed" to `Private` for a model whose `vstate` is 0; return `Offline`/`Error`. Fork issue 43 shows FFmpeg failing TLS verification on `edgevideo.myfreecams.com` on some machines, so keep MFC on the internal fetcher (`allow_ffmpeg_network_fetch: false`). |
| S3 | PR #378, #229, #387 (CamSoda comments), fork PR 16 | site breakage | (a) `www.camsoda.com/api/v1/chat/react/<user>` returns 403 to a non-browser TLS fingerprint, which upstream showed as "rate limited". (b) The CDN (`*.livemediahost.com/.../index.ll.m3u8`) rejects FFmpeg's TLS fingerprint and Range requests with 403. | (a) **done**, (b) **missing** | (a) Site client already impersonates. (b) `CamSoda::INFO` uses the default `allow_ffmpeg_network_fetch: true`; set it to `false` so the internal fetcher is used, and depend on R1 for the browser fingerprint. Optional hardening of status parsing, from the working snippet in #387: no `stream.stream_name` -> offline; `stream.edge_servers` non-empty -> public; `stream.private_servers` non-empty -> private. URL shape is unchanged: `https://{edge_servers[0]}/{stream_name}_v1/index.ll.m3u8?multitrack=true&filter=tracks:v4v3v2v1a1a2&token={token}`. |
| S4 | #370 #368 #372 #374 #385, PR #377 | site breakage | Aug 2026: `/api/front/v2/models/username/{name}/cam` was removed (418). Current flow: `GET https://stripchat.com/api/front/users/user-ids/{username}` -> `{"id": N}`, then `GET https://stripchat.com/api/front/v2/models/{id}/cam`. Other id sources seen: `/api/front/v2/users/username/{username}` and `/api/models?modelsList={username}&limit=1` (`models[0].id`, compare `models[0].username`). Reported by three people: the id-based endpoints answer **418 when the client uses browser TLS impersonation** and 200 to a plain HTTP client with normal headers. A 404 on `/cam` can mean the cached id is stale (room renamed/recreated). | **partial** | Flow and endpoints are already the new ones. Gaps: (1) no non-impersonated fallback: on 418 (or 403 without a Cloudflare body) retry the same request once through a client with emulation off, and remember which mode worked for the process. `sm-net` only has the global `STRMNTR_IMPERSONATE=off`; it needs a per-client switch (N3). (2) On 404 from `/cam`, clear `model_id`, re-resolve once, retry, and only then return `NotExist`. (3) If `user-ids` fails, try the two alternative id endpoints before giving up. |
| S5 | #386, fork PR 37 | site breakage | Dec 2026: `/cam` no longer returns `cam.isCamActive` (KeyError upstream). Fork fix: public when `status == "public"` and `cam.isCamAvailable` and (`cam.isCamActive` if present, else `user.user.isOnline == true`). | **done / partial** | Rust never reads `isCamActive`; it uses `isCamAvailable || isLive`. Add `isOnline` to that OR so a missing `isLive` cannot turn a live room into `Online`. |
| S6 | #386 (fork PR 39), closed #356, #211 #173 | site breakage | SCVR: `broadcastSettings` vanished from `/cam` (May 2026); VR detection should rely on `user.user.isVr`. Fork PR 39 is a Python class-attribute bug (key cache filled on the subclass). | **done** | `is_vr_capable` checks `isVr` first and tolerates missing settings; key store is one global. No action. |
| S7 | #310 #340 #334 #319 | site breakage | SC serves a ~20 s promo clip (`.../cpa/v3/init.mp4`, playlist tagged `#EXT-X-MOUFLON-ADVERT`) when the variant URL is requested with `psch=v1`, without keys, or with stale `lastInfo`. v1 is gone server-side: request `psch=v2`. | **done / partial** | v2 decode exists, `is_cpa_advert` detects `/cpa/v1/` and `/cpa/v2/` and the tag. Add `/cpa/v3/` (or just `/cpa/`) to `is_cpa_advert`. When the master's pkey is unknown, do not fall through to the unauthenticated URL (it only yields the advert): fail the attempt with a clear "no Mouflon key for pkey X" error surfaced as the model's last error. |
| S8 | #354 #320 | bug | Upstream kept a stale `lastInfo`/stream name, so the second broadcast of the day was never recorded. | **done** | Stream name is refreshed on every status check. |
| S9 | #228 | question | "SC is WebRTC only now": false, HLS is served when the low-latency player is off. | n/a | No action. |
| S10 | #215 #50 | feature | Geo-blocked models: API blocked, CDN not. | **done** | Per-model proxy (`use_proxy`). |
| S11 | #150 #364 #253 | feature | Record private/ticket shows with the user's own session. | **done**, limited | `spy_private_enabled` + `stripchat_cookies` -> `POST /api/front/v2/models/{id}/spyOn`. See "Won't do" for DRM-protected shows. Missing extra: a notification when a model enters private (A4). |
| S12 | #160 | feature | SC white-label domains share the backend. | **missing**, low | Optional `stripchat_domain` config used for API and Referer. Only if asked for. |
| S13 | #242 | site breakage | CB shows an identity/age verification page to EU IPs. No endpoint or cookie details were posted. | **missing**, unknown | `get_edge_hls_url_ajax` is an API call and may be unaffected; nobody confirmed. Cheap mitigation: allow a per-site cookie string (C1) so a verified browser session can be reused, and document per-site proxy. Needs a capture from an EU exit before coding anything else. |
| S14 | #337, closed #339 | site behaviour | Some CB rooms return an `llhls.m3u8?token=<JWE>` URL (A/B test); upstream bulk status also dropped models. | **done** | Token is used as issued, master treated as single-use. Rust has no CB bulk path, so the bulk bug does not apply. |
| S15 | #147 #244 #72 #112 #218, PR #273 | rate limit | CB 429 / Cloudflare when many models are polled. PR #273: persistent session, hit the room page once for cookies, `Referer`/`Origin`, jittered backoff. | **partial** | Backoff with jitter and two endpoints exist. Add `Referer: https://chaturbate.com/{room}/` and `Origin: https://chaturbate.com` to the POST, enable the cookie jar on the CB client, and add global pacing (A1). |
| S16 | #199 #321 #55 | bug | CB `room_status: "public"` with empty `url`. | **done** | Mapped to `Restricted`. |
| S17 | PR #375 | site breakage | Cams.com playlist host: `https://camshls.cams.com/cdn-{username_lower}.m3u8` (was `camscdn.cams.com/camscdn/...`). | **done** | Already the new URL. |
| S18 | #343 | site breakage | XLoveCam: when a model sets a room goal, `performer.hlsPlaylistFree` in `getPerformerRoom` is empty. Reporter found no working URL. | **missing**, needs capture | Rust then returns `Private`. Capture a `getPerformerRoom` response for a goal room and look for another playlist field; until then report `Online` (not `Private`) when `online` is true and `hlsPlaylistFree` is empty, and log the performer object keys at debug. |
| S19 | #235 | bug | BongaCams username `asya-` (URL `bongacams.com/asya-#!/`): works, but the upstream web UI could not address it. | **partial** | `bongacams.rs` puts the username into the form body and Referer unencoded; use `url_encode`. Web routes: see W2. |
| S20 | #325 | bug | BC: connection aborted right after a recording ends threw upstream. | **done** | Non-OK response returns `Status::Error`. |
| S21 | #95 #77 | bug | Cam4: `webchat.cam4.com/requestAccess?roomname=` can return `privateStream: true` while the show is public (only chat is restricted), and the reverse. | **missing** | `cam4.rs` returns `Private` as soon as `privateStream` is true. Change: still call `/rest/v1.0/profile/{user}/streamInfo`; if `cdnURL` is present and the playlist answers 200, return `Public`; otherwise `Private`. |
| S22 | #104 | bug | Cam4: after a broadcast ends upstream rechecked every 2 s; the REST API bans aggressive clients. | **done**, *verify* | Statuses map to normal sleeps. Confirm that a 204 from `streamInfo` followed by `Offline` uses `sleep_on_offline`, not the error path. |
| S23 | #379, closed #373 | support | Cam4 "error on downloading": VPN routing; FFmpeg/GnuTLS certificate failure. | n/a | Covered by R1 (internal fetcher). |
| S24 | #125 | site breakage | Streamate: public shows failed upstream ("tuple indices"), site now wants login for some views. | *verify* | Rust uses `manifest-server.naiadsystems.com/live/s:{user}.json?last=load&format=mp4-hls`. Needs a live check. |
| S25 | #54 | support | Flirt4Free "unknown error" for one user; maintainer could not reproduce. | *verify* | No details. |
| S26 | #151 | bug | MFC: some users have no `share.myfreecams.com` page. | **done** | `usernameLookup` is the primary path. |
| S27 | #338 #62 #49 | feature | New sites: swag.live, "buzzcat", "LJ". | won't do | See below. |

## sm-net

| ID | Items | Type | Summary | Status | Fix spec |
|----|-------|------|---------|--------|----------|
| N1 | #359 #336 #340 #385 #374 #283, closed #298 #261 #290 | site breakage | Mouflon key pairs change with each player (MMP) release and the pdkey is no longer extractable by regex: the Doppio chunk is obfuscated and no longer named in `main.js`. Known pairs from the threads: `Zeechoej4aleeshi -> ubahjae7goPoodi6`, `Ook7quaiNgiyuhai -> EQueeGh2kaewa3ch` (the `8iPRUU0AnxoOSif9` value visible in the player's `Ce` object for the same pkey is reported to be a decoy), `Fq6m2TO2ZeBkRPm9 -> xb6di1NF9EFXHUwb` (player v2.7.2), `1Dzcc6OjP73LKbtI -> Y64UVwX5RrIWnOLp` (v2.8.3). Player was at v2.16.1 by late 2026. The community keeps a ready `stripchat_mouflon_keys.json` in the repo `kesamom/stripchat_mouflon`. Which key is used is decided by the `#EXT-X-MOUFLON:PSCH:v2:<pkey>` lines of the master. | **partial** | `mouflon.rs` ships three default pairs and extractors for the v2.1.1/v2.1.3/legacy layouts, which no longer match current players. Do: (1) add the two newer pairs to the defaults; (2) keep `stripchat_mouflon_keys.json` user-editable and merge it over defaults (already loaded; never let a failed extraction overwrite user entries); (3) add an opt-in "update keys from URL" setting that merges a remote JSON object `{pkey: pdkey}`; (4) expose add/remove key in CLI/web/GUI (`add_key`/`remove_key` exist); (5) when a master announces only unknown pkeys, report it as the model's error with the pkey (`announced_pkey` exists). |
| N2 | #334, PR #268 | site breakage | SC renamed the config field `features` to `featureSettings` (Feb 2026), breaking the MMP version lookup. | **partial** | `mmp_version_from_config` checks `featuresV2` and `features` only. Add `featureSettings`. The HTML fallback (`"mmpVersion":"v..."`) already covers the gap. |
| N3 | #370, PR #377 | capability | Needed by S4. | **missing** | Per-client (or per-request) switch to send without TLS emulation, with ordinary headers and the configured UA. Today only the process-wide `STRMNTR_IMPERSONATE` exists. |
| N4 | #361 | bug | Corrupt key cache (`Extra data: line 1 column 41`) stopped the Python app. | **done** | `load_from_cache` ignores parse errors. Raise the log level from debug to warn so the user knows the file was ignored. |
| N5 | PR #306 | hardening | Missing/odd Doppio JS, regex-special characters in pkey. | **done** | `dec_key` uses a plain substring search. |
| N6 | #323 | bug | TLS EOF on `edge-hls.doppiocdn.net`. | **done** | Five CDN TLDs are tried in random order with retries. |
| N7 | #246 | obsolete | Oct 2025 trick `playlistType=standard&psch=v1&pkey=` for unencrypted playlists. | n/a | v1 was removed server-side. Do not implement. |

## sm-app (bot loop, manager, config, CLI)

| ID | Items | Type | Summary | Status | Fix spec |
|----|-------|------|---------|--------|----------|
| A1 | #147 #112 #72 #244, PR #129 | feature | Request pacing per site, to avoid 429/Cloudflare with large lists. | **missing** (no limiter found in `sm-app`) | Per-site token bucket or start-up stagger for status checks, with a `min_request_interval_ms` per site in config; honour `Retry-After`. |
| A2 | #76 | feature | Limit on simultaneous recordings. | **missing** | `max_concurrent_recordings` (0 = unlimited) as a semaphore around the record call; show "waiting for slot" as status. |
| A3 | #36 #362 | feature | One model on several sites: record only the preferred one, fall back to the others. | **done** | `group.rs` (pairings, primary). |
| A4 | #103 #253 #187, PR #357 | feature | Notifications: recording started/stopped, model went private, periodic summary; Telegram in PR #357. | **missing** | Generic event hook: config `notify.webhook_url` (POST JSON `{event, site, username, status, file, time}`) and/or `notify.command` template. Telegram is then one `sendMessage` webhook. Events: online, record start, record end (with reason), entered private, error threshold. |
| A5 | #65 #209, closed #355 | feature | Post-processing: run a script on a finished file; move finished files to a "completed" directory; option to skip the remux. | **missing** | `completed_dir` (+ optional per-model subfolder) and `post_process_command` with `{file}` `{site}` `{username}` placeholders, run with a concurrency of 1 so large remuxes do not compete for disk I/O (#209). |
| A6 | #294 | feature | Configurable log directory. | **partial**, *verify* | `cli.rs::log_dir()` is a fixed function; add `log_dir` to config/env. |
| A7 | #85 #121 #157 | feature | Run headless / as a service. | **done** | `streamonitor-cli` binary + web API. Add a sample systemd unit to docs if wanted. |
| A8 | #69 #329 | bug | Disk-space guard did not stop cleanly / ignored the setting. | **done** | `min_free_disk_percent` checked in `bot.rs`. |
| A9 | #56 | feature | Show "online" for models whose recording is stopped. | **missing**, low | Optional light status poll for stopped models. |
| A10 | #99 #32 | feature | Transcode to HEVC/AV1. | **done** | `EncodingConfig`. |
| A11 | #341 | feature | Use yt-dlp as the downloader. | won't do | yt-dlp also 403s on the affected CB rooms; the internal fetcher plus the N_m3u8DL-RE option cover this. |
| A12 | #26, #352 | feature | Save chat alongside the video. | **missing**, later | Would be a per-site websocket logger writing a subtitle/sidecar file. Not scheduled. |
| A13 | #238 #366 | n/a | ZeroMQ control. | n/a | Replaced by the REST/WS API. |

## sm-core (config)

| ID | Items | Type | Summary | Status | Fix spec |
|----|-------|------|---------|--------|----------|
| C1 | #242 #150 #364 | feature | Per-site cookies / headers from the user's browser session. | **partial** | Only `stripchat_cookies` exists. Extend `SiteOptions` with `cookies: String` and `extra_headers`, applied by `SiteBase` to the site client and copied into `StreamSource.headers`. |
| C2 | #63 #102 #78 #121 | feature | Proxy support; web bind address and port. | **done** | `proxies`, `web_host`, `web_port`. |
| C3 | R1 | bug | Recorder proxy choice. | **partial** | `ReqwestFetcher` takes "first enabled proxy", not the proxy the plugin is using (`SitePlugin` exposes the current proxy). Fixed by R1 if the fetcher is built from the plugin's client. |

## sm-web / sm-gui

| ID | Items | Type | Summary | Status | Fix spec |
|----|-------|------|---------|--------|----------|
| W1 | #187 | feature | REST API for status and control. | **done** | `/status`, `/models`, `/groups`, `/config`, `/ws`. |
| W2 | #235 | bug | Usernames with URL-special characters could not be removed from the web UI. | *verify* | Routes are `/models/{username}/{site}`; make sure the dashboard percent-encodes the username and the handler decodes it. The `?site=&username=` query fallback in `api.rs` already exists. |
| W3 | #327, closed #324 | feature | Sort by status with online/recording first; case-insensitive name sort. | *verify* | Dashboard and GUI table sort order. |
| W4 | #254 | feature | Light theme. | **missing**, low | `prefers-color-scheme` in the dashboard CSS. |
| W5 | #30 | feature | VR playback metadata in files. | **done** | `VrConfig`, `mkv_edit.rs`, filename suffix. |

## Not applicable (support questions, Python/Docker packaging)

#34 #51 #64 #74 #157 #201 (FFmpeg missing/old/without TLS), #161, #119, #152
(old Cloudflare throttling, superseded), #221 #236 #248 #259 (superseded SC
breakages), #222 #241 #345 #360 #129 (Docker/NAS packaging), #351 #366 #352
(Python dependencies and branches), #335 (legal question), #344 (rename
suggestion), #73 (plugin tutorial: documentation only), PR #384 (8 000-line
unreviewable "my version"), PR #332 #306 #200 (covered above as done).

## Won't do

| Items | Reason |
|-------|--------|
| #382, and DRM-affected parts of #150 #364 | Stripchat ticket/private shows are moving to browser DRM ("Protected Play"; recordings come out as green/grey frames with audio). Circumventing DRM is out of scope. The spy feature stays for shows that are still served as plain HLS; when a recording turns out to be encrypted, detect it and stop with a clear message instead of saving garbage. |
| #338 (swag.live) | Reported as DRM-protected. |
| #228 (WebRTC capture) | HLS is still available for public shows; a WebRTC recorder is a separate product. |
| #283 (alternate unencrypted SC playlist domain) | Capped at 480p, trivially closed by the site, and the thread asked not to publish it. The keyed path is the supported one. |
| #341 (yt-dlp backend) | Adds a dependency without solving the 403s. |
| #62 #49 (buzzcat, "LJ") | No details or demand; each new site is a separate request. |
| #26 (chat overlay rendered into the video) | Would need screen recording; a sidecar chat log (A12) is the acceptable form. |
| CB EU age verification bypass (#242) | Reusing the user's own verified session cookies (C1) is fine; defeating the verification itself is not. |
