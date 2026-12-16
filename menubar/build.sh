#!/bin/bash
# Build the menu bar app. Usage: ./build.sh [destination.app]
set -euo pipefail
cd "$(dirname "$0")"
APP="${1:-$HOME/Applications/Muzik.app}"
mkdir -p "$APP/Contents/MacOS"
swiftc -O -swift-version 5 -parse-as-library \
    -target "$(uname -m)-apple-macosx14.0" \
    MuzikBar.swift -o "$APP/Contents/MacOS/Muzik"
cp Info.plist "$APP/Contents/Info.plist"
# A real signing identity keeps the Accessibility grant (double-tap M) across rebuilds.
# Ad-hoc signing works too, but macOS asks again after every build.
IDENTITY="$(security find-identity -v -p codesigning | awk -F'"' '/Apple Development|Developer ID/ {print $2; exit}')"
codesign --force --sign "${IDENTITY:--}" "$APP"
echo "Built $APP (signed: ${IDENTITY:-ad-hoc})"
