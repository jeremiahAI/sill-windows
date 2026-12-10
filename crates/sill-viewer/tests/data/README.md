# HEVC fixture

`testsrc2.hevc` is synthetic FFmpeg lavfi testsrc2, 1280×720 at 60 fps, two
seconds/120 frames, HEVC Main 8-bit yuv420p, no B frames, IDR every 60 frames,
AUD and repeated parameter sets. Size: 103,520 bytes (<200 KiB). No user media.

The Windows test PC's FFmpeg 8.1 LGPL build has no libx265 encoder. Generated on macOS with:

```sh
ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=1280x720:rate=60 \
  -t 2 -an -c:v libx265 -preset fast -crf 42 -pix_fmt yuv420p \
  -x265-params 'bframes=0:keyint=60:min-keyint=60:scenecut=0:aud=1:repeat-headers=1:pools=2:frame-threads=1:log-level=error' \
  -f hevc -y testsrc2.hevc
```

The integration test splits at AUDs, uses sill-core's host Annex-B converter to
produce real kind-0/kind-1 payloads, and transmits them over pinned mutual TLS.
On Windows it tests forced software and forced D3D11VA independently, including
RGBA readback, PNG writing/reading and renderer-facing texture ownership.
