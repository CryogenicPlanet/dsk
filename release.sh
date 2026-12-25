#!/bin/bash
# Publishes the version in Cargo.toml as a GitHub release, with one binary for all Macs and one
# for each kind of Linux machine. Needs both musl targets: rustup target add {x86_64,aarch64}-unknown-linux-musl
set -euo pipefail
cd "$(dirname "$0")"
version="v$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[ -z "$(git status --porcelain)" ] || { echo "Commit your changes first."; exit 1; }
[ "$(git rev-parse HEAD)" = "$(git rev-parse '@{u}')" ] || { echo "Push first."; exit 1; }

cargo test --release --locked
cargo build --release --locked --target aarch64-apple-darwin
cargo build --release --locked --target x86_64-apple-darwin
# Linked statically, so they run on any distribution.
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --release --locked --target x86_64-unknown-linux-musl
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --release --locked --target aarch64-unknown-linux-musl
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT
lipo -create -output "$out/dsk-macos" target/{aarch64,x86_64}-apple-darwin/release/dsk
codesign --force --sign - "$out/dsk-macos"
for arch in x86_64 aarch64; do cp "target/$arch-unknown-linux-musl/release/dsk" "$out/dsk-linux-$arch"; done
(cd "$out" && for f in dsk-*; do shasum -a 256 "$f" > "$f.sha256"; done)
# A version such as 0.4.0-beta.1 is a pre-release: `dsk upgrade` and the installer on a Mac pass it by.
pre=()
[[ "$version" != *-* ]] || pre=(--prerelease)
gh release create "$version" "$out"/dsk-* ${pre[@]+"${pre[@]}"} --title "$version" --generate-notes --target "$(git rev-parse HEAD)"
