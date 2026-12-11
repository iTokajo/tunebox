#!/bin/sh
# Wraps the release binary in a minimal macOS .app bundle.
set -e
cd "$(dirname "$0")/.."
cargo build --release
APP=target/release/"Tunebox.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp assets/icon/icon.icns "$APP/Contents/Resources/icon.icns"
cp target/release/tunebox "$APP/Contents/MacOS/tunebox"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Tunebox</string>
  <key>CFBundleDisplayName</key><string>Tunebox</string>
  <key>CFBundleIdentifier</key><string>dev.tunebox</string>
  <key>CFBundleExecutable</key><string>tunebox</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.music</string>
</dict></plist>
PLIST
echo "Built $APP"
