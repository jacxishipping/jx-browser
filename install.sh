#!/bin/sh
# install.sh — install the jx-browser binary from a GitHub release.
#
#   curl -fsSL https://raw.githubusercontent.com/jacxishipping/jx-browser/master/install.sh | sh
#   curl -fsSL .../install.sh | sh -s -- --version v0.5.0 --install-dir "$HOME/bin"
#
# The release archive is verified against the release's SHA256SUMS
# before anything is installed; a missing sums file, a missing entry,
# or a checksum mismatch aborts the install (fail closed). No sudo:
# the default install dir is "$HOME/.local/bin".
#
# Environment overrides (flags win over environment):
#   JX_VERSION          release tag to install, e.g. v0.5.0 (default: latest)
#   JX_INSTALL_DIR      directory to install into (default: $HOME/.local/bin)
#   JX_RELEASE_BASE_URL release download base, default
#                       https://github.com/jacxishipping/jx-browser/releases
#                       Assets are fetched from "$BASE/download/<tag>/<asset>"
#                       and latest is resolved from "$BASE/latest".
#                       Intended for mirrors and tests; the checksum check
#                       applies regardless of where bytes come from.
set -eu

REPO_BASE="https://github.com/jacxishipping/jx-browser/releases"
BASE_URL="${JX_RELEASE_BASE_URL:-$REPO_BASE}"
VERSION="${JX_VERSION:-}"
INSTALL_DIR="${JX_INSTALL_DIR:-}"

usage() {
    cat <<'EOF'
Usage: install.sh [--version <tag>] [--install-dir <dir>]

  --version <tag>     release to install, e.g. v0.5.0 (default: latest)
  --install-dir <dir> install directory (default: $HOME/.local/bin)
  -h, --help          show this help

Environment: JX_VERSION, JX_INSTALL_DIR, JX_RELEASE_BASE_URL.
The download is verified against the release SHA256SUMS; any
verification failure aborts before installing.
EOF
}

die() {
    printf 'install.sh: error: %s\n' "$*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
        --version)
            [ $# -ge 2 ] || die "--version needs a value"
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#--version=}"
            shift
            ;;
        --install-dir)
            [ $# -ge 2 ] || die "--install-dir needs a value"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --install-dir=*)
            INSTALL_DIR="${1#--install-dir=}"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1 (try --help)"
            ;;
    esac
done

[ -n "$INSTALL_DIR" ] || INSTALL_DIR="$HOME/.local/bin"

# --- platform -------------------------------------------------------------
os="$(uname -s)"
arch="$(uname -m)"
case "$os/$arch" in
    Linux/x86_64|Linux/amd64)
        TARGET="x86_64-unknown-linux-musl"
        ;;
    Darwin/arm64|Darwin/aarch64)
        TARGET="aarch64-apple-darwin"
        ;;
    Darwin/x86_64)
        TARGET="x86_64-apple-darwin"
        ;;
    MINGW*/*|MSYS*/*|CYGWIN*/*)
        die "Windows detected: use install.ps1 from the repository instead"
        ;;
    *)
        die "unsupported platform: $os/$arch (release binaries: Linux x86_64, macOS arm64/x86_64, Windows x86_64)"
        ;;
esac

# --- downloader -----------------------------------------------------------
if command -v curl >/dev/null 2>&1; then
    download() { curl -fsSL --retry 3 -o "$2" "$1"; }
    # Print the final URL after redirects (for latest-tag resolution).
    final_url() { curl -fsSLI -o /dev/null -w '%{url_effective}' "$1"; }
elif command -v wget >/dev/null 2>&1; then
    download() { wget -q -O "$2" "$1"; }
    final_url() {
        # wget has no url_effective; parse the last Location header.
        wget -q -S --max-redirect=0 -O /dev/null "$1" 2>&1 \
            | sed -n 's/^[[:space:]]*[Ll]ocation:[[:space:]]*//p' \
            | tail -n 1 | tr -d '\r'
    }
else
    die "need curl or wget to download the release"
fi

# --- resolve version ------------------------------------------------------
if [ -n "$VERSION" ]; then
    case "$VERSION" in
        v*) TAG="$VERSION" ;;
        *) TAG="v$VERSION" ;;
    esac
