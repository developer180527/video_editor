#!/usr/bin/env bash
# Compile the Icon Composer icon (light, dark and tinted) into an app bundle
# and add its keys to the bundle's Info.plist.
#   scripts/app_icon.sh macos <Resources dir> <Info.plist>
#   scripts/app_icon.sh ipad  <app dir>       <Info.plist>
# Writes Assets.car (and, for systems before Icon Composer, an .icns on
# macOS or PNGs on iPadOS) with Xcode's actool.
set -euo pipefail
cd "$(dirname "$0")/.."
icon=Icons/v1/Video-Editor-Icon.icon
name=$(basename "$icon" .icon)
kind=$1; dest=$2; plist=$3
mkdir -p "$dest"
partial=$(mktemp -t icon).plist
case $kind in
  macos)
    min=$(plutil -extract LSMinimumSystemVersion raw "$plist")
    xcrun actool "$icon" --compile "$dest" --platform macosx --minimum-deployment-target "$min" \
      --app-icon "$name" --output-partial-info-plist "$partial" >/dev/null ;;
  ipad)
    min=$(plutil -extract MinimumOSVersion raw "$plist")
    xcrun actool "$icon" --compile "$dest" --platform iphoneos --target-device ipad --minimum-deployment-target "$min" \
      --app-icon "$name" --output-partial-info-plist "$partial" >/dev/null ;;
  *) echo "usage: $0 macos|ipad <dir> <Info.plist>" >&2; exit 2 ;;
esac
# The icon's keys over the bundle's own.
/usr/libexec/PlistBuddy -c "Merge $partial" "$plist" >/dev/null
rm -f "$partial"
