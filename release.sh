#!/bin/bash
# Publishes the version in Cargo.toml as a GitHub release, with one binary for Apple Silicon and Intel.
set -euo pipefail
cd "$(dirname "$0")"
version="v$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[ -z "$(git status --porcelain)" ] || { echo "Commit your changes first."; exit 1; }
[ "$(git rev-parse HEAD)" = "$(git rev-parse '@{u}')" ] || { echo "Push first."; exit 1; }

cargo test --release --locked
cargo build --release --locked --target aarch64-apple-darwin
cargo build --release --locked --target x86_64-apple-darwin
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT
lipo -create -output "$out/dsk-macos" target/{aarch64,x86_64}-apple-darwin/release/dsk
codesign --force --sign - "$out/dsk-macos"
(cd "$out" && shasum -a 256 dsk-macos > dsk-macos.sha256)
gh release create "$version" "$out/dsk-macos" "$out/dsk-macos.sha256" --title "$version" --generate-notes --target "$(git rev-parse HEAD)"
