#!/bin/sh
set -eu

REPO="${SERVEGIT_RELEASES:-siy/servegit}" # the GitHub repository with the releases
VERSION="${SERVEGIT_VERSION:-latest}"

if [ -n "${SERVEGIT_INSTALL_DIR:-}" ]; then
  INSTALL_DIR="$SERVEGIT_INSTALL_DIR"
elif [ "$(id -u)" -eq 0 ]; then
  INSTALL_DIR="/usr/local/bin"
else
  INSTALL_DIR="${HOME}/.local/bin"
fi

say() {
  printf 'servegit-install: %s\n' "$*"
}

err() {
  printf 'servegit-install: error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || err "required command not found: $1"
}

need_cmd curl
need_cmd tar
need_cmd uname
need_cmd mktemp

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)  OS_TARGET="unknown-linux-musl" ;;
  Darwin) OS_TARGET="apple-darwin" ;;
  *)      err "unsupported OS: $OS (supported: Linux, Darwin)" ;;
esac

case "$ARCH" in
  x86_64|amd64)  ARCH_TARGET="x86_64" ;;
  aarch64|arm64) ARCH_TARGET="aarch64" ;;
  *)             err "unsupported architecture: $ARCH (supported: x86_64, aarch64/arm64)" ;;
esac

TARGET="${ARCH_TARGET}-${OS_TARGET}"

if [ "$VERSION" = "latest" ]; then
  say "resolving latest release for ${REPO}..."
  TAG="$(
    curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
      | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
      | head -n 1
  )"
  [ -n "$TAG" ] || err "could not determine latest release tag from GitHub (no published release yet?)"
else
  case "$VERSION" in
    v*) TAG="$VERSION" ;;
    *)  TAG="v${VERSION}" ;;
  esac
fi

ARCHIVE="servegit-${TAG}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"

TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

say "downloading ${ARCHIVE} (${TAG})..."
curl -fsSL -o "${TMPDIR}/${ARCHIVE}" "${BASE_URL}/${ARCHIVE}"
curl -fsSL -o "${TMPDIR}/SHA256SUMS.txt" "${BASE_URL}/SHA256SUMS.txt"

EXPECTED_SHA="$(awk -v f="$ARCHIVE" '$2 == f { print $1; exit }' "${TMPDIR}/SHA256SUMS.txt")"
[ -n "$EXPECTED_SHA" ] || err "checksum entry for ${ARCHIVE} not found in SHA256SUMS.txt"

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL_SHA="$(sha256sum "${TMPDIR}/${ARCHIVE}" | awk '{ print $1 }')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL_SHA="$(shasum -a 256 "${TMPDIR}/${ARCHIVE}" | awk '{ print $1 }')"
else
  err "neither sha256sum nor shasum found to verify download checksum"
fi

[ "$ACTUAL_SHA" = "$EXPECTED_SHA" ] || err "SHA-256 mismatch for ${ARCHIVE} (expected ${EXPECTED_SHA}, got ${ACTUAL_SHA})"
say "checksum verified (${ACTUAL_SHA})"

tar -xzf "${TMPDIR}/${ARCHIVE}" -C "$TMPDIR"
PKG_DIR="${TMPDIR}/servegit-${TAG}-${TARGET}"

mkdir -p "$INSTALL_DIR"
install -m 0755 "${PKG_DIR}/servegitd" "${INSTALL_DIR}/servegitd"
install -m 0755 "${PKG_DIR}/sg" "${INSTALL_DIR}/sg"

say "installed servegitd and sg (${TAG}) into ${INSTALL_DIR}"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    say "note: ${INSTALL_DIR} is not in your PATH. Add it with:"
    printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
    ;;
esac
