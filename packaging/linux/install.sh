#!/bin/sh
# Installs YTMusic Standalone for the current user (no root needed).
set -e
cd "$(dirname "$0")"
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications" "$HOME/.local/share/icons/hicolor/256x256/apps"
install -m 755 ytmusic-standalone "$HOME/.local/bin/ytmusic-standalone"
install -m 644 ytmusic-standalone.png "$HOME/.local/share/icons/hicolor/256x256/apps/ytmusic-standalone.png"
sed "s|^Exec=.*|Exec=$HOME/.local/bin/ytmusic-standalone|" ytmusic-standalone.desktop > "$HOME/.local/share/applications/ytmusic-standalone.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$HOME/.local/share/applications" || true
echo "Installed. Find \"YTMusic Standalone\" in your app menu."
