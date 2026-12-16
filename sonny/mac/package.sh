#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/../.."
cargo build --locked -p sonny -p agent-runtime --bins
target=$(cargo metadata --offline --no-deps --format-version 1 | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')
app="$PWD/.local/Sonny.app"
cd sonny/mac
swift build
bin=$(swift build --show-bin-path)
mkdir -p "$app/Contents/MacOS" "$app/Contents/Helpers"
mkdir -p "$app/Contents/Resources"
swift -swift-version 6 Portrait.swift .build
iconutil -c icns .build/Sonny.iconset -o "$app/Contents/Resources/Sonny.icns"
printf '%s' "$target/debug/agent" > "$app/Contents/Resources/AgentPath"
cp .build/Portrait.png "$app/Contents/Resources/"
install -m755 "$bin/Sonny" "$app/Contents/MacOS/Sonny"
install -m755 "$target/debug/sonny" "$app/Contents/Helpers/sonny"
strip -S "$app/Contents/Helpers/sonny"
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIconFile</key><string>Sonny</string>
<key>CFBundleName</key><string>Sonny</string>
<key>CFBundleExecutable</key><string>Sonny</string>
<key>CFBundleIdentifier</key><string>ai.supraluminal.sonny.mac.restored</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.1</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSMinimumSystemVersion</key><string>15.0</string>
</dict></plist>
PLIST
codesign --force --sign - "$app/Contents/Helpers/sonny"
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"
echo "$app"
