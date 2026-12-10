# Installing Sill Windows

The elevated CLI installer installs the host, virtual-display driver and LocalSystem service. It does not yet provide an MSI. The host runs in your logged-in Windows session; the service manages the driver and can launch a leased SYSTEM secure-desktop helper from the same executable. Stage 4b needs no extra helper file or user installation step. Its Windows runtime behavior still needs the live checks in [STAGE4B.md](STAGE4B.md).

## Install or upgrade

From the repository root on Windows, build with Rust (MSVC), Visual Studio Build Tools and the Windows SDK:

```powershell
# FFmpeg 8.1 shared build (for the viewer); defaults to %USERPROFILE%\ffmpeg-8.1
$env:FFMPEG_DIR = "C:\path\to\ffmpeg-8.1"
.\scripts\build.ps1
```

Open **PowerShell → Run as administrator**, using the same Windows account as your normal host, navigate to the repository root, and run:

```powershell
.\target\release\sill-windows.exe install
```

The executable embeds the vendored driver package. Distribute it with the FFmpeg
**n8.1 win64 LGPL shared** runtime staged by the viewer build in `target/release`:
`avcodec-62.dll`, `avutil-60.dll`, `swscale-9.dll`, `swresample-6.dll`,
`FFmpeg-LICENSE.txt`, `FFmpeg-COPYING.GPLv3`, and `FFmpeg-NOTICE.txt`.
The existing development cache is `~/.cache/sill-ffmpeg/ffmpeg-8.1` on the Mac;
`build.ps1` / `remote-check.ps1` default `FFMPEG_DIR` to
`%USERPROFILE%\ffmpeg-8.1` on Windows. Build copies the DLLs from `bin` and the
vendored license/notice files from `third_party/ffmpeg`; setup copies the staged
files beside the executable in `%ProgramFiles%\SillWindows`. Close Connect and
all stream windows before upgrading. Setup validates every required runtime file
**before stopping the host/service** and fails with a missing-file/rebuild message
if the payload is incomplete. DLL imports are delay-loaded by MSVC: host, service,
secure helper and setup startup do not require FFmpeg. Only the view child calls
the decoder. A release payload needs no source checkout or download. Setup refuses an unelevated token before making changes. A successful install performs these steps:

