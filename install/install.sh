#!/usr/bin/env bash
set -euo pipefail

# Install heliosdb-codekb-mcp into ~/.local/bin by default.
#
# Published release assets cover Linux x86_64 (glibc and portable manylinux_2_28 fallback),
# Linux aarch64, macOS Apple Silicon (aarch64), and macOS x86_64.
# Fetches the latest GitHub release prebuilt binary first (set
# HELIOS_CODEKB_VERSION=vX.Y.Z to pin a release tag), falling back to
# `cargo install --locked` when no compatible prebuilt binary is available.

VERSION="${HELIOS_CODEKB_VERSION:-}"
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
REPO="HeliosDatabase/HeliosDB-CodeKB-MCP"
BIN="$BIN_DIR/heliosdb-codekb-mcp"

mkdir -p "$BIN_DIR"

os="$(uname -s)"
arch="$(uname -m)"
asset=""
fallback_asset=""
case "$os:$arch" in
  Linux:x86_64)
    asset="heliosdb-codekb-mcp-linux-x86_64"
    fallback_asset="heliosdb-codekb-mcp-linux-x86_64-manylinux_2_28"
    ;;
  Linux:aarch64|Linux:arm64)
    asset="heliosdb-codekb-mcp-linux-aarch64"
    ;;
  Darwin:arm64|Darwin:aarch64)
    asset="heliosdb-codekb-mcp-macos-aarch64"
    ;;
  Darwin:x86_64)
    asset="heliosdb-codekb-mcp-macos-x86_64"
    ;;
esac

verify_sha256() {
  local bin_file="$1"
  local sha_file="$2"
  local expected actual
  expected="$(awk '{print $1}' "$sha_file")"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$bin_file" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$bin_file" | awk '{print $1}')"
  fi
  [ -n "$expected" ] && [ "$expected" = "$actual" ]
}

try_download_asset() {
  local tag="$1"
  local name="$2"
  local dest="$3"
  local base="https://github.com/$REPO/releases/download/$tag"
  local tmp
  tmp="$(mktemp)"
  if ! curl -fsSL "$base/$name" -o "$tmp"; then
    rm -f "$tmp" "$tmp.sha256"
    return 1
  fi
  if curl -fsSL "$base/$name.sha256" -o "$tmp.sha256"; then
    if ! verify_sha256 "$tmp" "$tmp.sha256"; then
      echo "sha256 verification failed for $name" >&2
      rm -f "$tmp" "$tmp.sha256"
      return 1
    fi
  fi
  rm -f "$tmp.sha256"
  install -m 0755 "$tmp" "$dest"
  rm -f "$tmp"
  return 0
}

if [ -z "$VERSION" ] && [ -n "$asset" ] && command -v curl >/dev/null 2>&1; then
  VERSION="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" \
    | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1 || true)"
fi

installed=0
if [ -n "$VERSION" ] && [ -n "$asset" ] && command -v curl >/dev/null 2>&1; then
  echo "downloading $REPO $VERSION ($asset)"
  if try_download_asset "$VERSION" "$asset" "$BIN"; then
    if "$BIN" --version >/dev/null 2>&1; then
      installed=1
    elif [ -n "$fallback_asset" ]; then
      echo "primary binary cannot execute on this host libc; trying $fallback_asset..." >&2
      if try_download_asset "$VERSION" "$fallback_asset" "$BIN" && "$BIN" --version >/dev/null 2>&1; then
        echo "installed portable manylinux_2_28 build (built without in-process ONNX code-embed)." >&2
        installed=1
      fi
    fi
  fi
fi

if [ "$installed" -eq 0 ]; then
  command -v cargo >/dev/null 2>&1 || {
    echo "error: prebuilt install failed and cargo is not available on PATH" >&2
    exit 1
  }
  cargo_feature_args=""
  if [ "$os:$arch" = "Darwin:x86_64" ]; then
    echo "note: macOS x86_64 omits in-process ONNX code-embed (ort-sys lacks x86_64-apple-darwin prebuilts); building with --no-default-features --features native-binary-docs,wrappers-semantic" >&2
    cargo_feature_args="--no-default-features --features native-binary-docs,wrappers-semantic"
  fi
  if [ -n "$VERSION" ]; then
    crate_version="${VERSION#v}"
    echo "installing heliosdb-codekb-mcp $crate_version from crates.io"
    # shellcheck disable=SC2086
    cargo install heliosdb-codekb-mcp --locked --version "$crate_version" $cargo_feature_args --root "$PREFIX"
  else
    echo "installing latest heliosdb-codekb-mcp from crates.io"
    # shellcheck disable=SC2086
    cargo install heliosdb-codekb-mcp --locked $cargo_feature_args --root "$PREFIX"
  fi
fi

echo "installed $BIN"
"$BIN" --help >/dev/null
