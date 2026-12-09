# Stage 2 implementation and verification

The unmodified Kotlin client is the wire authority. Stage 1's video and thumbnail
queues remain separate. New control payloads are capped at 1 MiB and use a bounded
64-message queue. Singleton state and app icons have separate 16 MiB caches;
reconnect sends singleton state reliably and icons by per-session content hash.
Blocking shell, clipboard, cursor, pointer and UI Automation work uses native
threads. UIA interfaces stay on the COM thread that created them.

## Feature status and live checks

| # | Implementation | Interactive Windows check |
|---|---|---|
| 1 | `cursor.rs`, `pointer.rs`, `stage2.rs`: cursor pixels/hotspots in the Kotlin kind 14 format; GDI flush before DIB reads, legacy-mask transparency, system cursor metrics for logical sizing. Cursor content is refreshed at about 30 Hz rather than cached indefinitely by reusable handles. The physical mouse hook only publishes atomics and calls the next hook; its thread blocks in GetMessage. A separate worker checks visibility, prunes disconnected sessions and sends kind 26 with input counts. Input serial advances before counts. | Check arrow/text/resize/custom cursors, transparent hotspots and mixed DPI. Move across owned popups; mix physical movement with tablet touch/drag without snapping back. Legacy XOR inversion remains opaque white because PNG cannot invert video. |
| 2 | `apps.rs`, `features.rs`: AppsFolder/AUMID catalog, global bundleID deduplication, packaged and desktop launching, 64 px icons with straight alpha. Shell enumeration, launch and icon extraction have their own STA thread, separate from menus. Extract at most two icons/s; retain existing icons and prune uninstalled apps. Launch selection watches the returned PID or a newly foregrounded catalog window for up to eight seconds. | Open All apps without duplicate-key crashes; verify icons while streaming. Launch Notepad, Settings and desktop apps; verify the new window appears and is selected. Apps that neither expose a matching PID nor foreground a catalog window cannot be auto-selected. |
| 3 | `menus.rs`: exact client actions `close`, `minimize`, `fullScreen`, plus maximize/restore; asynchronous Win32 commands. | Close a disposable window, minimize, and toggle Full Screen twice from the interactive host. |
| 4 | `clipboard_windows.rs`, `stage2.rs`: AddClipboardFormatListener thread, Unicode text, registered PNG/CF_DIB reads and PNG/DIB writes. Sequence tracking advances on permanent rejection and after five transient lock failures. Writes close the clipboard before sampling its sequence and carry a private origin marker. Invalid inactive subscribers are removed; image capability survives ordinary text pastes; empty text permits image fallback. Stop, rate limits, size caps and paste receipt ordering are retained. Logs contain sizes only. | Copy Unicode/multiline text both ways; immediate Paste, stop/disconnect and no echo, including with Clipboard History. Copy oversized text/screenshots and malformed formats; verify the worker settles after rejection. Android generation 1 only exchanges text; image tests need a peer explicitly subscribing with `accepts:2`. |
| 5 | `displays.rs`, capture/input/sizing: cached monitor rectangles, names and DPI under a RwLock; refreshed once/s and on NEXT_DISPLAY. Catalog count/current index/names come from one snapshot. Desktop hot paths use the cache. Cycling clamps a removed monitor index before incrementing. | Cycle monitors, including negative origins and mixed DPI; verify capture/input alignment, accessible display names, unplug/reconnect and next-display behavior. |
| 6 | `discovery.rs`, `stage2.rs`: `mdns-sd` registers `_sill._tcp.local.` on the actual TCP listen port, with tested `p=1` and RecognitionTag `r=` TXT. All non-loopback interfaces remain enabled, including Tailscale. The worker polls native interface addresses once/s and updates registration with a fresh nonce on address/key changes; every new registration gets a fresh nonce, matching the Swift registration policy. It unregisters and shuts down the daemon with the listener. | Discover on LAN adapters and inspect TXT/port; change interfaces and verify refreshed addresses/tag; Quit and verify withdrawal. Tailscale is included in interface/address selection; actual multicast delivery depends on that network. |
| 7 | `tray.rs`, `platform_window.rs`, session/main: hidden top-level tray owner, sent-message handling in wndproc, UIPI allowance for TaskbarCreated, context menu dismissal, Explorer restart recovery, pairing dialog, Remove, log folder and Quit. Unattached child menus are freed on failure. Removal persists devices first, then wakes sessions for a clean GOODBYE `removed`; Quit/Ctrl-C sends `quit` and allows two seconds for graceful session drain. `--no-tray` and CLI pairing remain. | Click outside the tray menu, restart Explorer, pair, remove a connected disposable device, quit during streaming and test headless mode. Verify Android's specific quit/removed wording. |
| 8 | `video_policy.rs`, session/encoder: per-session minimum frame-age and RTT baselines tolerate cross-device clock skew and independent LAN/VPN latency. Queue congestion uses actual backlog/drop recovery, excluding initial keyframe waiting. Statistics reductions do not request an IDR; queue recovery does. Fast decrease, quiet recovery, user cap, live ICodecAPI updates and 500 kbit/s floor remain. Encoder bitrate scales by FPS/60 and honors the MFT's advertised range/step when available. | Run stable LAN and VPN sessions together, including skewed clocks. Constrain/recover bandwidth; verify no collapse on connect and no stats-driven keyframe bursts. Change FPS/quality live and verify appropriate bitrate. |
| 9 | `menus.rs`, `uia_menus.rs`, `uia.rs`, features/stage2: HMENU plus UIA fallback for windows without HMENU. Dedicated MTA menu thread uses CUIAutomation8, 150 ms connection/transaction timeouts and bounded traversal deadlines. Locate MenuBar or top-level MenuItems; expand requested paths lazily, read enabled/toggle/accelerator state, Invoke leaves or ExpandCollapse submenus, and collapse expansions after replies/errors. XAML popup siblings are searched by process when necessary. Versions change on source/top-level signature or requested path title changes, including paths remembered from earlier replies; child check/enable/population changes do not invalidate versions. Strict subscription/token/version/title checks precede actions. Replies omit zero `more`, preserve actual truncated counts, and omit failed `items`. HMENU initialization permits message pumping. | Compare classic menus and UIA menus in Windows 11 Notepad, Explorer and Settings wherever providers expose them. Fetch nested menus, check shortcuts/checks/disabled state, invoke harmless commands, and verify collapse. Exercise lazy population, changing titles, stale tokens and source switches. Apps exposing no menu controls return an empty top level; this backend does not synthesize menus absent from UIA. |
| 10 | `text_focus.rs`, `uia.rs`, `stage2.rs`: separate MTA CUIAutomation8 focus thread with short timeouts, ancestor HWND matching for hosted apps, authoritative UIA results, read-only/password handling, Win32 fallback and debounce. Clears cached focus without sessions; kind 64 requires HELLO `textFocus >= 1`. | Focus editable/password/read-only controls, buttons and documents in desktop/packaged apps. Disconnect while editing, then reconnect without stale keyboard activation. |
| 11 | `stage2.rs`, features/lib/session: P-256 signed MAC_INFO with DER ECDSA and Standard Base64, current Tailscale/LAN addresses and listen port. Native `if-addrs` replaces PowerShell; address information refreshes every 15 s. Pairing links and displayed endpoints bracket IPv6. Pairing credentials are excluded from tracing/host.log. | Verify Android accepts MAC_INFO and updates addresses after interface changes; pair using IPv6. Inspect host.log for event-only pairing lines. |
| 12 | payloads/session/encoder/identity: live maxFPS, bitrate, captureScale and prioritizeSpeed, atomic settings persistence and token replies. Save failure warns while preserving the active connection and acknowledgement. Other sessions receive current settings through cached broadcasts. Unsupported audio/virtual display/desktop/direct wireless controls remain unavailable. | Change every enabled setting with two clients connected; both should update. Verify persistence after restart and continued operation/acknowledgement if saving temporarily fails. |

