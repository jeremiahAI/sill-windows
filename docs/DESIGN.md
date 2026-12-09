# Sill for Windows: core design and staged implementation

A Windows host for Sill that the unmodified Sill Android client pairs with and streams one window at a
time from. It speaks the wire protocol specified in [PROTOCOL.md](PROTOCOL.md), which cites the Swift
host (`Saffsanity/sill`, `Sources/StreamProtocol`, `Sources/SillHost`) and the Android client
the tablet runs (`aminehmida/sill-android`, `client/SillClient.kt`, `net/Session.kt`, `protocol/*.kt`).

The protocol and replacement tables describe the original stage 1 scope. See the
[README](../README.md) and stage documents for current implementation and validation status.

## License

Sill is Apache 2.0, Copyright 2026 Noah Saffer. A port may reimplement the protocol and reuse code. Any
file copied or translated from Sill keeps the Apache header and says it was changed. This repo is Apache
2.0 too, with a NOTICE crediting Sill.

## Language: Rust

| | Rust + `windows-rs` (chosen) | C# / .NET 10 |
|---|---|---|
| Capture (Windows.Graphics.Capture) | `windows` crate WinRT projection | built-in projection |
| HEVC encode | Media Foundation via `windows` crate | Vortice.MediaFoundation |
| TLS 1.3, mTLS, ALPN, no resumption | `rustls` with custom verifiers: exact control | SslStream / SChannel quirks |
| Windows toolchain | rustup + VS Build Tools | .NET SDK |
| Output | one native `.exe`, no runtime | needs .NET runtime |

Rust gives exact control over the TLS details the client checks (TLS 1.3 only, ALPN `sill/1` and
`sill-pair/1`, P-256 client certificates pinned by SPKI hash, no tickets), and a single binary.
Windows APIs can be type-checked on macOS with `python3 scripts/check-windows.py`;
a linked build and runtime validation require Windows.

Crates: `windows` (Win32 + WinRT), `rustls` (ring provider), `rcgen` (self-signed P-256 cert), `p256`,
`sha2`, `hmac`, `pbkdf2`, `tokio`, `serde`/`serde_json`, `image` (JPEG thumbnails), `tracing`.

## The protocol a host must speak (summary; byte detail in PROTOCOL.md)

**Transport.** TCP 7455, TLS 1.3 only, ALPN `sill/1` (session) or `sill-pair/1` (pairing), SNI is always
`sill` and ignored. Both sides use self-signed P-256 certs; identity is `SHA-256(SPKI DER)` of the P-256
key (32 bytes). The host requests a client cert; on `sill/1` it accepts only device fingerprints on its
paired list; on `sill-pair/1` any P-256 cert. TLS resumption off. `macID` = Crockford Base32 of the
first 10 bytes of the host fingerprint (16 chars).

**Framing.** Every message: 14-byte big-endian header `kind u8 | timestamp f64 (Unix seconds) | isKeyframe u8 | length u32`, then the payload. Device to host capped at 1 MiB; JSON payloads are
Swift Codable shapes (enum cases as `{"case":{"_0":…}}`).

**Pairing (`sill-pair/1`, one request, one answer).** The host shows a 12-digit Damm-checked code (and
optionally a `sill://pair?...&a=<tailscale ip>` link). The device sends kind 19 `PairRequest`
`{v:1, method:"code"|"qr", proof, name, model}`; the proof is an HMAC over both fingerprints keyed by
`PBKDF2-HMAC-SHA256(code, "sill-pair-v1"‖fp_host, 600000)` (link: keyed by its secret). The host checks
it in constant time, saves the device fingerprint, answers kind 20 `{ok:true, proof, macID, name,
recognitionKey}` and closes. 5 tries, 5-minute window.

**Session (`sill/1`).**

