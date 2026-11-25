#!/usr/bin/env bash
# Builds and signs the Rust/Tauri app: target/release/bundle/macos/Tweakie.app.
# `--install` also copies it to /Applications (replacing an older copy).
# Needs the Tauri CLI: cargo install tauri-cli --version "^2" --locked
set -euo pipefail
cd "$(dirname "$0")/.."

(cd src/ui && cargo tauri build --bundles app 2>&1 | tail -5)
APP=target/release/bundle/macos/Tweakie.app

# Localized system-prompt text. `bundler.macOS.files` in tauri.conf.json places it too; copying
# here keeps the folder present even when the bundle is built without that step.
mkdir -p "$APP/Contents/Resources/zh-Hans.lproj"
cp src/ui/zh-Hans.lproj/InfoPlist.strings "$APP/Contents/Resources/zh-Hans.lproj/InfoPlist.strings"

# macOS ties privacy grants to the signature; a stable certificate keeps them across rebuilds
# (see "Tweakie Dev" in the README). Ad-hoc signatures change every build.
SIGN_ID="${TWEAKIE_SIGN_IDENTITY:-Tweakie Dev}"
if security find-identity -p codesigning | grep -q "\"$SIGN_ID\""; then
    codesign --force --deep --sign "$SIGN_ID" "$APP"
else
    echo "warning: no \"$SIGN_ID\" certificate; ad-hoc signing (permissions reset on every rebuild)"
    codesign --force --deep --sign - "$APP"
fi
echo "Built $APP"

if [[ "${1:-}" == "--install" ]]; then
    osascript -e 'quit app id "app.tweakie"' 2>/dev/null || true
    rm -rf /Applications/Tweakie.app
    cp -R "$APP" /Applications/
    echo "Installed /Applications/Tweakie.app"
fi
