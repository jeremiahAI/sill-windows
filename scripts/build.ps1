$ErrorActionPreference = 'Stop'
if (-not $env:FFMPEG_DIR) { $env:FFMPEG_DIR = Join-Path $env:USERPROFILE "ffmpeg-8.1" }
Set-Location (Split-Path -Parent $PSScriptRoot)
& cargo build --workspace --release --locked
exit $LASTEXITCODE
