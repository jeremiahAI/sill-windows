#!/bin/sh
# Regenerate crates/sill-viewer/src/ffmpeg/sys.rs (FFmpeg 8.1 C API, x86_64-pc-windows-msvc layout) on the Mac,
# so the Windows build needs no libclang. Needs: cargo install bindgen-cli; FFmpeg headers from BtbN
# ffmpeg-n8.1-latest-win64-lgpl-shared-8.1 in $FFMPEG_DIR (default ~/.cache/sill-ffmpeg/ffmpeg-8.1).
# scripts/ffmpeg-stubs holds tiny libc stand-ins (the MSVC CRT headers are not on a Mac).
set -e
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FF="${FFMPEG_DIR:-$HOME/.cache/sill-ffmpeg/ffmpeg-8.1}"
OUT="$ROOT/crates/sill-viewer/src/ffmpeg/sys.rs"
mkdir -p "$(dirname "$OUT")"
cp "$ROOT/scripts/ffmpeg-stubs/wrapper.h.in" "${TMPDIR:-/tmp}/sill-ffmpeg-wrapper.h"
bindgen "${TMPDIR:-/tmp}/sill-ffmpeg-wrapper.h" -o "$OUT" \
  --allowlist-function '(av|avcodec|sws)_.*' --allowlist-type '(AV|Sws).*' --allowlist-var '(AV|FF|LIBAV|SWS)_.*' \
  --no-layout-tests --default-enum-style rust_non_exhaustive --no-doc-comments --use-core \
  --raw-line '#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code, clippy::all)]' \
  -- --target=x86_64-pc-windows-msvc -ffreestanding -I "$ROOT/scripts/ffmpeg-stubs" -I "$FF/include"
