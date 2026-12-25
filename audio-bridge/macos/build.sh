#!/usr/bin/env bash
# Build and bundle MacAudioBridge.app on macOS 14.2+ (Apple Silicon or Intel).
# Optional: set CODESIGN_IDENTITY="Your Cert Name" to keep macOS audio capture permission across rebuilds.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_PATH="${APP_PATH:-/Applications/MacAudioBridge.app}"
SIGN_ID="${CODESIGN_IDENTITY:--}"

mkdir -p "$APP_PATH/Contents/MacOS"

clang -O2 -Wall -Wextra -fobjc-arc -mmacosx-version-min=14.2 \
  "$SCRIPT_DIR/mac_audio_tx.m" \
  -framework Cocoa -framework Foundation -framework CoreAudio -framework AudioToolbox \
  -o "$APP_PATH/Contents/MacOS/MacAudioBridge"

cat <<'EOF' > "$APP_PATH/Contents/Info.plist"
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>MacAudioBridge</string>
    <key>CFBundleIdentifier</key>
    <string>org.together.macaudiobridge</string>
    <key>CFBundleName</key>
    <string>MacAudioBridge</string>
    <key>CFBundleVersion</key>
    <string>1.1</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSAudioCaptureUsageDescription</key>
    <string>MacAudioBridge captures system audio to stream lossless 48kHz stereo PCM to Windows while keeping Mac local audio unmuted by default.</string>
</dict>
</plist>
EOF

codesign --force --deep --sign "$SIGN_ID" "$APP_PATH"
codesign --verify -v "$APP_PATH"
echo "Built and signed: $APP_PATH"
