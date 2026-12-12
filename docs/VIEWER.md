# Sill Windows viewer

`crates/sill-viewer` is a library containing the portable viewer core and plain
Win32/D3D11 GUI. `sill-windows.exe` both hosts and views; `view` opens **Connect**. The protocol, persistence, discovery, keymap, input and session
code also compile and test on macOS; `test` remains available for headless checks.
No UI framework or new dependency version is used.

## Running

Build with `cargo build --workspace --release`. On Windows, set `FFMPEG_DIR`
to the FFmpeg 8.1 shared distribution, containing `include`, `lib` and `bin`.
`build.rs` links avcodec/avutil/swscale and copies avcodec-62, avutil-60,
swscale-9 and swresample-6 DLLs into the Cargo profile directory beside the
executable, and its `deps` directory for tests. There is no build-time bindgen
or additional Windows C toolchain. Regenerate the checked-in bindings with
`scripts/gen-ffmpeg-bindings.sh`; the original generated header is retained.

```powershell
sill-windows view
sill-windows view --dev-self
sill-windows view --host 'Work Mac' --source desktop --stats-file C:\Temp\viewer.jsonl
sill-windows view --host my-pc:7455 --source 'window:Terminal' --fullscreen
sill-windows viewer drive --script input.json
sill-windows viewer list --seconds 3
sill-windows viewer list --dev-self
sill-windows viewer pair --host my-pc:7455 --code '4829 1355 7208'
sill-windows viewer test --host my-pc:7455 --frames 120 --fps 60 --source desktop --png last.png --json
sill-windows viewer test --host 'Work Mac' --source 'window:Terminal' --decoder sw --script input.json
```

Headless `viewer test` requires a previously paired host. `--host` resolves a full saved
fingerprint, an exact name (case insensitive), or a saved address. Ambiguous
names fail. `--decoder auto` prefers hardware and falls back to software;
`hw` requires working HEVC Main hardware, so a test cannot silently pass via
software. `sw` explicitly uses libavcodec software. Default viewport is
1280×720 points, scale 1, 60 fps; `--width`/`--height` change points, and `--fps`
accepts 60 or 120. `--source desktop` requests the desktop; `window:<substring>`
selects the first matching title in the received catalog, case insensitive.

