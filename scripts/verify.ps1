$ErrorActionPreference = 'Stop'
if (-not $env:FFMPEG_DIR) { $env:FFMPEG_DIR = Join-Path $env:USERPROFILE "ffmpeg-8.1" }
Set-Location (Split-Path -Parent $PSScriptRoot)
& cargo clippy --all-targets --locked -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
& cargo build --release --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
& cargo test --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
& .\target\release\sill-windows.exe devices
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
& .\target\release\sill-windows.exe --selftest-protocol
exit $LASTEXITCODE