| Kind | Dir | v1 | What |
|---|---|---|---|
| 23 HELLO | D→H | read, ignore | first message: app version, device name |
| 2 WINDOW_LIST | H→D | **must, within 10 s** | `{macName, windows:[{id,title,appName,bundleID,width,height}], active, protocol:1, hostVersion}` |
| 3 THUMBNAIL | H→D | yes | `u32 BE window id` + JPEG |
| 4 APP_ICON | H→D | yes (cheap) | per `bundleID` (we use the exe path) PNG |
| 6 SELECT_SOURCE | D→H | yes | `{"window":{"_0":id}}`, `{"desktop":{}}`, `{"none":{}}` |
| 0 PARAMETER_SETS | H→D | yes | `nalLen=4, count=3`, then `u16 BE len + raw NAL` for VPS, SPS, PPS; before every keyframe |
| 1 FRAME | H→D | yes | one access unit, 4-byte BE length-prefixed NALs (not Annex B); `isKeyframe=1` on IDR |
| 44 KEYFRAME_REQUEST | D→H | yes | force IDR; re-encode the last frame if the window is static |
| 9 VIEWPORT | D→H | yes | `{width, height (dp), scale?, fps, localCursor}`; drives the window resize |
| 8 INPUT | D→H | yes | pointer move/left/right down/up, scroll, scrollGesture, text, key (USB HID + modifier bits); positions are fractions of the frame |
| 10/11 PING/PONG | both | **must** | echo the payload bytes (8 or 16) at once; the client drops a session silent for 6 s |
| 16 HOST_SETTINGS | H→D | minimal | fixed settings, so the client knows it is at home (fps up to 120) |
| 13 TICK | H→D | yes | empty, every 30 ms while streaming; keeps the phone's Wi-Fi awake |
| 12 CLIENT_STATS | D→H | log | |
| 22 GOODBYE | H→D | yes | on revoke/shutdown |
| 14, 18, 24-28, 32, 43, 47, 64 | | no | cursor shape, signed host info, menus, gestures, clipboard, audio, displays, text focus: left out; the client hides each feature when the host never advertises it |

Startup order on a session: TLS → device sends HELLO → host sends WINDOW_LIST, HOST_SETTINGS (and
icons) → device sends VIEWPORT and, while `active` is none, SELECT_SOURCE desktop → host starts the
stream with PARAMETER_SETS + a keyframe.

## Mac host parts and their Windows replacements

