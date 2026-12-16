#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/../.."
if [[ $# == 0 ]]; then
  swift_args=(-c debug)
  version=0.0.0
  identifier=ai.supraluminal.sonny.mac.restored
  cargo build --locked -p sonny -p agent-runtime --bins
  target=$(cargo metadata --offline --no-deps --format-version 1 | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')
  helper="$target/debug/sonny"
  agent="$target/debug/agent"
elif [[ $# -ge 4 && $1 == --release ]]; then
  version=$2
  identifier=ai.supraluminal.sonny.mac
  helper=$3
  agent=$4
  shift 4
  # Homebrew supplies its standard release flags inside its build sandbox.
  swift_args=(-c release)
  if [[ $# -gt 0 ]]; then swift_args=("$@"); fi
  if [[ ! $version =~ ^[0-9]+[.][0-9]+[.][0-9]+$ ]] ||
     ! grep -Fxq "version = \"$version\"" sonny/Cargo.toml ||
     [[ $("$helper" --version) != "sonny $version" ]]; then
    echo "Expected source and Sonny helper for $version. Upgrade lydakis/agent/sonny first." >&2
    exit 1
  fi
else
  echo "Usage: $0 [--release VERSION SONNY_BINARY AGENT_BINARY]" >&2
  exit 1
fi
[[ $agent = /* && -x $agent ]] || { echo "Expected an absolute path to Agent" >&2; exit 1; }
helper="$(cd "$(dirname "$helper")" && pwd)/$(basename "$helper")"
app="$PWD/.local/Sonny.app"
cd sonny/mac
# SwiftUI's macros (@State, from the macOS 27 SDK on) run as a plugin only
# Xcode ships. With the Command Line Tools alone, build against their
# macOS 26 SDK, whose SwiftUI needs none.
developer=${DEVELOPER_DIR:-$(xcode-select -p)}
sdks=$(dirname "$(xcrun --sdk macosx --show-sdk-path)")
sdk_version=$(xcrun --sdk macosx --show-sdk-version)
if (( ${sdk_version%%.*} >= 27 )) &&
   [[ ! -e $developer/Platforms/MacOSX.platform/Developer/usr/lib/swift/host/plugins/libSwiftUIMacros.dylib ]]; then
  sdk=$(find "$sdks" -maxdepth 1 -name 'MacOSX26*.sdk' | sort -V | tail -n 1 || true)
  if [[ -z $sdk ]]; then
    echo "Building Sonny for macOS needs Xcode 26 or later, or the Command Line Tools with the macOS 26 SDK." >&2
    exit 1
  fi
  export SDKROOT=$sdk
fi
# SwiftPM links with --sysroot, which leaves the SDK version out of the
# binary, and AppKit then gives the window its pre-Tahoe look. -isysroot
# records it.
sysroot=(-Xswiftc -Xclang-linker -Xswiftc -isysroot -Xswiftc -Xclang-linker -Xswiftc "${SDKROOT:-$(xcrun --sdk macosx --show-sdk-path)}")
swift build "${swift_args[@]}" "${sysroot[@]}"
bin=$(swift build "${swift_args[@]}" "${sysroot[@]}" --show-bin-path)
mkdir -p "$app/Contents/MacOS" "$app/Contents/Helpers"
mkdir -p "$app/Contents/Resources"
swift -swift-version 6 Portrait.swift .build
iconutil -c icns .build/Sonny.iconset -o "$app/Contents/Resources/Sonny.icns"
printf '%s' "$agent" > "$app/Contents/Resources/AgentPath"
cp .build/Portrait.png "$app/Contents/Resources/"
install -m755 "$bin/Sonny" "$app/Contents/MacOS/Sonny"
install -m755 "$helper" "$app/Contents/Helpers/sonny"
strip -S "$app/Contents/Helpers/sonny"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIconFile</key><string>Sonny</string>
<key>CFBundleName</key><string>Sonny</string>
<key>CFBundleExecutable</key><string>Sonny</string>
<key>CFBundleIdentifier</key><string>$identifier</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$version</string>
<key>CFBundleVersion</key><string>$version</string>
<key>LSMinimumSystemVersion</key><string>15.0</string>
</dict></plist>
PLIST
codesign --force --sign - "$app/Contents/Helpers/sonny"
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"
echo "$app"
