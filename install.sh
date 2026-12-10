#!/bin/sh
# Install the latest webcam-mcp universal macOS binary from GitHub Releases.
#
#   curl -fsSL https://raw.githubusercontent.com/marcinobel/webcam-mcp/main/install.sh | sh
#
# Environment:
#   WEBCAM_MCP_REPO     GitHub owner/repo (default: marcinobel/webcam-mcp)
#   WEBCAM_MCP_VERSION  tag to install, e.g. v0.1.0 (default: latest)
#   WEBCAM_MCP_PREFIX   install directory (default: $HOME/.local/bin)
#   WEBCAM_MCP_BASE_URL override the download base (local testing)
set -eu

REPO="${WEBCAM_MCP_REPO:-marcinobel/webcam-mcp}"
VERSION="${WEBCAM_MCP_VERSION:-latest}"
PREFIX="${WEBCAM_MCP_PREFIX:-$HOME/.local/bin}"

fail() {
    echo "webcam-mcp: $*" >&2
    exit 1
}

command -v curl >/dev/null 2>&1 || fail "curl is required"
command -v tar >/dev/null 2>&1 || fail "tar is required"
command -v shasum >/dev/null 2>&1 || fail "shasum is required"

[ "$(uname -s)" = "Darwin" ] || fail "only macOS is supported"
case "$(uname -m)" in
    arm64 | x86_64) ;;
    *) fail "unsupported architecture: $(uname -m)" ;;
esac

if [ "$VERSION" = "latest" ]; then
    VERSION=$(curl -fsSIL -o /dev/null -w '%{url_effective}' \
        "https://github.com/$REPO/releases/latest" | sed 's#.*/tag/##')
    [ -n "$VERSION" ] || fail "could not resolve the latest release of $REPO"
fi
case "$VERSION" in
    v*) ;;
    *) VERSION="v$VERSION" ;;
esac

TARBALL="webcam-mcp-${VERSION}-macos-universal.tar.gz"
BASE="${WEBCAM_MCP_BASE_URL:-https://github.com/$REPO/releases/download/$VERSION}"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

echo "downloading $REPO $VERSION"
curl -fsSL "$BASE/$TARBALL" -o "$TMP/$TARBALL" ||
    fail "no release asset $TARBALL (is $VERSION published?)"
curl -fsSL "$BASE/SHA256SUMS" -o "$TMP/SHA256SUMS" ||
    fail "no SHA256SUMS for $VERSION"

(
    cd "$TMP"
    shasum -a 256 -c SHA256SUMS --ignore-missing
) || fail "checksum verification failed"

tar -xzf "$TMP/$TARBALL" -C "$TMP"
[ -f "$TMP/webcam-mcp" ] || fail "tarball did not contain webcam-mcp"

mkdir -p "$PREFIX"
install -m 0755 "$TMP/webcam-mcp" "$PREFIX/webcam-mcp"
echo "installed $PREFIX/webcam-mcp ($VERSION)"

case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *) echo "note: add $PREFIX to PATH" ;;
esac

cat <<EOF

Add this to your MCP client (Claude Desktop, Qwen Code, ...):

  {"mcpServers":{"webcam":{"command":"$PREFIX/webcam-mcp"}}}

The first capture triggers the macOS camera permission prompt. If you replace
the binary later, macOS may ask again (the release is ad-hoc signed until a
Developer ID signature is added).
EOF
