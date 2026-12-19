#!/bin/sh
# Installs Nixxa on macOS or Linux from its GitHub release (D-187):
#   curl -fsSL https://github.com/Sahildhillon0/nixxa-harness/releases/latest/download/install.sh | sh
# Downloads the archive for this OS and CPU, checks it against the release's SHA256SUMS, and puts
# nixxa (and its sandbox daemons) in ~/.local/bin, or NIXXA_INSTALL_DIR. NIXXA_VERSION picks a
# release (e.g. 0.1.0); the latest by default. NIXXA_RELEASES_URL replaces
# https://github.com/Sahildhillon0/nixxa-harness/releases (a mirror, or a test server; it then needs
# NIXXA_VERSION). Needs curl or wget, tar, and sha256sum or shasum.
set -eu

repo="Sahildhillon0/nixxa-harness"
dir="${NIXXA_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf 'nixxa: %s\n' "$*"; }
fail() { printf 'nixxa: %s\n' "$*" >&2; exit 1; }

fetch() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -q "$1" -O "$2"
  else
    fail "needs curl or wget"
  fi
}

os="$(uname -s)"
cpu="$(uname -m)"
case "$cpu" in
  x86_64 | amd64) cpu=x86_64 ;;
  arm64 | aarch64) cpu=aarch64 ;;
  *) fail "no build for this CPU ($cpu)" ;;
esac
case "$os" in
  Linux) target="$cpu-unknown-linux-gnu" ;;
  Darwin) target="$cpu-apple-darwin" ;;
  *) fail "this script is for macOS and Linux; on Windows use install.ps1" ;;
esac

if [ -n "${NIXXA_VERSION:-}" ]; then
  version="${NIXXA_VERSION#v}"
else
  tmp_latest="$(mktemp)"
  fetch "https://api.github.com/repos/$repo/releases/latest" "$tmp_latest"
  version="$(sed -n 's/.*"tag_name": *"v\{0,1\}\([^"]*\)".*/\1/p' "$tmp_latest" | head -n 1)"
  rm -f "$tmp_latest"
  [ -n "$version" ] || fail "couldn't find the latest release"
fi

name="nixxa-$version-$target"
base="${NIXXA_RELEASES_URL:-https://github.com/$repo/releases}/download/v$version"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

say "downloading $name"
fetch "$base/$name.tar.gz" "$work/$name.tar.gz"
fetch "$base/SHA256SUMS" "$work/SHA256SUMS"

want="$(awk -v f="$name.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "$work/SHA256SUMS")"
[ -n "$want" ] || fail "SHA256SUMS has no line for $name.tar.gz"
if command -v sha256sum >/dev/null 2>&1; then
  got="$(sha256sum "$work/$name.tar.gz" | awk '{ print $1 }')"
else
  got="$(shasum -a 256 "$work/$name.tar.gz" | awk '{ print $1 }')"
fi
[ "$want" = "$got" ] || fail "the download's checksum doesn't match SHA256SUMS: not installing it"

tar -xzf "$work/$name.tar.gz" -C "$work"
mkdir -p "$dir"
for file in nixxa nixxa-sandboxd nixxa-sandboxd-static; do
  if [ -f "$work/$name/$file" ]; then
    cp "$work/$name/$file" "$dir/$file.new"
    chmod 755 "$dir/$file.new"
    mv -f "$dir/$file.new" "$dir/$file"
  fi
done
say "installed nixxa $version in $dir"

case ":$PATH:" in
  *":$dir:"*) ;;
  *) say "$dir isn't on your PATH: add it (for example to ~/.profile) with: export PATH=\"$dir:\$PATH\"" ;;
esac
if [ "$os" = Linux ] && ! command -v bwrap >/dev/null 2>&1; then
  say "the sandbox needs bubblewrap: apt install bubblewrap, pacman -S bubblewrap or dnf install bubblewrap"
fi
if [ "$os" = Darwin ]; then
  say "the sandbox runs in Docker Desktop or Podman (with debian:bookworm-slim pulled)"
fi
say "run 'nixxa doctor' to check the setup, then 'nixxa' in a project folder"
