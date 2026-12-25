#!/bin/bash
# Installs the latest dsk release: curl -fsSL https://dsk.clanking.cryo.wtf/install | bash
# Or the version you name:         curl -fsSL https://dsk.clanking.cryo.wtf/install | bash -s v0.3.2
# It downloads one binary from GitHub releases, checks its SHA-256 and puts it in ~/.local/bin, or in
# $DSK_INSTALL_DIR if you set it. It needs no sudo.
set -euo pipefail

# Wrapped in a function so that a download cut short runs nothing.
main() {
  local releases="https://github.com/CryogenicPlanet/dsk/releases"
  local dir="${DSK_INSTALL_DIR:-$HOME/.local/bin}"
  fail() { printf '%s\n' "$*" >&2; exit 1; }
  [ $# -le 1 ] || fail "It takes one argument at most: the version to install, such as v0.3.2."

  # The Mac binary holds both architectures. The Linux ones are static, so they also run on Alpine.
  local platform file
  platform="$(uname -ms)"
  case "$platform" in
    "Darwin arm64" | "Darwin x86_64") file=dsk-macos ;;
    "Linux x86_64" | "Linux amd64") file=dsk-linux-x86_64 ;;
    "Linux aarch64" | "Linux arm64") file=dsk-linux-aarch64 ;;
    MINGW* | MSYS* | CYGWIN*) fail "There is no dsk for Windows. It does run in WSL: install it from a Linux shell there." ;;
    *) fail "There is no dsk for $platform. It runs on macOS, and on Linux on x86-64 and ARM64." ;;
  esac
  command -v curl >/dev/null || fail "Installing dsk needs curl."
  sha256() { if command -v shasum >/dev/null; then shasum -a 256 "$1"; else sha256sum "$1"; fi; }

  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT

  local base="$releases/latest/download" newest
  [ $# = 0 ] || base="$releases/download/v${1#v}"
  # The latest full release may be from before there was a Linux version. Then take the newest pre-release.
  if [ $# = 0 ] && [[ "$file" = dsk-linux-* ]] && [ "$(curl -sIL -o /dev/null -w '%{http_code}' "$base/$file")" = 404 ]; then
    newest="$(curl -fsSL "https://api.github.com/repos/CryogenicPlanet/dsk/releases?per_page=1" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p')" || newest=""
    [ -n "$newest" ] || fail "Couldn't find a Linux version on GitHub, so nothing was installed."
    echo "dsk for Linux is a pre-release for now: $newest"
    base="$releases/download/$newest"
  fi

  echo "Downloading ${file}…"
  curl -fsSL -o "$work/dsk" "$base/$file" || fail "Couldn't download $base/$file, so nothing was installed."
  curl -fsSL -o "$work/dsk.sha256" "$base/$file.sha256" || fail "The download failed, so nothing was installed."
  local expected actual
  expected="$(awk '{print $1}' "$work/dsk.sha256")"
  actual="$(sha256 "$work/dsk" | awk '{print $1}')"
  [ -n "$expected" ] && [ "$expected" = "$actual" ] || fail "The download doesn't match its checksum, so nothing was installed."

  chmod +x "$work/dsk"
  "$work/dsk" --version >/dev/null || fail "dsk doesn't run on this computer, so nothing was installed."
  mkdir -p "$dir"
  mv -f "$work/dsk" "$dir/dsk"
  # An older background process would keep answering.
  "$dir/dsk" restart >/dev/null 2>&1 || true

  echo "Installed $("$dir/dsk" --version) in $dir."
  local found rc='~/.zshrc'
  case "${SHELL:-}" in */bash) rc='~/.bashrc' ;; esac
  found="$(command -v dsk || true)"
  if [ -z "$found" ]; then
    echo "$dir isn't on your PATH. Add this line to $rc, then open a new terminal:"
    echo "  export PATH=\"$dir:\$PATH\""
  elif [ "$found" != "$dir/dsk" ]; then
    echo "Another dsk at $found comes first on your PATH."
  fi
  echo "Try it: dsk"
  echo "The first run reads the whole disk, which takes a minute or so. After that, answers are instant."
}

main "$@"
