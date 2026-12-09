# Sill for Windows

An independent, unofficial Windows host written in Rust, compatible with [Sill's wire protocol](https://github.com/Saffsanity/sill). It is not affiliated with the Sill project. The unmodified [aminehmida/sill-android client](https://github.com/aminehmida/sill-android) can pair over Tailscale or LAN, browse windows with previews, and stream a window or desktop with hardware HEVC, mouse/keyboard input and tablet-driven resizing.

## Status

Experimental, but working end to end: every stage below has been run live on a Windows 11 PC (NVIDIA hardware HEVC) with the unmodified Android client on a tablet. The unmodified iPhone/iPad client (Sill 0.7.0) was also tried in an iPad Simulator: adding the host by address, pairing, streaming the full desktop and a single window, and keyboard input all worked. Bonjour discovery does not reach the host over Tailscale, so add it by address. Pointer input, clipboard, the lock screen and UAC were not tried from iOS, and it has not been run on a physical iPhone or iPad.

| Stage | Features | Live-tested |
|---|---|---|
| 1 · Core | Pairing (code and link), window previews, HEVC streaming, touch/keyboard/pointer input, resizing | Yes |
| 2 · Desktop integration | Apps and launching, clipboard, cursor, menus, monitor switching, mDNS, tray, adaptive bitrate, saved settings | Main paths; see [STAGE2.md](docs/STAGE2.md) for hardware not covered |
| 3 · Audio | WASAPI desktop and per-app loopback, AAC-ELD | Yes; see [STAGE3.md](docs/STAGE3.md) |
| 4a · Virtual display + service | Off-screen window staging on a signed Indirect Display Driver, installer, LocalSystem service | Yes; see [STAGE4.md](docs/STAGE4.md) |
| 4b · Lock screen + UAC | Lock screen, sign-in box and UAC prompts shown and answered from the device; everything else refused while locked | Yes; see [STAGE4B.md](docs/STAGE4B.md) |

Stage 4b covers the primary monitor only, cannot send Ctrl+Alt+Del, and has a documented residual risk on the Windows lock-screen curtain. Read its limits before relying on remote lock-screen control. Builds are unsigned and there is no MSI yet.

## Screenshots

From the Android tablet, with personal details blurred:

| Lock screen | Sign-in box after one tap | UAC prompt |
|---|---|---|
| ![Lock screen streamed to the tablet](docs/images/lock-screen.jpg) | ![Sign-in box](docs/images/sign-in.jpg) | ![UAC prompt answered from the tablet](docs/images/uac-prompt.jpg) |

## Build and run

Requires Windows 11, Rust 1.89 or newer with the MSVC toolchain, Visual Studio Build Tools with the Windows SDK, and a hardware HEVC Media Foundation encoder. There is no software encoder fallback.

From the repository root in PowerShell:

```powershell
.\scripts\build.ps1
.\target\release\sill-windows.exe run --pair
```

Run in the logged-in Windows desktop session. Enter the displayed 12-digit pairing code and host address in the Android or iOS client, or use the printed `sill://pair` link. For example, `100.101.102.103:7455` illustrates a Tailscale endpoint; use your own PC's address. Pairing expires after five minutes or one successful pairing. Allow inbound TCP 7455 in the firewall.

For virtual display and secure-desktop support, follow [installation, upgrade and removal instructions](docs/INSTALL.md). Installation requires elevated PowerShell; run the installed host unelevated. Run only one host listener at a time. Identity and settings are stored under `%LOCALAPPDATA%\SillWindows`.

## Verify and learn more

On Windows, `scripts/verify.ps1` runs Clippy, a release build, tests and non-desktop smoke checks. Portable tests also run on macOS:

```sh
cargo test -q
cargo clippy -q --all-targets -- -D warnings
python3 scripts/check-windows.py
```

The Python harness requires cached dependencies and the `x86_64-pc-windows-msvc` Rust target. It checks Windows API/types using identity/TLS and FDK build substitutions; it does not link or run a Windows executable.

See the [protocol specification](docs/PROTOCOL.md), [design overview](docs/DESIGN.md) and stage documents for implementation details and validation limits.

## License

Apache-2.0; see [LICENSE](LICENSE) and [NOTICE](NOTICE). Sill is credited for the protocol design and documentation this host follows. The vendored Virtual Display Driver retains its own MIT license and attribution.