## Stage 2 baseline verification

- `cargo --offline test`: 81 tests pass, including input pressure, resize barriers,
  partial `SendInput` submission and per-character typing during a blocked resize.
- `cargo --offline clippy --all-targets -- -D warnings`: clean.
- `python3 scripts/check-windows.py`: clean. This isolated harness checks the actual desktop modules, session code and main, including `mdns-sd`, UIA and Win32 signatures. It stubs identity storage and TLS configuration because Windows ring C headers/toolchain are unavailable on macOS. It is a type/API check, not a linked Windows release build or runtime proof.
- TLS/session integration tests use real mutual TLS over Tokio duplex streams.
- Windows release building and interactive Android validation remain required.

Recheck stage 1 during live validation: pair/reconnect, window list/thumbnails,
HEVC start/static recovery, text/keys/scroll/drag, viewport resize and restoration
on disconnect. Windows runtime behavior, UIA provider coverage and mDNS delivery
still require that interactive session.

## Tablet live-test fixes

1. **WinUI menus** (`uia_menus.rs`, `features.rs`): try the expanded item's
   descendants first, then visible ControlType Menu objects below desktop children
   of the same PID. Snapshot visible menus before expansion to reject unrelated
   menus, exclude parent flyouts during nested expansion, and poll for up to 400 ms
   within the traversal deadline. Keep the PID before Expand so replaced provider
   elements do not prevent popup fallback. Press requests reopen each ancestor and
   reacquire the leaf before Invoke. Cleanup collapses in reverse order; only a
   failed Collapse posts Escape to the app's focused HWND. Check File/Edit/View in
   Windows 11 Notepad, nested menus and a harmless action such as View → Zoom → Zoom
   in. Expect nonzero `UIA menu fetch` counts with `found_via="desktop-popup"`
   (or `children` for inline providers), successful press replies, and dismissed
   host flyouts after each request. This Mac cannot execute the real Windows UIA
   tree; the Windows harness verifies API/types only.
