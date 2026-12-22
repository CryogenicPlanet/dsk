#!/bin/bash
# Installs the latest dsk release: curl -fsSL https://dsk.clanking.cryo.wtf/install | bash
# It downloads one binary from GitHub releases, checks its SHA-256 and puts it in ~/.local/bin, or in
# $DSK_INSTALL_DIR if you set it. It needs no sudo.
set -euo pipefail

# Wrapped in a function so that a download cut short runs nothing.
main() {
  local base="https://github.com/CryogenicPlanet/dsk/releases/latest/download"
  local dir="${DSK_INSTALL_DIR:-$HOME/.local/bin}"
  fail() { printf '%s\n' "$*" >&2; exit 1; }

  [ "$(uname -s)" = Darwin ] || fail "dsk works only on macOS."

  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT

  echo "Downloading dsk…"
  curl -fsSL -o "$work/dsk" "$base/dsk-macos" || fail "The download failed, so nothing was installed."
  curl -fsSL -o "$work/dsk.sha256" "$base/dsk-macos.sha256" || fail "The download failed, so nothing was installed."
  local expected actual
  expected="$(awk '{print $1}' "$work/dsk.sha256")"
  actual="$(shasum -a 256 "$work/dsk" | awk '{print $1}')"
  [ -n "$expected" ] && [ "$expected" = "$actual" ] || fail "The download doesn't match its checksum, so nothing was installed."

  chmod +x "$work/dsk"
  "$work/dsk" --version >/dev/null || fail "dsk doesn't run on this Mac, so nothing was installed."
  mkdir -p "$dir"
  mv -f "$work/dsk" "$dir/dsk"
  # An older background process would keep answering; the next command starts the new one.
  "$dir/dsk" stop >/dev/null 2>&1 || true

  echo "Installed $("$dir/dsk" --version) in $dir."
  local found
  found="$(command -v dsk || true)"
  if [ -z "$found" ]; then
    echo "$dir isn't on your PATH. Add this line to ~/.zshrc, then open a new terminal:"
    echo "  export PATH=\"$dir:\$PATH\""
  elif [ "$found" != "$dir/dsk" ]; then
    echo "Another dsk at $found comes first on your PATH."
  fi
  echo "Try it: dsk"
  echo "The first run reads the whole disk, which takes a minute or so. After that, answers are instant."
}

main
