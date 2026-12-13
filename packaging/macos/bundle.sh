#!/usr/bin/env bash
# Build a minimal Qdit.app bundle with the app icon.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
APP="$ROOT/dist/Qdit.app"
cargo build --release --manifest-path "$ROOT/Cargo.toml"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$ROOT/target/release/qdit" "$APP/Contents/MacOS/qdit"
cp "$ROOT/packaging/macos/Info.plist" "$APP/Contents/Info.plist"
cp "$ROOT/assets/icon.icns" "$APP/Contents/Resources/icon.icns"
cp "$ROOT/LICENSE" "$APP/Contents/Resources/LICENSE"
cp "$ROOT/THIRD-PARTY-LICENSES.txt" "$APP/Contents/Resources/THIRD-PARTY-LICENSES.txt"
codesign --force --deep -s - "$APP" 2>/dev/null || true
echo "built $APP"
