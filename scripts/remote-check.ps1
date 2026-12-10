param([string]$Mode = "both", [string]$Extra = "")
$ErrorActionPreference = "Continue"
$p = Join-Path $env:USERPROFILE "Code\sill-windows-viewer"
New-Item -ItemType Directory -Force -Path $p | Out-Null
Set-Location $p
Get-ChildItem -Force | Where-Object { $_.Name -ne "target" } | Remove-Item -Recurse -Force
tar.exe -xzf (Join-Path $env:USERPROFILE "sill-viewer-source.tar.gz") -C $p
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
if (-not $env:FFMPEG_DIR) { $env:FFMPEG_DIR = Join-Path $env:USERPROFILE "ffmpeg-8.1" }
$x = if ($Extra) { $Extra.Split(" ") } else { @() }
function Run($a) { & cargo @a @x 2>&1 | ForEach-Object { Write-Host "$_" }; return [int]$LASTEXITCODE }
switch ($Mode) {
  "ver"   { cargo --version; Get-ChildItem -Name; exit 0 }
  # Baseline session-0 host failures must not prevent the PE/runtime integration
  # checks (or other workspace test binaries) from running.
  "test"  { exit (Run @("test", "--workspace", "--release", "--locked", "--no-fail-fast")) }
  "build" { exit (Run @("build", "--workspace", "--release", "--locked")) }
  default { $c = Run @("test", "--workspace", "--release", "--locked", "--no-fail-fast"); $b = Run @("build", "--workspace", "--release", "--locked"); Write-Host "BUILD_EXIT=$b"; if ($b) { exit $b }; exit $c }
}
