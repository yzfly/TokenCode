#!/bin/sh
# Builds build/TokenCode.app: the native window around the binary's own web client.
set -eu
cd "$(dirname "$0")"
ROOT=$(cd ../.. && pwd)
APP=build/TokenCode.app
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)
(cd "$ROOT" && cargo build --release ${CARGO_JOBS:+-j$CARGO_JOBS})
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
swiftc -O -target "$(uname -m)-apple-macos12.0" -o "$APP/Contents/MacOS/TokenCode" main.swift
cp "$ROOT/target/release/tokencode" "$APP/Contents/MacOS/tokencode-cli"
sed "s/VERSION/$VERSION/g" Info.plist > "$APP/Contents/Info.plist"
SET=build/TokenCode.iconset
rm -rf "$SET" && mkdir -p "$SET"
for s in 16 32 128 256 512; do
  sips -z $s $s icon.png --out "$SET/icon_${s}x${s}.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) icon.png --out "$SET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$SET" -o "$APP/Contents/Resources/TokenCode.icns"
rm -rf "$SET"
codesign --force --deep -s "${CODESIGN_IDENTITY:--}" "$APP"
echo "$APP"