2. **Minimized windows** (`catalog.rs`, `sizer.rs`): use normal placement bounds for
   eligibility/dimensions while iconic, retain iconic windows even when DWM cloaks
   them, and keep their last good thumbnail (app icon until first capture).
   Selection restores via `SW_RESTORE`; ordinary viewport changes preserve
   minimized/maximized state. Swift's catalog normally reads on-screen windows and
   explicitly pins an off-screen staged window; Windows now retains all eligible
   minimized windows. Minimize from the tablet, wait through several
   catalog polls, select another source and select the minimized tile again. Also
   reconnect/restart with a window already minimized. The tile must remain and
   selecting it must restore streaming and typing.
3. **Typing at resize/start** (`input.rs`, `input_policy.rs`, `session.rs`,
   `encoder.rs`, `sizer.rs`): the code audit found encoder-thread placement racing
   per-session injection/focus, plus `AttachThreadInput` in per-event focus recovery.
   Placement, source activation, all sessions' injection and release now use one
   FIFO/native thread. Encoding never changes placement. Viewport fitting uses
   `SWP_NOACTIVATE` and cannot restore iconic/zoomed state. Thread attachment is
   restricted to explicit source selection, before subsequent queued text. The
   FIFO discards only pointer moves under pressure; keys, text, wheel deltas,
   gesture boundaries and placement barriers share reliable ordering. Unicode
   down/up pairs are submitted together, and partial submissions retry only their
   unsent suffix. A persistent delivery failure logs an error and terminates
   delivery/sessions instead of skipping the event and injecting later text.
   Immediately type `stage two clipboard test` as the keyboard first opens and
   during repeated show/hide/resizing, including immediately after stream start.
   Repeat with emoji, held modifiers and dragging. Expect exact text/order, no
   stuck keys and no `input delivery stopped` errors.
4. **Logs** (`features.rs`, `uia_menus.rs`, `text_focus.rs`, `displays.rs`,
   `session.rs`, `tray.rs`): info-level fetch/press results include window, path,
   backend and counts/status; focus logs contain only editable/secure booleans.
   Display count is logged at startup and when the count changes. Each session's
   first successfully written cursor shape is info; subsequent shapes are debug.
   Tray startup is info. Display selection uses a compare-exchange loop in place
   of deprecated `fetch_update`. At info level, reconnect twice, move between
   editable/noneditable/password controls and add/remove a monitor. Expect one
   first-cursor line per session, count/focus transitions, menu results and
   `tray started`, without cursor-change spam or text contents.
