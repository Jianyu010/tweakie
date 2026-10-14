#!/usr/bin/env bash
# Builds build/Tweakie.app. macOS ties privacy permissions (Screen Recording,
# Accessibility, Automation) to an app bundle, so run the bundle, not `swift run`.
set -euo pipefail
cd "$(dirname "$0")/.."

# SwiftUI macros need full Xcode, not just the Command Line Tools.
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"

CONFIG="${1:-debug}"
swift build -c "$CONFIG"
BIN="$(swift build -c "$CONFIG" --show-bin-path)/Tweakie"

APP=build/Tweakie.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "$BIN" "$APP/Contents/MacOS/Tweakie"

cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>app.tweakie</string>
    <key>CFBundleName</key><string>Tweakie</string>
    <key>CFBundleExecutable</key><string>Tweakie</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.1.0</string>
    <key>CFBundleVersion</key><string>1</string>
    <key>LSMinimumSystemVersion</key><string>14.0</string>
    <key>LSUIElement</key><true/>
    <key>NSAppleEventsUsageDescription</key>
    <string>Tweakie reads the current page URL from your browser so your agent can open it directly.</string>
</dict>
</plist>
PLIST

# macOS ties privacy grants to the signature. With a stable certificate the grants
# survive rebuilds; ad-hoc signatures change every build, so grants get lost.
# Create one in Keychain Access › Certificate Assistant › Create a Certificate…
# (name "Tweakie Dev", Self Signed Root, Code Signing).
SIGN_ID="${TWEAKIE_SIGN_IDENTITY:-Tweakie Dev}"
if security find-identity -p codesigning | grep -q "\"$SIGN_ID\""; then
    codesign --force --sign "$SIGN_ID" "$APP"
else
    echo "warning: no \"$SIGN_ID\" certificate; ad-hoc signing (permissions reset on every rebuild)"
    codesign --force --sign - "$APP"
fi
echo "Built $APP"