The identity is independent of the host installation: `%LOCALAPPDATA%\SillWindows\viewer\`
on Windows, `~/Library/Application Support/SillViewer/` for portable macOS tests.
On first use, files are copied from `%APPDATA%\SillViewer` and then
`%LOCALAPPDATA%\SillViewer`, keeping existing destination files. A marker is
written last under a named mutex and file lock; migration resumes after interruption and never deletes the old
folders. Missing AppData environment variables are resolved through Windows known folders before marking migration complete. The viewer key and host list migrate together without re-pairing. Windows seals
`identity.dat` with per-user DPAPI; macOS test storage uses a mode-600 file.
`hosts.json` contains full canonical base64url SPKI fingerprints (`id`), names,
addresses with individual ports, remote port, `os`, `keyMode`, recognition key,
signed-info timestamp and last successful endpoint. Replacing either identity
or host data uses a flushed temporary file and atomic rename (MoveFileEx with
replace/write-through on Windows). Corrupt identity/store data is an error,
never silently replaced. The host-list Keys button and stream Keys menu store the host's `keyMode` as
`macShortcuts` (default) or `exact`. The title shows the current mode and host OS.

`list` merges saved routes with Bonjour recognition hints. Local interface and
loopback addresses identify this machine's host and hide its row unless
`--dev-self` or `SILL_VIEWER_DEV=1`. This filtering is only presentation; a manual
paired test route, including loopback, remains usable for development.
Unpaired discovery has no authenticated OS or ID: its `Mac` display value is
the protocol's missing-OS default, and its ID is printed as `unpaired`.

## Modules

| Module | Responsibility |
| --- | --- |
| `identity` | Persistent viewer P-256 certificate/key using sill-core; DPAPI storage and atomic replacement. |
| `hosts` | Saved pins, routes, per-host key policy, strict endpoint parsing and authenticated signed-info updates. |
| `discovery` | `_sill._tcp.local.` browse, TXT door/recognition parsing, saved/manual row merging and self hiding. |
| `pair` | Code normalization, pairing TLS, device proof, host proof/macID verification, then save. |
| `session` | Pinned endpoint race, startup, receive/write tasks, stats, liveness, source selection and headless script/timing runner. |
| `video` | Strict parameter/access-unit framing, decoder trait, RGBA snapshots and pure recovery clock. |
| `keymap` | Windows physical key/scancode interpretation and host-specific modifier policy. |
| `input` | Typed kind-8 events, chords, text, pointer, scroll and script schema. |
| `ffmpeg` | Windows-only generated FFmpeg 8.1 ABI plus handwritten macros and D3D11VA context. |
| `decode` | Windows-only device support check, HEVC hardware/software decoding, owning GPU frames and PNG readback. |
| `interaction` | Portable letterbox/1:1 coordinates, held keys, release chord and focus cleanup. |
| `gui` | Win32 host list, pairing/send-keys dialogs, menus, hook, GPU presentation, cursor and SendInput evidence driver. |
| root `viewer_cli` | Argument validation, GUI logging and view / viewer drive/list/pair/test entry points. |

## Protocol decisions and reference citations

All `AND/` paths below are relative to
`<sill-android checkout>/app/src/main/java/me/saffer/sill/android/`.
The byte-exact specification is [PROTOCOL.md](PROTOCOL.md); the shared corpus
is described by [fixtures/wire/README.md](../fixtures/wire/README.md).

| Decision | Source (file:line) |
| --- | --- |
| Persistent self-signed P-256 identity; identity belongs to the device, separate from host trust. Fingerprint is SHA-256 of the 91-byte SPKI; certificate CA/name/date are not trust. | `AND/crypto/Identity.kt:24`, `:33`, `:55`, `:148`; `AND/crypto/Pairing.kt:34`, `:43`; `docs/PROTOCOL.md:55`, `:64`; `crates/sill-core/src/identity.rs:50`. |
| TCP_NODELAY, keepalive and best-effort AF41 (0x88); 10s TCP+TLS deadline; TLS 1.3, no resumption, SNI `sill`, one strict ALPN. Session pin is checked during TLS before client authentication. | `AND/crypto/Identity.kt:82`, `:89`, `:99`, `:116`, `:131`, `:152`; `docs/PROTOCOL.md:35`, `:46`. |
| An unpinned TLS configuration is available ONLY for `sill-pair/1`. Code proofs bind both actual TLS fingerprints; no unpinned session API exists. | `AND/net/Pairer.kt:21`, `:37`, `:112`; `AND/crypto/Pairing.kt:113`; `docs/PROTOCOL.md:171`. |
| Normalize spaces, hyphens and NBSP, require 12 ASCII digits and Damm checksum. PBKDF2-HMAC-SHA256: 600,000 iterations with `sill-pair-v1 || hostFP`, 32 bytes. Device/mac HMAC labels include NUL and opposite fingerprint order. | `AND/crypto/Pairing.kt:92`, `:103`, `:118`, `:128`; `docs/PROTOCOL.md:134`, `:171`; reused `crates/sill-core/src/pairing.rs:46`. |
| Send one kind 19 with v=1/method=code/proof/name/model; await one kind 20 ≤4096 bytes within 15s. Never send Hello on pairing ALPN. Verify canonical constant-time host proof and macID, validate recognition key, save only after success; close pairing socket. | `AND/net/Pairer.kt:109`, `:115`, `:117`, `:120`, `:125`, `:129`, `:145`, `:155`; `docs/PROTOCOL.md:124`, `:206`, `:221`. |
| Default port 7455; accept hostname, host:port, bracketed IPv6 with optional port, bare IPv6. Trim outer whitespace and reject empty/URL/embedded whitespace/slash/zero/out-of-range port. | `AND/net/SavedMacs.kt:155`, `:160`; `docs/PROTOCOL.md:23`. |
| Browse service `_sill._tcp`; use SRV port and resolved IPv4 before IPv6. Missing p means legacy/plain, p=0 open, all other p values pairing required. Accept p/P, only lowercase r. Retain prior TXT when a re-resolution has none. | `AND/net/HomeDiscovery.kt:221`, `:230`, `:236`, `:242`, `:248`, `:255`; `docs/PROTOCOL.md:93`. |
| Match discovered rows to saved hosts using canonical 12-byte recognition tags and HMAC; discovery is a routing hint, never authentication. Save no loopback/link-local addresses from signed host info, including IPv4-mapped IPv6. Typed pair routes are preserved for developer self testing. | `AND/crypto/Pairing.kt:138`, `:144`; `AND/client/SillClient.kt:270`, `:793`, `:801`; `AND/net/SavedMacs.kt:129`; `docs/PROTOCOL.md:83`, `:116`. |
| Last-worked endpoint first; discoveries matching recognition come before remote fallback. Start TLS attempts 1s apart, immediately after failure, first completed authenticated handshake wins, 20s overall. Losing attempts are aborted and sockets dropped. | `AND/net/SavedMacs.kt:201`, `:215`; `AND/net/Pairer.kt:177`, `:190`, `:210`; `AND/client/SillClient.kt:339`, `:372`. |
| 14-byte big-endian header; epoch-second f64 timestamp, keyframe iff byte is 1. Host frame cap 32 MiB, all other kinds 4 MiB, client writes ≤1 MiB. Unknown kinds are consumed and ignored. | `AND/protocol/Wire.kt:67`, `:70`, `:81`, `:107`; `AND/client/SillClient.kt:586`, `:679`; `docs/PROTOCOL.md:317`. |
| Hello is the first session write: protocol=1, appVersion=crate version, build="1", device=computer name, platform="windows", keys="exact", textFocus=1. Omit unsupported audio/offConsoleView capabilities. | `AND/net/Session.kt:73`; `AND/client/SillClient.kt:384`; `AND/protocol/Payloads.kt:107`; `docs/PROTOCOL.md:299`, `:343`; `crates/sill-core/src/payloads.rs:60`. |
| Require the first catalog within 10s. On it send menu subscription {token:1}, then viewport, then the explicitly requested desktop/window source. Selection uses Swift enum shape, window IDs are u32. | `AND/client/SillClient.kt:398`, `:701`, `:723`, `:733`, `:939`; `AND/protocol/Payloads.kt:15`, `:70`, `:188`; `docs/PROTOCOL.md:343`, `:421`. |
| Viewport sides are points, scale is points per host point, localCursor=true, explicit 60/120 fps. Validate sides 1..16384 and scale 0.25..4. | `AND/protocol/Payloads.kt:77`, `:80`; `AND/protocol/Policies.kt:8`; `AND/client/SillClient.kt:960`, `:982`; `docs/PROTOCOL.md:606`. |
| Read kind 16 top-level os, missing means Mac; read kind 18 os ONLY after signature, signing-key pin and macID verification. Verify raw standard-base64 inner bytes using DER ECDSA, never reserialize before verification. Accept newer issuedAt only. | `AND/crypto/Pairing.kt:192`; `AND/protocol/Payloads.kt:470`, `:485`; `AND/client/SillClient.kt:793`, `:799`; `docs/PROTOCOL.md:253`, `:299`. |
| Kind 0 has NAL-length width/count then u16-BE/raw NAL pairs; retain identical sets without rebuild. Require VPS/SPS/PPS and complete framing. Kind 1 is length-prefixed, convert to Annex B before decode. Drop inter frames until first/recovery keyframe. | `AND/protocol/Blobs.kt:37`, `:48`, `:53`, `:71`; `AND/client/SillClient.kt:588`, `:597`; `docs/PROTOCOL.md:531`, `:550`, `:577`. |
| Kind 14 is four BE f32 values + PNG; validate using core CursorShape. Headless mode does not composite a cursor into video snapshots. | `AND/protocol/Blobs.kt:25`; `AND/client/SillClient.kt:606`; `docs/PROTOCOL.md:766`. |
| Ping every 250ms contains BE monotonic f64 seconds. Exact echo of incoming kind 10 as kind 11, including 16-byte payloads. Kind 13 is ignored. Silence deadline max(6s, 4×recent worst RTT), reset after every read, with payload reads ≤256 KiB. Dedicated reader avoids cancellation of partial messages. | `AND/net/Session.kt:77`, `:167`, `:176`, `:183`, `:194`; `AND/protocol/Wire.kt:98`, `:118`; `docs/PROTOCOL.md:378`. |
| Kind 12 every second: received fps, median/max age and RTT, computer name, -1 for no samples. Retain worst RTT for liveness; omit audio fields without audio. | `AND/net/Session.kt:132`, `:205`, `:222`; `AND/protocol/Payloads.kt:90`; `docs/PROTOCOL.md:849`. |
| Decoder interruptions trigger empty kind 44. Initial 2s spacing, retry doubles through 32s, answer wait max(4s,4×RTT), calm picture ≥10s resets spacing. Bounded receive queue discards video on overflow and requires a keyframe; decode/framing errors reset and recover. | `AND/client/KeyframeRecovery.kt:34`, `:37`, `:57`, `:77`, `:84`; `AND/client/SillClient.kt:838`, `:866`; `docs/PROTOCOL.md:597`. |
| Kind 22 ends the headless operation with host reason/message; no reconnect. | `AND/client/SillClient.kt:628`, `:666`, `:685`; `docs/PROTOCOL.md:389`. |
| Pointer coordinates are frame fractions, top-left origin, clamped 0..1, nonfinite→0. Left/right down/up are distinct events. Wheel uses plain dx/dy frame-fraction deltas, natural sign, with the last script pointer position and no scroll phase. | `AND/protocol/Payloads.kt:41`, `:45`; `AND/client/SillClient.kt:1032`, `:1041`; `docs/PROTOCOL.md:668`, `:690`. |
| Keys use HID page 7 and Shift=1<<17, Control=1<<18, Option=1<<19, Command=1<<20. Physical character scan positions win over layout-remapped VK, modifiers retain left/right identity. | `AND/client/Keys.kt:43`, `:85`, `:129`, `:136`; `AND/protocol/Payloads.kt:62`; `docs/PROTOCOL.md:710`; Windows VK/extended counterparts: `src/input_policy.rs:276`. |
| A chord sends modifier downs with accumulated bits, key down/up, then modifier ups in reverse order with cleared bits. Script text sends each US character via physical keymap; other Unicode scalars use one text event each; CRLF becomes one Return. | `AND/client/SillClient.kt:1077`; `AND/client/Keys.kt:27`, `:160`; `AND/protocol/Payloads.kt:50`; `docs/PROTOCOL.md:698`. |

Without keyboard capture, Ctrl+K, Ctrl+W and Alt+F4 act on the viewer; Ctrl+N opens Add a device in Connect.
The viewer always connects over TLS on every port, with no plain-TCP fallback.

## Key policy and shared vectors

The Hello always opts into the Windows host's literal GUI-key handling.
The viewer then chooses its outgoing map from authenticated host OS and the
saved per-host setting. This Windows-specific ergonomic policy extends Android.
The wire meanings are unchanged (`docs/PROTOCOL.md:299`, `:710`;
`src/input_policy.rs:258`, `:276`; `AND/client/Keys.kt:35`).

| Host | Mode | Physical Ctrl | Physical Win | Alt | Shift |
| --- | --- | --- | --- | --- | --- |
| Mac or missing | Mac shortcuts (default) | Command E3/E7 + bit 20 | Control E0/E4 + bit 18 | Option E2/E6 + bit 19 | E1/E5 + bit 17 |
| Mac | Exact | Control E0/E4 + bit 18 | Command E3/E7 + bit 20 | Option E2/E6 + bit 19 | E1/E5 + bit 17 |
| Windows | Either | Control E0/E4 + bit 18 | Command E3/E7 + bit 20 | Option E2/E6 + bit 19 | E1/E5 + bit 17 |

[windows-viewer.json](../fixtures/keymap/windows-viewer.json) holds 234 vectors.
Each row has `name`, numeric Windows `vk`, `scan` (Set-1 make code without E0),
`extended` (E0), `down`, `held` physical `{ctrl,shift,alt,win}` state **after**
this transition, `host_os` (`mac`/`windows`), `mode` (`macShortcuts`/`exact`) and
`expected` (the complete kind-8 JSON payload). Tests load this exact shared
file. It covers every modifier table row, releases, left/right, generic VKs,
Ctrl+C, letters/digits, F1–F24, navigation, Delete/Backspace, numpad/NumLock-off,
punctuation and layout-remapped scancodes. Navigation VKs without E0 represent
the keypad when NumLock is off; E0 Enter is keypad Enter (HID 58).

## Input scripts

A UTF-8 JSON array, one action per object; unknown fields and ambiguous objects
are rejected. Decode N frames, save `--png`, then execute these steps in order;
receiving/decoding/stats continue during waits and between steps. A script PNG
uses the latest decoded frame at that step. All input is drained to TLS before
successful exit. Waits are milliseconds; moves/clicks are frame fractions;
scroll deltas are passed through unchanged in protocol units. `scroll` accepts
only `dx` and `dy`; it rejects `x`/`y`. Move first to choose the target:
`[{"move":[0.5,0.5]},{"scroll":{"dy":-0.2}}]`. Positive `dy` moves content down
(toward the top of the document); positive `dx` moves content right (toward its left edge).

```json
[
  {"wait_ms": 250},
  {"move": [0.5, 0.5]},
  {"click": [0.5, 0.5], "button": "left"},
  {"scroll": {"dy": -0.02, "dx": 0}},
  {"keys": "ctrl+c"},
  {"text": "Hello, world!\n"},
  {"png": "after-input.png"},
  {"cad": true}
]
```

`button` defaults to left; right is supported. Chords use `ctrl`, `shift`,
`alt`, `win` (also control/option/meta/cmd/command aliases), one final letter,
digit, F1–F24, enter/tab/space/escape/backspace/delete, arrows, home/end/pgup/pgdn.
Modifier names describe **physical Windows** keys and therefore go through the
per-host policy. Text's physical key mapping assumes a US host layout; Unicode
outside that mapping uses kind-8 text instead of guessing a keyboard position.

### Ctrl+Alt+Del on the Windows host

`cad` deliberately bypasses Mac shortcuts and sends literal usages E0 and E2
down, Delete 4C down/up with Control|Option = 786432, then E2/E0 up with
progressively cleared bits. The host recognizes this chord from paired clients
before either ordinary or secure input translation and consumes Delete down/up.
It requests `SendSAS(FALSE)` through its verified LocalSystem service lease;
Command is never Control for this purpose, including in Alias mode. A failed
request is logged without injecting Delete. Installation must enable the Windows
software-SAS policy; see [CAD.md](CAD.md) for exact requirements and live checks.

## Decoder and frame ownership

HEVC Main 8-bit 4:2:0 without B frames follows `docs/PROTOCOL.md:577` and
`AND/protocol/Blobs.kt:37`. The viewer creates a D3D11 device with video/BGRA
support and multithread protection, enumerates decoder profiles with
GetVideoDecoderProfile and checks HEVC Main + NV12 with CheckVideoDecoderFormat.
It allocates AV_HWDEVICE_TYPE_D3D11VA, transfers one AddRef of **its own device**
into AVD3D11VADeviceContext, and calls av_hwdevice_ctx_init. FFmpeg fills the
other interfaces and recursive lock. get_format accepts AV_PIX_FMT_D3D11 only.

`HevcDecoder::with_device` lets the later renderer provide this same device.
`latest_frame()` returns an owning AVFrame clone; `texture()` gives the D3D11
texture and array slice. Keep the owning frame alive while rendering: retaining
only a COM texture reference does not reserve its pool slice. Normal decode
never downloads pixels. Only `rgba()` uses av_hwframe_transfer_data's staging
readback and swscale NV12/YUV420P→RGBA, preserving frame color range/matrix.
Hardware absence or initialization/decode failure in auto mode falls back to
software; forced hw reports failure. Both use LOW_DELAY, one decoding thread,
slice thread type and fully drain receive_frame after every submitted packet.
Packets use FFmpeg's padded allocation; PTS are strictly increasing microseconds
(`docs/PROTOCOL.md:567`, `AND/client/SillClient.kt:588`).

The handwritten D3D11VA layout and AVERROR/EAGAIN/EOF definitions were checked
against `~/.cache/sill-ffmpeg/ffmpeg-8.1/include/libavutil/hwcontext_d3d11va.h:54`
and `error.h:41`; the context's size is tested on Windows. FFmpeg API reference:
[hardware contexts](https://ffmpeg.org/doxygen/8.0/hwcontext_8c.html).

## Verification and intentional differences

Run `cargo test --workspace`, `cargo clippy -p sill-viewer --all-targets -- -D warnings`,
`cargo fmt --all -- --check`, then `scripts/remote-check.sh`. The remote check script now
builds the workspace, including the viewer binary. Its recorded 22 session-0
host failures remain the baseline; only new failures count.

A fake host is used because the host's production coordinator depends on
interactive capture, source focus, lock state, audio and service paths. Those
host tests already fail in the SSH session (see
`scripts/remote-baseline-failures.txt`). `tests/headless.rs` instead uses core
host-side TLS and a persisted trusted device, real signed host info, scripted
catalog/ping/video, and checks the input received before EOF. macOS runs it
with a fake decoder; Windows additionally runs it with **real** forced hardware
and forced software HEVC decoding, snapshot readback and PNG decoding. A script
wait crosses the stats interval and asserts >60 frames decode while it runs.
Code pairing separately tests the device exchange against core PairingWindow
on loopback and verifies both TLS fingerprints, host proof and persisted trust.

Differences from Android are deliberate:

- No reconnect/background lifecycle, audio, clipboard, gesture, host app-menu
  interaction, thumbnails or open-door/QR/ask pairing. Unsupported
  capabilities are not advertised; unknown messages remain safe to ignore
  (`AND/client/SillClient.kt:679`, `AND/protocol/Payloads.kt:107`).
- Startup picks an explicit source after the first catalog rather than adopting
  an already-active source or automatically falling back from a closed window
  (`AND/client/SillClient.kt:740`). The GUI Source menu can change it afterward.
- User-requested fps is explicit, without Android battery/away caps
  (`AND/client/SillClient.kt:973`, `:982`). GUI viewport changes debounce 150 ms;
  headless viewport behavior is unchanged.
- Saved routing keeps the host's signed-address order plus typed fallbacks and
  lastWorked; it does not persist Android's address kind/via metadata or rerank
  it by VPN/LAN/internet (`AND/net/SavedMacs.kt:201`).
- Manual endpoint parsing rejects malformed bracket suffixes and whitespace in
  all forms, rather than accepting accidental permissive branches in
  `AND/net/SavedMacs.kt:163`, `:172`. Signed info always filters loopback, while
  manually paired loopback remains available for the required self tests.
- Parameter parsing rejects invalid prefix widths, missing VPS/SPS/PPS and
  trailing bytes (`AND/protocol/Blobs.kt:53`); this prevents malformed FFmpeg
  input and the reference's zero-width-prefix loop.
- Script moves remain ordered and are not coalesced on Android's 8ms timer
  (`AND/net/Session.kt:95`). Script text uses US keymap events per the task,
  with per-scalar Unicode fallback, instead of Android's IME batching
  (`AND/client/SillClient.kt:1051`).
- TCP has no frame sequence field. In addition to actual queue loss/decoder
  errors, a >1s and <30s forward timestamp gap before an inter frame requests a
  keyframe. A static source can produce the same gap, so this is a recovery
  hint, not a claim of network loss (`docs/PROTOCOL.md:567`). Video without a
  decoded picture for 30s fails before the script starts instead of waiting forever for the CLI.
- Goodbye immediately fails the headless operation rather than waiting for EOF
  to apply a reconnect policy (`AND/client/SillClient.kt:628`, `:685`).

Metrics are connect+TLS milliseconds, Hello→first received frame, first received
keyframe, per-access-unit decode-call p50/p95/max (including all output draining),
wire frames received, output frames decoded, received minus decoded as dropped,
and achieved output fps across the decode/script period. Adapter and actual
decoder are reported. `--json` emits one metrics object on successful completion;
errors go to stderr with a nonzero exit status.

### Recorded gates (2026-12-09)

- macOS: `cargo test --workspace`: **204 passed**, including 31 core/corpus,
  22 viewer (21 unit + 1 TLS/script integration) and 151 existing host tests.
- `cargo clippy -p sill-viewer --all-targets -- -D warnings`, formatting and
  `git diff --check`: clean.
- Windows test PC: workspace release build passed. **185 tests passed**, including all
  31 core/corpus and 25 viewer tests (22 unit + 3 integrations), plus 129 host
  tests. The 22 failed host tests exactly match the SSH baseline; gate exit 0,
  no new failures. Forced software and D3D11VA tests both passed.
- Adapter: **NVIDIA GeForce RTX 3070 Laptop GPU**. Representative `--nocapture`
  integration run: D3D11VA 83/83 frames, decode p50 0.271 ms / p95 0.496 ms;
  software 83/83 frames, p50 1.535 ms / p95 2.306 ms. Both saved/read PNGs while
  processing scripted input and sustained approximately 60 fps. These are
  synthetic-clip decode-call measurements, not capture-to-display latency.
- These were the core-only gates before the GUI work below. All four required
  DLLs were present beside the executable. No pairing attempt or input was sent
  to the user's running host.

## Interactive app

The tray's **Connect to a Device…** entry (above **Pair new device…**) launches
`<same executable> view` without a console in the signed-in user's unelevated
session, with null standard handles and handle inheritance disabled. An elevated host refuses to launch a viewer and asks the user to start Sill normally. Direct elevated viewer launches are refused too. The host's Devices / paired-device list still means devices allowed to
control this PC. Viewer crashes are confined to the child process.

`viewer test` and `viewer drive` refuse an elevated (administrator) token because they decode remote video with FFmpeg; `viewer list` and `viewer pair` do not decode and run elevated.

**Connect** merges saved hosts with persistent Bonjour discovery. It starts at
640×460, has a 520×380 minimum, and remembers its frame in a new
`connect-frame-v1.json`. The plain native list shows Nearby / Saved / Remote
states and each host's key mode; select and Connect, double-click, or Return.
**Forget** removes only that saved host. **Shortcuts / Exact** changes its saved
key mode. **Add by Address…** / Ctrl+N opens **Add a device**, with Address and an
optional Pairing code. Empty code resolves the live Bonjour snapshot first. An unknown route may perform TLS only to learn the peer SPKI; it proceeds only if that key already belongs to a saved host, retaining that record's metadata and appending the new route. Unknown keys require a pairing code before Hello, streaming or input. Twelve digits pair; a `sill:` link
uses its pinned `qr` proof and saves all keepable link endpoints. Pairing-required responses keep the sheet open, focus
the code, and display the first-time pairing message. The entire attempt has a
20-second timeout. Success transfers the same connected socket and startup
messages to the new stream window; it never redials after closing the sheet.

Each connection opens an independent stream window in the viewer child. Closing
Connect leaves existing streams alive. A second tray click or `view` focuses the
existing Connect using a per-session named mutex and window class lookup. A
`view --host ...` request forwards its options to that process and opens another
stream; requests wait while an address dialog is open.
Self hiding reads only the public `%LOCALAPPDATA%\SillWindows\host-id.txt` written by the host. The refresh worker reads it off the UI thread. Saved SPKI identities and discovered `sill-<macID>.local.` hostnames are compared against it; discovered TXT never supplies a saved row ID. Local-address fallback requires all routes to be local on port 7455, preserving port forwards and multi-address remote hosts. The client still authenticates with its
separate viewer P-256 identity. `--dev-self` / `SILL_VIEWER_DEV=1` exposes self.

Stream windows use the host name, default to 1100×720 (minimum 700×420), and
remember a separate frame per host. Connecting has Cancel; Connection ended has
the actual reason, Reconnect, and Close. Reconnect preserves the saved pin and
typed route. Native toolbar buttons provide Source, Shortcuts / Exact, Capture
keyboard (Ctrl+Alt releases), Full screen, RTT, and Disconnect. The toolbar hides
after two seconds away from the top and remains visible when Windows disables
client-area animations. The Source menu also retains CAD, named chords, fit/1:1
and stats; the scripted driver dispatches the same CAD command.

M1 intentionally uses native list, fields, labelled buttons and menus. The later
design task still owns the adaptive icon tiles, palette, typography, rounded
cards, translucent floating capsule, RTT chip styling, tooltip polish and transitions.

D3D11 decode and rendering share a multithread-protected device. The renderer uses
two flip-discard BGRA buffers, a frame-latency waitable object with maximum latency
one, and present tearing when the DXGI factory reports support. It polls the
waitable object without blocking and drops a presentation when busy; it keeps no
extra decoded-frame queue. ID3D11VideoProcessor converts the owning hardware NV12
slice, or software output uploaded as NV12, directly to the backbuffer. Fit keeps
aspect with black bars; 1:1 clips the original-sized centered image. Backbuffer
views are scoped to each blit so resize can release them before ResizeBuffers.
Resize and repaint can redraw the latest owning frame even for a static source.
Viewport sides use DPI-adjusted points, text scale is 1.0 (DPI is applied once), and
localCursor is always true. The Windows host already calls
`SetIsCursorCaptureEnabled(false)` in `src/capture.rs`; no host change was needed.

Click the picture to capture. A dedicated hook thread posts physical keys to the
UI, which applies the existing host-specific map and enqueues session input. The
hook swallows system shortcuts, including injected input, only while this window
is foreground and capture is active. Ctrl+left Alt together with no other held key
releases capture; Right Alt/AltGr is excluded and its synthetic Control is ignored.
Focus loss, menus and disconnect release every held key/button and clear IME state.
One hook pump remains alive until the window closes, so capture transitions never join threads.
Key-ups follow their key-down's local suppression decision, including modifiers held before capture. Click to recapture. The title reports capture state. Dragging
uses SetCapture; normal pointer input ignores black bars, and a release outside
the picture still sends the matching up with clamped coordinates. Wheel input is
plain frame-fraction delta: one 120-unit wheel notch is 0.05 (vertical sign preserved
from Windows, horizontal sign inverted). This matches `docs/PROTOCOL.md` §7.1 and
the Mac injector/iOS client natural sign: content follows positive deltas down/right;
iOS sends pan-translation deltas divided by the picture dimensions. Windows horizontal
wheel positive means viewport right, hence its sign is inverted at this boundary.

The core supports kind-8 text. Ordinary WM_CHAR is ignored to avoid doubling
physical keystrokes; IME result characters (WM_IME_CHAR) and Unicode SendInput
packets are sent as text, with surrogate pairs combined. Physical keys are
suppressed while an IME composition is active. IME behavior still needs an
interactive desktop check on the target keyboard/IME configuration.

The IME's composition and candidate windows follow a stand-in caret. No host
reports its text caret (kind 64 carries only `editable`/`secure`), so the anchor
is the last left press sent to the host, else the pointer, kept in frame
fractions so a resize, fit/1:1 switch or DPI change moves it with the picture.
On WM_IME_STARTCOMPOSITION, IMN_OPENCANDIDATE, and a resize, frame-size or fit/1:1
change during a composition,
`interaction::ime_anchor` maps it through the letterbox into client pixels
(clamped to the visible picture) and the viewer calls ImmSetCompositionWindow
(CFS_POINT) and ImmSetCandidateWindow (CFS_EXCLUDE, a 20-DIP line) on all four
candidate forms (logged at debug). The anchor is cleared on every new connection
and source switch. Typing moves the
remote caret away from the press point; until a host reports its caret, the box
stays at the press point. Reporting the caret would be an additive kind-64 field
sent only to a peer that asks for it in Hello.

Cursor PNG decoding is bounded, creates premultiplied BGRA color cursors with
CreateIconIndirect, caches decoded pixels, debounces resize work, and scales cursor
points and hotspot by viewer DPI (independent of encoded Retina pixel density). It selects
replacement cursors immediately over the picture, then drops the old handle, and selects the host cursor only over the picture. Outside it the arrow remains.

**Protocol limits:** this checkout only defines and translates move, left and
right pointer events. Middle, X1 and X2 cannot be sent without extending the core
and both hosts; the GUI therefore does not invent wire events for those buttons.
Ctrl+Alt+Del sends the core's literal chord, with the host secure-attention requirements
explained above. The viewer's wire encoding is unchanged. Core additions
are optional interactive commands/observations, DPI scale configuration, persistent
discovery snapshots, saved-host removal, and a default no-op decoder repaint hook;
existing headless defaults and wire encoding remain the same. Interactive sessions
allow a static picture to remain idle beyond the headless 30-second picture deadline.

Logging appends to `%LOCALAPPDATA%\SillWindows\viewer\viewer.log`; default level is info,
with `SILL_VIEWER_LOG=debug` for diagnostics. Win32 callbacks contain errors and
panics. GPU/session work runs off the UI thread. Device removal/reset recreates the
D3D11 device, swapchain, video processor and decoder, then requests a keyframe.
Other render failures end the session immediately. Corrupt video requests recovery
without switching permanently to software. Static sources may emit no frames;
timestamp gaps alone never reset decoding or increase recovery backoff.

## Evidence from SSH

These helpers are **opt-in**; build/check never launches them:

```powershell
.\scripts\viewer-gui-task.ps1 -Args '--host "Work Mac" --source desktop --stats-file C:\Temp\viewer.jsonl'
.\scripts\viewer-input-task.ps1 -Script C:\Temp\input.json
# Inline JSON is accepted as well:
.\scripts\viewer-input-task.ps1 -Script '[{"wait_ms":1000},{"keys":"ctrl+c"}]'
```

The scripts create/update only `SillViewerGui` and `SillViewerInput`, respectively,
for the current user with `/it /sc once /sd 01/01/2000 /st 00:00`, then explicitly run them.
The entire scheduled start date is in the past. They print task/action details;
they do not touch SillWindowsDev or the installed host. That user must be logged on.
Run the helpers as that user (also when connected over SSH); `/it` uses the
current account without alternate-account password prompts. Both default to the release executable in the separate viewer checkout and accept
`-Exe` to override it.

`drive --script <JSON file> [--title <window-title prefix>]` finds a visible viewer,
focuses it, clicks the center to capture, then executes the same Step array as
headless mode. Pointer moves/buttons/wheels and key chords use SendInput; Unicode
uses Unicode packets. Coordinates are client-area fractions (use center points
when letterboxing matters). `cad` dispatches the viewer's Ctrl+Alt+Del command (also available under Source),
since Windows reserves the physical system chord. `png` captures the
visible client rectangle from the desktop, so keep the viewer unobscured; it is a
screen-evidence PNG rather than the headless decoder snapshot. Driver progress is
printed, and errors are also logged by the executable.

`view --stats-file` flushes one JSON line per session second with `fps_presented`,
`decode_ms_p50`, `decode_ms_p95`, `decoder`, `capture`, `key_map`, `host_os` and
`last_key_event` (the complete most recently enqueued kind-8 key payload).
Decode timings exclude upload, video processing and presentation. Stats remain
available over SSH even though the GUI runs in the interactive session.

### GUI gates (2026-12-09)

- macOS workspace: **209 passed**, including 27 viewer tests (25 unit, 2 TLS
  integrations), 31 core/corpus and 151 existing host tests.
- `cargo clippy -p sill-viewer --all-targets -- -D warnings`, `cargo fmt --all` and
  `git diff --check` passed.
- Windows `scripts/remote-check.sh`: release build passed; **194 passed**, including
  34 viewer tests (30 unit, 4 integrations), 31 core/corpus and 129 host tests.
  The 22 failed host tests exactly match the session-0 baseline; no new failures.
- Added portable cases cover letterbox/1:1 mapping, Ctrl+Alt release, focus cleanup,
  both modifier sides, repeat and policy changes. A real pinned TLS integration
  exercises interactive viewport/source changes, saved key mode, cursor delivery,
  per-second stats and FIFO disconnect. Windows additionally checks native scaled
  cursor resources and software NV12 conversion, alongside existing real HW/SW HEVC.
  Both decoder paths also run the exact app video-processor code into offscreen
  BGRA textures, comparing color against RGBA readback and checking fit bars and
  1:1 cropping. The Windows test PC advertises reference frames for optimal temporal processing;
  the progressive conversion intentionally supplies no history/future surfaces.
- No GUI scheduled tasks were created or launched, and neither SillWindowsDev nor
  the installed host was changed. Swapchain visuals/color/latency, actual keyboard
  interception, multi-monitor DPI, IME, cursor appearance, menu/drag interaction and
  the task/SendInput helpers still require an interactive screen check.


## B4 regression scenarios

Ready-to-run driver JSON and expected TextEdit readbacks are in
[`evidence/viewer/b4`](../evidence/viewer/b4/README.md). Use paired host
`"MacBook Pro"` and **only** `--source window:Untitled`; these scenarios are for
an unsaved TextEdit window. Driver pointer targets check the actual hit window,
including every click while already captured. If a system/security overlay covers
the viewer, dismiss it manually before retrying; foreground status alone does not
prove a click will reach the stream. Text steps are redacted from driver output.

Exact keys sends left Control as HID `0xE0` with `modifiers:262144` (`1<<18`),
and A as HID `0x04` with that same flag, then releases A and Control. The Hello
advertises `keys:"exact"`. If TextEdit receives these payloads but does not execute
Control+A as beginning-of-line, that behavior belongs to the Mac host/input path.

## M1 verification (2026-12-10)

The Mac workspace gate passes 236 tests: 31 core/corpus, 41 viewer (38 unit,
3 TLS integrations), 162 host, 1 unified CLI parsing and 1 diagnostic integration.
The interactive TLS integration exercises a prepared connection, replaying the
startup messages and rejecting a second Hello on that same socket. Another TLS
integration verifies the first-time pairing message without saving a host.
A Windows-only passive smoke test copies just sill-windows.exe into an empty
directory and runs `--selftest-protocol` with a system-only PATH to prove that
host startup does not load FFmpeg.

macOS formatting and workspace clippy pass, as does Windows-target viewer
clippy/type checking. The latter skips the native ring build on the Mac and is
not a native Windows link/runtime gate. The exact tray launcher also passed a
Windows-target type check. `scripts/remote-check.sh both` could not reach the Windows test PC:
SSH reported **No route to host** at its SSH address, before syncing anything.
No installer, GUI task, driver or input script was run on the PC. Rerun the gate
when the usual SSH/Tailscale route is available; only failures outside the
script's session-0 baseline count.

Manual PC verification after a successful native gate:

1. In a normal PowerShell, enter `%USERPROFILE%\Code\sill-windows-viewer`.
   Quit the current host through its tray menu before starting
   `.\target\release\sill-windows.exe run` (both use TCP 7455).
2. Click **Connect to a Device…** twice. Check that one **Connect** window opens
   and is focused the second time. Check that **Pair new device…** and the
   host's incoming-device entries are unchanged.
3. Check the previously paired hosts, names, Nearby / Saved states, **Forget**,
   and per-host **Shortcuts / Exact**. Confirm the new viewer directory has the
   copied identity/hosts and the legacy folders still exist. This PC is hidden;
   `.\target\release\sill-windows.exe view --dev-self` exposes it, including
   when an existing Connect window receives that request.
4. Use **Add by Address…** / Ctrl+N: try an empty address, an invalid code, a
   saved address with an empty code, a valid 12-digit code and a `sill:` link.
   Check grouping, Return, Escape, disabled Connect while busy, timeout copy,
   and that a pairing-required host keeps the dialog open with code focus.
5. Open two streams, including one via
   `.\target\release\sill-windows.exe view --host "MacBook Pro" --source window:Untitled`.
   Check separate stream windows, source menu, key mode, keyboard capture and
   Ctrl+left Alt release, full-screen toggle, RTT, disconnect and Reconnect.
   Close Connect and verify the streams remain. End the **view child process**
   in Task Manager and verify the host process and incoming connection survive.
6. Run
   `.\target\release\sill-windows.exe viewer test --host "MacBook Pro" --frames 120 --json`
   and the opt-in `viewer-gui-task.ps1` / `viewer-input-task.ps1` helpers or B4 `run.ps1`.
   Use an unsaved TextEdit window for B4, as described above.
7. After closing all Connect/stream windows, follow [INSTALL.md](INSTALL.md)
   from elevated PowerShell. Check all four DLLs and three FFmpeg text files
   beside the installed executable, installed tray launching, repair and
   uninstall removal. For the missing-runtime negative check, copy only the
   executable to a temporary folder: `--selftest-protocol` must succeed and
   elevated `install` must fail at ValidateViewerRuntime before stopping the
   installed host/service. No installation was performed by this task.

## M1 review verification (2026-12-10)

All fourteen review findings were confirmed and corrected. Mac `cargo test --workspace`
passes **251 tests** (31 core/corpus, 54 viewer, 163 host, 2 CLI, 1 diagnostic),
including fifteen added tests. Formatting and strict workspace clippy pass.
Windows-target viewer clippy (all targets) and an all-targets root type check pass.
The root check uses actual source with native build scripts disabled and cached
FDK bindings; ring native compilation is bypassed, as in M1. These checks do not
prove a native Windows executable, DPAPI, Win32 rendering or installer behavior.
An optional root Windows all-targets clippy run also found the existing
`items_after_test_module` lint at `src/input.rs:420`; that file was not changed.

The remote check was **skipped at the user's instruction** because the PC is offline;
no Windows PC was contacted. Native-only coverage includes a new missing-runtime
smoke test with an untrusted working directory. It is type-checked but unexecuted.