| Mac host (Sources/SillHost) | Windows v1 | Later / left out |
|---|---|---|
| ScreenCaptureKit window capture (`WindowCapture`, `CaptureScale`) | Windows.Graphics.Capture on the window's HWND (`GraphicsCaptureItem` via `IGraphicsCaptureItemInterop::CreateForWindow`), D3D11 frame pool, cursor and yellow border off (`IsCursorCaptureEnabled=false`, `IsBorderRequired=false`) | |
| Desktop stream (`desktop` source) | WGC on the primary monitor (`CreateForMonitor`) | multi-monitor stepping (kind 47) |
| VideoToolbox HEVC (`HEVCEncoder`, `EncoderProbe`) | Media Foundation HEVC encoder MFT, hardware (NVIDIA NVENC on the RTX 3070 test GPU; other hardware requires a compatible MFT), D3D11 surfaces through `IMFDXGIDeviceManager`, BGRA→NV12 via the D3D11 video processor, low-latency, no B-frames, CBR | direct NVENC SDK, software fallback |
| Window list (`WindowCatalog`, `CatalogWindows`, Accessibility) | `EnumWindows` filtered to visible, top-level, non-tool, non-cloaked (`DwmGetWindowAttribute DWMWA_CLOAKED`), titled windows; process name and exe path from the PID; size from `DWMWA_EXTENDED_FRAME_BOUNDS`. Window id = HWND value | |
| Thumbnails | one WGC frame per window, scaled, JPEG, refreshed every 2 s while the switcher is used | `PrintWindow` for minimized windows |
| App icons (`InstalledApps`) | `SHGetFileInfo`/`ExtractIconEx` of the exe → PNG | app list and launch (kinds 5, 7) |
| Window resize (`WindowSizer`, `Viewport`) | `SetWindowPos` so the window's client area is `viewport / scale` DIPs at its monitor's DPI (`GetDpiForWindow`); restore the original rect on source change or disconnect. Process is Per-Monitor-V2 DPI aware | snapping, maximized windows |
| Input (`InputInjector`, `KeyStrokes`, `TypedText`, CGEvent) | `SetForegroundWindow` on the streamed window, then `SendInput`: absolute mouse in virtual-desktop coordinates, wheel/hwheel (accumulate fractions of 120), Unicode text with `KEYEVENTF_UNICODE`, HID usage → VK/scan code table, Cmd mapped to Ctrl | touch injection, gestures |
| Identity in Keychain (`HostIdentity`, `KeychainIdentityStore`) | P-256 key + cert + recognition key + paired devices in `%LOCALAPPDATA%\SillWindows\`, secrets sealed with DPAPI (`CryptProtectData`, current user) | cert store |
| Remote door, pairing window (`RemoteServer`, `Door`, `PairingWindow`) | one tokio listener on 7455; pairing code printed in the console and shown in a small message window, opened by `sill-windows pair` | tray UI |
| Bonjour home door (`StreamServer`) | left out: pair by typing a Tailscale address (example: `100.101.102.103`) | mDNS `_sill._tcp` with `p=1`, `r=` tag |
| Menu bar app | console app started in the logged-in session | tray app (`Shell_NotifyIcon`) |
| Firewall (`FirewallCheck`, `FirewallRule`) | one inbound rule for TCP 7455, made once by hand | installer |
| Audio (`AudioCapture`, `AudioEncoder`) | left out | WASAPI per-process loopback (Windows build 20348+), AAC-ELD |
| Clipboard (`HostClipboard`) | left out | |
| Mac menus (`MenuMirror`, `MenuReader`) | left out of stage 1 | window menus via `GetMenu` and UI Automation (stage 2) |
| Cursor shape (`CursorShapeWatcher`) | left out (client draws its own arrow) | `GetCursorInfo` → kind 14 |
| Virtual display (`VirtualDisplay`, `VirtualDesktop*`) | left out | signed Indirect Display Driver |
| Lock screen, privacy curtain, screen locker | left out: the PC must be unlocked | a SYSTEM service for the secure desktop and UAC |
| Away/link quality (`LinkJudge`, `AwayPolicy`) | fixed bitrate (15 Mbit/s), fps from viewport (≤ 60 in v1) | adaptive bitrate |

## v1 scope

1. **Pair** by 12-digit code over Tailscale (example: `100.101.102.103`), device fingerprint saved.
2. **List windows with thumbnails** (kinds 2, 3, 4), refreshed when windows open, close or retitle.
3. **Stream one window** as HEVC Main 8-bit, no B-frames, even dimensions, keyframes under 2 MiB,
   PARAMETER_SETS before each keyframe, keyframe on request; desktop source streams the primary monitor.
4. **Taps, keys and scroll** reach the streamed window (kind 8), after bringing it to the front.
5. **Resize to the viewport**: on kind 9, the streamed window's client area is set to the panel size in
   DIPs divided by `scale`. The Android client sends no `scale` until its Aa slider is moved, so the
   Windows host treats a missing `scale` as 1.0 (fit to the panel) rather than leaving the window alone,
   as the Mac does. The original size comes back when the stream ends.

### Full scope, in four stages

The project covers the full host in stages, with separate implementation and runtime validation milestones.

| Stage | What | Windows parts |
|---|---|---|
| 1. Core | the five items above | as in the table above |
| 2. Easy group | cursor shape (14), app list and launch (5, 7), window commands, clipboard, multi-monitor stepping (47), Bonjour/mDNS `_sill._tcp`, tray app, adaptive bitrate, window menus, live settings | `GetCursorInfo`, Start-menu shortcuts + `ShellExecute`, `ShowWindow`/`PostMessage(WM_CLOSE)`, clipboard listener, `EnumDisplayMonitors`, `DnsServiceRegister`, `Shell_NotifyIcon`, link-quality bitrate ladder, `GetMenu` + UI Automation |
| 3. Audio | per-window and system audio | WASAPI process loopback (Windows build 20348+), AAC-ELD via libfdk-aac (the Android client decodes only AAC-ELD) |
| 4. Hard | virtual display; lock screen and UAC | the existing signed Indirect Display Driver; a SYSTEM service that captures and injects on the secure desktop. Driver and service installation requires an explicit elevated `install` command |

The "Later / left out" column in the table above records what stage 1 leaves out; each of those
rows lands in stage 2, 3 or 4.
