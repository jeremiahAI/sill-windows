param([Alias("Args")][string]$ViewerArgs = "", [string]$Exe = "$env:USERPROFILE\Code\sill-windows-viewer\target\release\sill-windows.exe")
$ErrorActionPreference = "Stop"
if (-not (Test-Path -LiteralPath $Exe)) { throw "Build the viewer first: $Exe" }
$action = "`"$Exe`" view $ViewerArgs"
# /it defaults to the current account. Avoid alternate-account password prompts.
$runAs = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
# A past start DATE is essential: the task must never fire on its own later today.
# Windows PowerShell's native argument marshalling strips unescaped inner quotes.
$taskAction = $action.Replace('"', '\"')
& schtasks.exe /create /tn SillViewerGui /tr $taskAction /it /sc once /sd 01/01/2000 /st 00:00 /f
if ($LASTEXITCODE) { throw "Could not create SillViewerGui ($LASTEXITCODE)" }
Write-Host "Updated SillViewerGui: interactive user $runAs; one-time start 2000-01-01 00:00 (past)."
Write-Host "Action: $action"
& schtasks.exe /run /tn SillViewerGui
if ($LASTEXITCODE) { throw "Could not run SillViewerGui ($LASTEXITCODE)" }
Write-Host "Requested SillViewerGui in the logged-on desktop session."
