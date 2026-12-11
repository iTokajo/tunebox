#!/bin/sh
# Installs Tunebox for the current user (no root needed).
set -e
cd "$(dirname "$0")"
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications" "$HOME/.local/share/icons/hicolor/256x256/apps"
install -m 755 tunebox "$HOME/.local/bin/tunebox"
install -m 644 tunebox.png "$HOME/.local/share/icons/hicolor/256x256/apps/tunebox.png"
sed "s|^Exec=.*|Exec=$HOME/.local/bin/tunebox|" tunebox.desktop > "$HOME/.local/share/applications/tunebox.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$HOME/.local/share/applications" || true
echo "Installed. Find \"Tunebox\" in your app menu."
