#!/usr/bin/env bash
# Generate real H.264 / H.265 Annex-B test fixtures using FFmpeg (dev/test helper ONLY;
# FFmpeg is NOT a runtime dependency of streamd).
# Usage: ./scripts/generate-fixtures.sh

set -euo pipefail
mkdir -p tests/fixtures

if ! command -v ffmpeg >/dev/null 2>&1; then
  echo "ffmpeg not found in PATH; install ffmpeg to generate real test clips." >&2
  exit 1
fi

echo "Generating 720p60 H.264 SDR Annex-B fixture (5 seconds, low-latency baseline/main)..."
ffmpeg -y -f lavfi -i testsrc2=size=1280x720:rate=60 -t 5 \
  -c:v libx264 -profile:v high -level:v 4.1 -pix_fmt yuv420p \
  -tune zerolatency -preset veryfast -g 60 -bf 0 -b:v 6000k \
  -bsf:v h264_mp4toannexb -f h264 tests/fixtures/test_720p60.h264

echo "Generating 1080p60 H.264 SDR Annex-B fixture (5 seconds)..."
ffmpeg -y -f lavfi -i testsrc2=size=1920x1080:rate=60 -t 5 \
  -c:v libx264 -profile:v high -level:v 4.2 -pix_fmt yuv420p \
  -tune zerolatency -preset veryfast -g 60 -bf 0 -b:v 10000k \
  -bsf:v h264_mp4toannexb -f h264 tests/fixtures/test_1080p60.h264

echo "Generating 720p60 H.265 (HEVC) SDR Annex-B fixture (5 seconds)..."
ffmpeg -y -f lavfi -i testsrc2=size=1280x720:rate=60 -t 5 \
  -c:v libx265 -pix_fmt yuv420p -tune zerolatency -preset veryfast \
  -x265-params "keyint=60:bframes=0:repeat-headers=1" -b:v 4500k \
  -f hevc tests/fixtures/test_720p60.h265

ls -lh tests/fixtures/
