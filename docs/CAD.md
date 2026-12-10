# Remote Ctrl+Alt+Del

A currently paired client can send Delete (HID `0x4C`) down with real Control
and Option/Alt: flags `1<<18` and `1<<19`, held usages `E0/E4` and `E2/E6`,
or a combination. Command (`E3/E7`, bit 20) never counts as Control in either
Alias or Exact mode. The viewer's Connection → Ctrl+Alt+Del and script
`{"cad":true}` send E0 down, E2 down, 4C down/up with flags 786432, E2 up,
E0 up. No viewer or public wire change is required.

The host consumes CAD's Delete down, repeats and eventual up, including after a
desktop change; other keys retain their ordinary handling. It rechecks pairing
and desktop state before requesting SAS. Off-console input cannot request it.
A missing service, denied lease, disabled policy or unavailable DLL produces a
`Ctrl+Alt+Del skipped: ...` warning in `%LOCALAPPDATA%\SillWindows\host.log`.
There is no Delete-injection fallback and no automatic retry.

The existing local broker pipe accepts one LF-terminated JSON transaction:

```json
{"command":"send_sas"}
```

Replies use the existing version-1 envelope, for example (display off):

```json
{"ok":true,"version":1,"enabled":false}
{"ok":false,"version":1,"enabled":false,"note":"SAS requires the current secure host lease"}
```

`enabled`, optional `mode`/`device` describe virtual-display state, not SAS.
No token or helper endpoint is returned for SAS. PID comes from the pipe, never
the request. The service verifies the console user/session and same executable
path as for SecureOn, then requires that PID's unexpired secure-helper lease.
The bridge obtains SecureOn first when needed. SAS does not claim/renew a lease.
One attempt per second is allowed machine-wide, even across lease changes;
repeated Delete downs in one held chord make only one attempt.

The LocalSystem service checks the 64-bit HKLM
`SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration`
DWORD, loads `sas.dll` only from System32, and calls `SendSAS(FALSE)`. Policy
1 permits services, 2 permits Ease of Access applications, and 3 permits both.
Setup converts absent/0 → 1 and 2 → 3 and preserves 1/3. Only a policy change
creates a record of the original in protected
`%ProgramFiles%\SillWindows\sas-policy.json`, published atomically before the
registry write. Repairs/upgrades retain an existing record; uninstall restores
the original exactly, including absence, only when a record exists. See
[INSTALL.md](INSTALL.md). `SendSAS` returns void: an OK reply means the call was
made, not that Windows confirmed a screen transition. [Microsoft API reference](https://learn.microsoft.com/en-us/windows/win32/api/sas/nf-sas-sendsas).

Stage 4b already detects Winlogon as SecureDesktop and uses its helper for the
picture and paired input. No new capture/input desktop support is needed. A
brief placeholder during transition is possible; actual GPU/credential-provider
behavior needs the live check below. This requires an already running host in
the console user's session, not pre-login access.

## Known limitations

- Finding 6: CAD from an unlocked desktop can stop the newly spawned secure
  helper before the desktop poll observes Winlogon, then start it again on the
  next poll. The bounded grace-period follow-up remains unimplemented.
- secure-desktop capture on the test PC fell back to the black placeholder during the live test, so the client saw black instead of the Ctrl+Alt+Del screen (stage 4b capture path, follow-up)

## Manual PC verification (Claude/operator only)

1. In elevated 64-bit PowerShell, record the original value/absence before setup:

   ```powershell
   $policy = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
   Get-ItemProperty -Path $policy -Name SoftwareSASGeneration -ErrorAction SilentlyContinue
   Set-Location "$env:USERPROFILE\Code\sill-windows-viewer"
   .\target\release\sill-windows.exe install
   Get-CimInstance Win32_Service -Filter "Name='SillWindowsService'" | Select-Object State,StartName,PathName
   Get-ItemProperty -Path $policy -Name SoftwareSASGeneration
   Get-Content "$env:ProgramFiles\SillWindows\sas-policy.json"
   ```

   Expect Running/LocalSystem and policy 1 or 3. If setup changed policy, expect
   the original value (`null` for absence) in the record; an initial 1/3 creates
   no new record. Rerun install: any existing record must stay identical. Stop
   any dev listener on port 7455. In **normal** PowerShell start the matching
   installed host: `& "$env:ProgramFiles\SillWindows\sill-windows.exe" run`.

2. Connect a paired viewer from a second Windows PC, select Desktop, then choose
   Connection → Ctrl+Alt+Del. Expect the Windows security screen on both host
   and viewer. Use remote Escape to return; verify ordinary Delete, Ctrl+C and
   Alt shortcuts still work without stuck modifiers. Repeat while streaming a
   window with Virtual Display enabled, and from the locked sign-in screen.
   Check the host log for `Ctrl+Alt+Del requested through Sill service`.
   Command+Alt+Delete must not request SAS in Alias or Exact mode. An unpaired
   session must not request SAS. Two complete CAD presses less than one second
   apart must log a rate-limit refusal for the second; retry after one second.

3. For the failure path, stop the service (`Stop-Service SillWindowsService` in
   elevated PowerShell), send CAD, and verify a warning and no injected Delete
   (use a disposable selected character/file as the target). Restart it with
   `Start-Service SillWindowsService`. If testing disabled policy, the operator
   can temporarily set the recorded DWORD to 0, verify a policy-specific warning,
   then restore the enabled value. Do not rename/delete the system DLL.

4. When ready to test removal, run the installed executable's `uninstall` elevated.
   Query the policy again: with a record it must exactly match step 1, including
   absence; without a record uninstall must leave the current policy unchanged.
   To cover every initial state, repeat install/repair/uninstall in a disposable
   Windows snapshot for absent, 0, 1, 2 and 3; initial 2 must install as 3 and
   uninstall as 2. Uninstall again from the checkout executable must leave it
   unchanged. Keep private screenshots/logs outside the diff.
