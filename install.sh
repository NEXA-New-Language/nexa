#!/bin/sh
# Install ilico, the build and package tool for the NEXA language.
# Since v2.0.0 ilico is the only command; the old nexa command is
# not installed. An existing old nexa binary is left untouched.
#
#   ./install.sh                 download the latest prebuilt binary
#                                (Linux x86-64) and install it into
#                                ~/.cargo/bin; builds from source if no
#                                prebuilt binary is available yet
#   ./install.sh --from-source   build and install from source instead
#   ./install.sh --branch NAME   install from a branch (source build)
#   ./install.sh --version 1.2.0 download that release instead of latest
#   ILICO_BRANCH=NAME ./install.sh
#   ILICO_VERSION=1.2.0 ./install.sh
#   ILICO_RELEASE_URL=<url> ./install.sh   (override the download URL)
#
# The prebuilt path needs curl and tar; the source path needs cargo and
# a C compiler (cc). Checksums of prebuilt binaries are always verified.
set -eu

REPO="https://github.com/NEXA-New-Language/nexa"
API="https://api.github.com/repos/NEXA-New-Language/nexa"
BRANCH="${ILICO_BRANCH:-main}"
VERSION="${ILICO_VERSION:-}"
FROM_SOURCE=0
RELEASE_URL="${ILICO_RELEASE_URL:-}"

while [ $# -gt 0 ]; do
    case "$1" in
        --from-source)
            FROM_SOURCE=1
            shift
            ;;
        --branch)
            BRANCH="$2"
            FROM_SOURCE=1
            shift 2
            ;;
        --branch=*)
            BRANCH="${1#--branch=}"
            FROM_SOURCE=1
            shift
            ;;
        --version)
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#--version=}"
            shift
            ;;
        -h|--help)
            echo "Usage: ./install.sh [--from-source] [--branch NAME] [--version X.Y.Z]"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

BIN_DIR="${CARGO_HOME:-$HOME/.cargo}/bin"

# Refuse to overwrite an existing ilico that is not ours: another
# tool could share the name, and silently replacing it would break
# whatever the user had. Our binary identifies itself in --version
# output ("ilico 2.0.0 (NEXA language, ...)").
check_existing() {
    if [ -e "$BIN_DIR/ilico" ]; then
        out=$("$BIN_DIR/ilico" --version 2>/dev/null || true)
        case "$out" in
            "ilico "*" (NEXA language"*)
                ;;
            *)
                echo "Refusing to overwrite $BIN_DIR/ilico: it does not look like" >&2
                echo "the NEXA tool (its --version says: ${out:-nothing})." >&2
                echo "Move it aside first if you want ilico installed there." >&2
                exit 1
                ;;
        esac
    fi
}

# The old nexa command is not installed or removed. If the file in
# the install directory is recognizably our pre-2.0 binary, say so;
# a foreign nexa is none of this installer's business.
note_old_nexa() {
    if [ -e "$BIN_DIR/nexa" ]; then
        out=$("$BIN_DIR/nexa" --version 2>/dev/null || true)
        case "$out" in
            "nexa "*" (project system"*|"nexa "*" (NEXA language"*)
                echo "Note: the old 'nexa' command in $BIN_DIR is no longer used."
                echo "It was left in place; you may delete it manually."
                ;;
        esac
    fi
}

install_from_source() {
    if ! command -v cargo >/dev/null 2>&1; then
        echo "cargo not found. Install Rust first: https://rustup.rs" >&2
        echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" >&2
        exit 1
    fi
    if ! command -v cc >/dev/null 2>&1; then
        echo "A C compiler (cc) is required to link NEXA programs." >&2
        echo "  Ubuntu/Debian: sudo apt install build-essential" >&2
        exit 1
    fi
    if [ -f ./Cargo.toml ] && grep -q '^name = "ilico"$' ./Cargo.toml; then
        echo "Building ilico from this checkout..."
        cargo install --path . --locked
    else
        echo "Building ilico from $REPO ($BRANCH)..."
        cargo install --git "$REPO" --branch "$BRANCH" --locked ilico
    fi
}

install_from_binary() {
    if ! command -v curl >/dev/null 2>&1; then
        echo "curl is required to download the prebuilt binary." >&2
        return 1
    fi
    if ! command -v tar >/dev/null 2>&1; then
        echo "tar is required to unpack the prebuilt binary." >&2
        return 1
    fi
    if [ -z "$VERSION" ]; then
        echo "Looking up the latest release..."
        TAG=$(curl -fsSL "$API/releases/latest" | grep -m 1 '"tag_name"' | sed 's/.*"tag_name": *"\([^"]*\)".*/\1/')
        if [ -z "$TAG" ]; then
            echo "Could not find a published release." >&2
            return 1
        fi
        VERSION="${TAG#v}"
    fi
    TARBALL="ilico-${VERSION}-x86_64-linux.tar.gz"
    if [ -n "$RELEASE_URL" ]; then
        URL="$RELEASE_URL"
    else
        URL="$REPO/releases/download/v${VERSION}/${TARBALL}"
    fi
    TMPDIR=$(mktemp -d)
    trap 'rm -rf "$TMPDIR"' EXIT
    echo "Downloading ilico $VERSION (prebuilt binary)..."
    if ! curl -fsSL -o "$TMPDIR/$TARBALL" "$URL"; then
        echo "Download failed: $URL" >&2
        return 1
    fi
    if ! curl -fsSL -o "$TMPDIR/$TARBALL.sha256" "$URL.sha256"; then
        echo "Checksum file is missing for this release." >&2
        return 1
    fi
    echo "Verifying checksum..."
    (cd "$TMPDIR" && sha256sum -c "$TARBALL.sha256") || {
        echo "Checksum verification failed. Aborting." >&2
        return 1
    }
    tar xzf "$TMPDIR/$TARBALL" -C "$TMPDIR"
    mkdir -p "$BIN_DIR"
    cp "$TMPDIR/ilico-${VERSION}-x86_64-linux/ilico" "$BIN_DIR/ilico"
    chmod +x "$BIN_DIR/ilico"
    echo "Installed prebuilt ilico $VERSION to $BIN_DIR/ilico"
}

check_existing

# ilico release archives start at v2.0.0. Pinning a 1.x version here
# would otherwise fail the download and silently build current
# source instead, which is not the version that was asked for.
if [ "$FROM_SOURCE" -eq 0 ] && [ -n "$VERSION" ]; then
    case "$VERSION" in
        0.*|1.*)
            echo "ilico releases start at 2.0.0; version $VERSION was published" >&2
            echo "under the old nexa command and nexa-* archive names." >&2
            echo "Use that release's own installer, or install ilico 2.0.0 or later." >&2
            exit 1
            ;;
    esac
fi

if [ "$FROM_SOURCE" -eq 1 ]; then
    install_from_source
elif ! install_from_binary; then
    echo ""
    echo "No prebuilt binary available; building from source instead..."
    install_from_source
fi

echo ""
"$BIN_DIR/ilico" --version
echo ""
echo "Installed. If 'ilico' is not on your PATH, add this to your shell profile:"
echo "  export PATH=\"\$HOME/.cargo/bin:\$PATH\""
echo ""
echo "Try it: ilico new hello && cd hello && ilico run"
note_old_nexa
