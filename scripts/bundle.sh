#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
DIST_DIR="$ROOT_DIR/dist"
APP_DIR="$DIST_DIR/FeatherBar.app"
VERSION="0.1.0"

cd "$ROOT_DIR"
echo "==> Building FeatherBar (release)..."
cargo build --release

rm -rf "$DIST_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$ROOT_DIR/target/release/feather-bar" "$APP_DIR/Contents/MacOS/feather-bar"
chmod +x "$APP_DIR/Contents/MacOS/feather-bar"

ICON_PLIST=""
if [ -f "$ROOT_DIR/assets/FeatherBar.icns" ]; then
  cp "$ROOT_DIR/assets/FeatherBar.icns" "$APP_DIR/Contents/Resources/FeatherBar.icns"
  ICON_PLIST='  <key>CFBundleIconFile</key>
  <string>FeatherBar</string>'
fi

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>feather-bar</string>
  <key>CFBundleIdentifier</key>
  <string>com.takyone.feather-bar</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>FeatherBar</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>26.0</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
${ICON_PLIST}
</dict>
</plist>
EOF

SIGN_ID="${CODESIGN_IDENTITY:-}"
if [ -z "$SIGN_ID" ]; then
  SIGN_ID="$(security find-identity -v -p codesigning 2>/dev/null | awk -F'"' '/Apple Development/{print $2; exit}' || true)"
fi
if [ -z "$SIGN_ID" ]; then
  SIGN_ID="-"
fi

codesign --force --deep --sign "$SIGN_ID" "$APP_DIR" >/dev/null 2>&1 || codesign --force --deep --sign - "$APP_DIR" >/dev/null 2>&1 || true
echo "  ✓ Created $APP_DIR (signed: $SIGN_ID)"
