#!/usr/bin/env sh
# TermBridge one-line installer for Linux (x86_64) and macOS (Apple Silicon)
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.sh | sh
#   TERMBRIDGE_VERSION=v0.3.4 curl -fsSL https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.sh | sh
set -eu

REPO="summerxzp/TermBridge"
INSTALL_ROOT="${TERMBRIDGE_INSTALL_DIR:-$HOME/.local/lib/termbridge}"
BIN_DIR="${TERMBRIDGE_BIN_DIR:-$HOME/.local/bin}"

log() { printf '%s\n' "$*"; }
err() { printf 'Error: %s\n' "$*" >&2; exit 1; }

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || err "Required command not found: $1"
}

detect_asset() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os:$arch" in
    Linux:x86_64|Linux:amd64)      printf 'termbridge-linux-x86_64.tar.gz' ;;
    Linux:aarch64|Linux:arm64)
      err "Prebuilt host binaries for Linux ARM64 are not published yet. Please build from source: https://github.com/$REPO#build-from-source"
      ;;
    Darwin:arm64|Darwin:aarch64)   printf 'termbridge-macos-arm64.tar.gz' ;;
    Darwin:x86_64)
      err "Prebuilt binaries for Intel macOS (x86_64) are not published yet. Please build from source: https://github.com/$REPO#build-from-source"
      ;;
    *)
      err "Unsupported platform: $os/$arch"
      ;;
  esac
}

verify_sha256() {
  archive="$1"
  sha_file="$2"
  expected="$(awk '{print $1}' "$sha_file")"
  [ -n "$expected" ] || err "Empty checksum file: $sha_file"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$archive" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$archive" | awk '{print $1}')"
  else
    log "Warning: neither sha256sum nor shasum found; skipping checksum verification."
    return 0
  fi
  [ "$expected" = "$actual" ] || err "SHA256 mismatch for $archive (expected $expected, got $actual)"
}

main() {
  need_cmd curl
  need_cmd tar

  asset="$(detect_asset)"
  version="${TERMBRIDGE_VERSION:-latest}"

  if [ "$version" = "latest" ]; then
    base_url="https://github.com/$REPO/releases/latest/download"
  else
    case "$version" in
      v*) ;;
      *)  version="v$version" ;;
    esac
    base_url="https://github.com/$REPO/releases/download/$version"
  fi

  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "$tmp_dir"' EXIT INT TERM

  log "Downloading $asset ($version)..."
  curl -fsSL "$base_url/$asset" -o "$tmp_dir/$asset"
  curl -fsSL "$base_url/$asset.sha256" -o "$tmp_dir/$asset.sha256"
  verify_sha256 "$tmp_dir/$asset" "$tmp_dir/$asset.sha256"

  # Atomic stage + swap to keep trio binaries and resources/agentd strictly in sync
  stage_dir="$tmp_dir/extract"
  mkdir -p "$stage_dir"
  tar -xzf "$tmp_dir/$asset" -C "$stage_dir"
  chmod +x "$stage_dir/termbridge" "$stage_dir/termbridge-mcp" "$stage_dir/termbridge-auth-helper"

  mkdir -p "$(dirname "$INSTALL_ROOT")" "$BIN_DIR"
  rm -rf "${INSTALL_ROOT}.old"
  if [ -d "$INSTALL_ROOT" ]; then
    mv "$INSTALL_ROOT" "${INSTALL_ROOT}.old"
  fi
  mv "$stage_dir" "$INSTALL_ROOT"
  rm -rf "${INSTALL_ROOT}.old"

  ln -sf "$INSTALL_ROOT/termbridge" "$BIN_DIR/termbridge"
  ln -sf "$INSTALL_ROOT/termbridge-mcp" "$BIN_DIR/termbridge-mcp"

  log ""
  log "✓ TermBridge installed to $INSTALL_ROOT"
  log "✓ Linked commands in $BIN_DIR: termbridge, termbridge-mcp"

  case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *)
      log ""
      log "Note: $BIN_DIR is not in your PATH. Add this to your shell profile (~/.bashrc or ~/.zshrc):"
      log "  export PATH=\"$BIN_DIR:\$PATH\""
      ;;
  esac

  log ""
  log "Next steps:"
  log "  1. Verify setup:  $BIN_DIR/termbridge doctor"
  log "  2. Install skill: $BIN_DIR/termbridge skill install"
  log "  3. Register MCP:  claude mcp add termbridge -- $BIN_DIR/termbridge-mcp"
}

main "$@"