else
    latest_url="$(final_url "$BASE_URL/latest")" \
        || die "could not resolve the latest release from $BASE_URL/latest"
    # .../releases/tag/vX.Y.Z
    TAG="${latest_url##*/}"
    case "$TAG" in
        v[0-9]*) ;;
        *) die "could not parse a release tag from: $latest_url" ;;
    esac
fi
# The tag goes into a URL path; keep it to a conservative charset.
case "$TAG" in
    *[!A-Za-z0-9._-]*|"") die "invalid release tag: $TAG" ;;
esac

ASSET="jx-browser-${TAG}-${TARGET}.tar.gz"
ASSET_URL="$BASE_URL/download/$TAG/$ASSET"
SUMS_URL="$BASE_URL/download/$TAG/SHA256SUMS"

# --- download + verify (fail closed) --------------------------------------
TMP_DIR="$(mktemp -d)" || die "mktemp failed"
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

printf 'Downloading %s (%s)\n' "$ASSET" "$TAG"
download "$ASSET_URL" "$TMP_DIR/$ASSET" \
    || die "download failed: $ASSET_URL"
download "$SUMS_URL" "$TMP_DIR/SHA256SUMS" \
    || die "download failed: $SUMS_URL (refusing to install unverified)"

# SHA256SUMS lines are "<sha256>  <filename>" (sha256sum format); the
# filename may carry a leading '*' in binary mode.
EXPECTED="$(awk -v asset="$ASSET" '
    {
        name = $2
        sub(/^\*/, "", name)
        if (name == asset) { print $1; exit }
    }' "$TMP_DIR/SHA256SUMS")"
[ -n "$EXPECTED" ] || die "SHA256SUMS has no entry for $ASSET (refusing to install unverified)"

if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL="$(sha256sum "$TMP_DIR/$ASSET" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
    ACTUAL="$(shasum -a 256 "$TMP_DIR/$ASSET" | awk '{print $1}')"
else
    die "need sha256sum or shasum to verify the download"
fi

# Compare case-insensitively without bashisms.
EXPECTED_LC="$(printf '%s' "$EXPECTED" | tr 'A-F' 'a-f')"
ACTUAL_LC="$(printf '%s' "$ACTUAL" | tr 'A-F' 'a-f')"
if [ "$EXPECTED_LC" != "$ACTUAL_LC" ]; then
    die "checksum mismatch for $ASSET: expected $EXPECTED_LC, got $ACTUAL_LC (nothing installed)"
fi
printf 'Checksum verified (sha256 %s)\n' "$ACTUAL_LC"

# --- extract + install ------------------------------------------------------
tar -xzf "$TMP_DIR/$ASSET" -C "$TMP_DIR" \
    || die "could not extract $ASSET"
BIN_SRC="$TMP_DIR/jx-browser-${TAG}-${TARGET}/jx-browser"
[ -f "$BIN_SRC" ] || die "archive does not contain jx-browser-${TAG}-${TARGET}/jx-browser"
chmod +x "$BIN_SRC"

mkdir -p "$INSTALL_DIR" || die "could not create install dir: $INSTALL_DIR"
# Stage inside the install dir so the final rename is same-filesystem.
STAGED="$INSTALL_DIR/.jx-browser.install.$$"
cp "$BIN_SRC" "$STAGED" || die "could not write to $INSTALL_DIR"
chmod +x "$STAGED"
mv -f "$STAGED" "$INSTALL_DIR/jx-browser" \
    || { rm -f "$STAGED"; die "could not install into $INSTALL_DIR"; }

printf 'Installed %s\n' "$INSTALL_DIR/jx-browser"
"$INSTALL_DIR/jx-browser" --version || true

case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        printf 'Note: %s is not on your PATH. Add it, e.g.:\n  export PATH="%s:$PATH"\n' \
            "$INSTALL_DIR" "$INSTALL_DIR"
        ;;
esac
printf 'Next: jx-browser install --download   # fetch the pinned Chromium\n'
printf '      jx-browser doctor               # verify the host end to end\n'