1. Ask the installed host to stop through an administrator-writable `stop.request` under `%ProgramFiles%\SillWindows`. Wait up to 30 seconds for interactive processes running that installed executable to exit (case-insensitive Windows path comparison), excluding the SCM-reported service PID, allowing normal window restoration and key release. The marker is removed by an exit guard on success or failure. This does not stop development hosts running from a different executable path.
2. Open the Service Control Manager, stop `SillWindowsService` if present, and wait for `SERVICE_STOPPED` before replacing files.
3. Copy the executable, all validated FFmpeg DLLs/license/NOTICE files, Apache LICENSE/NOTICE, and embedded **unaltered** MttVDD INF/DLL/CAT, MIT LICENSE and source notice to `%ProgramFiles%\SillWindows`; driver files go under `driver\`. Keep generated config under `%ProgramFiles%\SillWindows\vdd`, set VDDPATH there before binding, and protect installation/config directories/files with SYSTEM/Administrators write access and Users read/execute access. Reject reparse-point directories/files, including VDD config descendants such as Logs. No machine state is written under ProgramData. Stage the complete executable/FFmpeg payload to new files before replacing anything. Canonical source/destination aliases are skipped for self-repair. Keep backups until every payload swap succeeds and roll back the full payload on failure; errors ask the user to close Connect and all stream windows. Refuse dangling symlinks/reparse points and empty runtime source files.
4. Add `driver\MttVDD.inf` to the driver store with `SetupCopyOEMInfW`. Save its published `oemNN.inf` basename in `%ProgramFiles%\SillWindows\driver-package.txt` for removal/recovery. Reuse an existing exact `Root\MttVDD` hardware-ID node, or create one using `SetupDiCreateDeviceInfoList`, `SetupDiCreateDeviceInfoW(DICD_GENERATE_ID)`, a double-NUL-terminated `SPDRP_HARDWAREID`, and `SetupDiCallClassInstaller(DIF_REGISTERDEVICE)`. Bind the signed package with `UpdateDriverForPlugAndPlayDevicesW`. More than one matching node is an error. A newly registered node is removed if binding fails.
5. Leave that device **disabled**. MttVDD always exposes at least one monitor while enabled; setting its monitor count to zero cannot remove the display. Windows may briefly enumerate a display while binding a new device. Honor any printed reboot requirement.
6. Create/update `SillWindowsService` as LocalSystem, own-process, automatic start, with the quoted executable path and the `service` command. Start it and wait for `SERVICE_RUNNING`. Startup also disables any display left by a previous service crash. No service command loads the user's DPAPI identity. The hidden secure-helper subcommand is part of this executable; only the running service authorizes its bootstrap, and its job/lease ends it on service exit, release, console switch or timeout. No separate startup entry or helper service is installed.
7. Remove all existing inbound firewall rules named `SillWindows`, then add one using `INetFwPolicy2`: TCP 7455, all profiles, scoped to the installed executable.
8. Set the 64-bit `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run` value `SillWindows` to `"<installed path>\sill-windows.exe" run`. Clear the stop marker before starting the service.

Steps 6–8 are executed in the implementation's order: configure service, configure software SAS policy, firewall, logon registration, start service. Re-running `install` follows the same steps, replacing the existing service configuration/rule/Run value rather than adding duplicates. Each failure names its step; correct the reported problem and rerun. This is a repairable sequence, not a transactional MSI rollback.

`ConfigureSas` enables service-generated Ctrl+Alt+Del using the 64-bit HKLM `SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration` DWORD. Absent/0 becomes 1 (services); 2 (Ease of Access only) becomes 3 (both); 1/3 stays unchanged. Other values or a non-DWORD type fail setup without overwriting that policy. Only when changing policy, setup atomically writes, flushes and protects `%ProgramFiles%\SillWindows\sas-policy.json`, a version-1 record of the original DWORD or its absence, under the installation directory's administrator-only write permissions. Repairs/upgrades preserve the original record. Uninstall's `RestoreSas` restores that exact value (or deletes an originally absent value) before removing the record/files; a failed restore retains the record for retry. Uninstall without a record leaves policy alone. This is a machine-wide Windows policy; managed policy can override it. See [CAD.md](CAD.md) for triggers, service authorization and verification.

Start the host from a **normal, unelevated** PowerShell, or sign out and back in:

```powershell
& "$env:ProgramFiles\SillWindows\sill-windows.exe" run
```

Viewer per-user identity, saved hosts and logs live under `%LOCALAPPDATA%\SillWindows\viewer`; first use copies legacy SillViewer folders once and leaves them intact. Host identity, pairing, settings and `host.log` remain in `%LOCALAPPDATA%\SillWindows`, as in stages 1–3. There is no re-pairing for an upgrade. Enable **Virtual Display** in the unchanged Android client's settings, then select a window. Desktop continues to stream a real monitor.

The installed host and dev host both listen on TCP 7455, so run only one listener at a time. Build a development host with `scripts/build.ps1` and launch it from the interactive console. Either host can use the installed service; only one host process can own the staging display at a time. Secure-helper authorization additionally requires the client to be on the console and to have the same executable path as the service: run the installed host for lock-screen/UAC control. A checkout host at a different path still runs ordinary streams but uses a black placeholder while protected. Stop dev streaming before upgrading/removing the service.

## Uninstall

Run from an elevated PowerShell:

```powershell
& "$env:ProgramFiles\SillWindows\sill-windows.exe" uninstall
```

This stops the installed host and service, disables matching devices, reads DEVPKEY_Device_DriverInfPath and saves the published package name beside the program before removing those nodes, then removes the verified driver-store package using `DiUninstallDriverW`, deletes the service, removes the firewall rule and Run value, deletes VDDPATH without creating a missing registry key, removes the driver registry key only if empty, and deletes generated config and installed files, including the FFmpeg DLLs and license/NOTICE text. Service stop waits out START_PENDING and tolerates concurrent stops. Runtime ignores non-present devices; uninstall also removes exact hardware-ID phantom nodes. If Windows cannot immediately remove a loaded file, uninstall first tries a unique aside name preserving the full filename, PID and counter, then schedules that path for deletion at reboot and prints it. If renaming fails, setup warns that Windows must restart **before reinstalling**, because deletion is scheduled on the original path. It also schedules the installation directory if it cannot yet be removed. An already absent service/device/package/rule/value does not require a fresh install to remove the rest. Driver or service failures are reported, leaving the files needed for a repair/retry.

Driver-store removal accepts only `%SystemRoot%\INF\oem<digits>.inf`. It checks actual INF declarations for `Root\MttVDD` and `[Version] CatalogFile=MttVDD.cat` (including UTF-16LE decoding), so a stale/reused published name cannot remove another driver. The device property takes precedence over a recovery record; the copied Program Files `driver\MttVDD.inf` is never passed to DiUninstallDriverW. An unrelated recorded INF is refused with an error. Old-version ProgramData records/config are not trusted or traversed; inspect any legacy artifacts separately before administrator removal.

Mode changes during streaming write protected XML and disable/enable the device to load it through fresh driver initialization. Sill never connects to the upstream MttVDD control pipe. The interactive host permits Win+P Extend only with one active real target and no connected inactive real target in the pre-enable snapshot. Windows remembers that Extend topology. A separate enumerated MttVDD resize uses CDS_TYPE(0), refuses growth into a real rectangle and can revert after lock/UAC; polling attempts one settled resize recovery per occurrence. After each repair Sill compares real targets/rectangles and disables MttVDD on drift or verification failure. These checks do not prove preservation of primary designation, HDR, DRR or all real-display modes; see [STAGE4.md](STAGE4.md) for the policy and live checks.

Pairing and identity are kept by default. To remove the invoking Windows account's identity, paired-device list, settings and logs too:

```powershell
& "$env:ProgramFiles\SillWindows\sill-windows.exe" uninstall --purge
```

`--purge` removes host data only. It preserves `SillWindows\viewer` (including the migration marker, viewer key and saved hosts) and both legacy `SillViewer` folders. To erase viewer data too, close Connect and deliberately remove all three viewer folders.

`--purge` affects `%LOCALAPPDATA%` of the account executing setup; it does not enumerate/delete other users' profiles. For the same-account UAC elevation used above, that is the normal host's identity. If Windows asks for another administrator's credentials, that account has a different `%LOCALAPPDATA%`.

## Signed MSI plan

Wrap these same operations in a per-machine x64 **WiX** package. Ship a code-signed host/custom-action binary, sign the MSI and any bootstrapper with an Authenticode code-signing certificate (and timestamp releases when a release network is available). Keep the existing SignPath-signed driver package unchanged; signing the installer is separate from signing a kernel/UMDF package.

WiX must define upgrade/product identity, Program Files components, a repair/uninstall path, architecture/elevation checks, reboot reporting and service/host stop sequencing. A deferred elevated custom action calls `sill-windows install --from-msi` after staging the payload; a corresponding uninstall action calls `uninstall` before deleting it. `--from-msi` currently uses the same install sequence and grants no extra privilege. The wrapper must capture setup output/exit status, schedule rollback for partially applied machine changes, and avoid having both MSI tables and the custom action independently own the service/firewall/Run/driver resources. Preserve user identity on normal removal; make purge an explicit installer choice with user-profile ownership handled deliberately. WiX sources, signing credentials, rollback custom actions and a signed release are not supplied by stage 4a.
