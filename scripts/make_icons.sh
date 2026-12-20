#!/usr/bin/env bash
# Make the app icons for Windows and Linux from the 1024 px PNG, into
# apps/editor_desktop/icons/ (kept in the repository, so those platforms
# need no Apple tools):
#   video-editor-<N>.png  16 … 512 px (Linux hicolor sizes; the window icon)
#   video-editor.ico      16 … 256 px, PNG-compressed entries (the .exe)
# macOS and iPadOS use the Icon Composer file itself (scripts/app_icon.sh),
# which carries the light, dark and tinted versions.
#   scripts/make_icons.sh [Icons/v1]
set -euo pipefail
cd "$(dirname "$0")/.."
src=${1:-Icons/v1}
png=$(ls "$src"/*1024*.png | head -1)
out=apps/editor_desktop/icons
mkdir -p "$out"
for n in 16 24 32 48 64 128 256 512; do
  sips -z "$n" "$n" "$png" --out "$out/video-editor-$n.png" >/dev/null
done
python3 - "$out" <<'EOF'
import struct, sys, os
out = sys.argv[1]
sizes = [16, 24, 32, 48, 64, 128, 256]
blobs = [open(os.path.join(out, f"video-editor-{n}.png"), "rb").read() for n in sizes]
head = struct.pack("<HHH", 0, 1, len(sizes))
offset = 6 + 16 * len(sizes)
dirs = b""
for n, b in zip(sizes, blobs):
    dirs += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(b), offset)
    offset += len(b)
open(os.path.join(out, "video-editor.ico"), "wb").write(head + dirs + b"".join(blobs))
EOF
ls "$out"
