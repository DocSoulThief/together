#!/usr/bin/env bash
# Build and bundle MacInputBridge.app on macOS 14.2+ (Apple Silicon or Intel).
# Optional: set CODESIGN_IDENTITY="Your Cert Name" to preserve Accessibility permission across rebuilds.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_PATH="${APP_PATH:-/Applications/MacInputBridge.app}"
SIGN_ID="${CODESIGN_IDENTITY:--}"

mkdir -p "$APP_PATH/Contents/MacOS"

clang -O2 -Wall -Wextra -fobjc-arc -mmacosx-version-min=14.2 \
  "$SCRIPT_DIR/mac_input_peer.m" \
  -framework Cocoa -framework Foundation -framework ApplicationServices -framework Carbon \
  -o "$APP_PATH/Contents/MacOS/MacInputBridge"

cat <<'EOF' > "$APP_PATH/Contents/Info.plist"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>MacInputBridge</string>
    <key>CFBundleIdentifier</key>
    <string>org.together.macinputbridge</string>
    <key>CFBundleName</key>
    <string>MacInputBridge</string>
    <key>CFBundleVersion</key>
    <string>3.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>Together uses encrypted local UDP on your LAN for ultra-low-latency (2-4ms) wireless keyboard and mouse sharing.</string>
</dict>
</plist>
EOF

codesign --force --deep --sign "$SIGN_ID" "$APP_PATH"
codesign --verify -v "$APP_PATH"
echo "Built and signed: $APP_PATH"
