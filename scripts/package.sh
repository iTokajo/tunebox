#!/bin/sh
# Packages betas into dist/: macOS app zip, Windows zip, Linux tar.gz.
# Run scripts/bundle-macos.sh and scripts/build-docker.sh first.
set -e
cd "$(dirname "$0")/.."
V=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
TAG="${V}-beta"
rm -rf dist && mkdir -p dist/stage
# macOS
ditto -c -k --keepParent "target/release/Tunebox.app" "dist/Tunebox-$TAG-macos-arm64.zip"
# Windows
W=dist/stage/Tunebox-$TAG-windows-x64
mkdir -p "$W"
cp target/docker/x86_64-pc-windows-gnu/release/tunebox.exe "$W/Tunebox.exe"
cp packaging/README-beta.txt "$W/README.txt"
(cd dist/stage && zip -qr "../Tunebox-$TAG-windows-x64.zip" "$(basename "$W")")
# Linux
L=dist/stage/Tunebox-$TAG-linux-x86_64
mkdir -p "$L"
cp target/docker/x86_64-unknown-linux-gnu/release/tunebox "$L/tunebox"
cp assets/icon/icon-256.png "$L/tunebox.png"
cp packaging/linux/tunebox.desktop packaging/linux/install.sh "$L/"
cp packaging/README-beta.txt "$L/README.txt"
tar -C dist/stage -czf "dist/Tunebox-$TAG-linux-x86_64.tar.gz" "$(basename "$L")"
rm -rf dist/stage
ls -la dist
