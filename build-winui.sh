#!/usr/bin/env bash
# Build both executables for Windows (release) and package them into the NSIS
# installer, stamped with the workspace version (Cargo.toml).
#
#   ./build-winui.sh [--locked] [--sign] [--out PATH]
#
# --out     installer path (default ~/winshare/spora-installer.exe, which
#           `wt install` picks up)
# --locked  build exactly the committed Cargo.lock (scripts/release.sh)
# --sign    sign and verify the Windows release with Certum
set -euo pipefail
# Keep the PIN out of Cargo and the staging commands.
export -n SPORA_CERTUM_PIN

OUTFILE="$HOME/winshare/spora-installer.exe"
CARGO_LOCKED=()
SIGN=false
while [ $# -gt 0 ]; do
    case $1 in
        --locked) CARGO_LOCKED=(--locked) ;;
        --sign) SIGN=true ;;
        --out) OUTFILE="${2:?--out needs a path}"; shift ;;
        *) echo "usage: $0 [--locked] [--sign] [--out PATH]" >&2; exit 2 ;;
    esac
    shift
done
case $OUTFILE in /*) ;; *) OUTFILE="$PWD/$OUTFILE" ;; esac
cd "$(dirname "$0")"

if $SIGN; then
    # The ignored .env is a local Bash config file. Export the signing settings
    # explicitly and pass the PIN to subprocesses only at signing time.
    if [ -f .env ]; then
        source ./.env
    fi
    export SPORA_CERTUM_JSIGN_JAR SPORA_CERTUM_PKCS11_CONFIG SPORA_CERTUM_CERT_CHAIN SPORA_CERTUM_ALIAS
    export -n SPORA_CERTUM_PIN
    bash scripts/sign-windows.sh --check
fi

TARGET="x86_64-pc-windows-gnu"
WINTUN_URL="https://www.wintun.net/builds/wintun-0.14.1.zip"
# SHA-256 of wintun-0.14.1.zip. wintun.dll is a privileged network driver loaded
# by the shipped client, so the download MUST be verified against this pin before
# it is bundled (a poisoned mirror, hijacked redirect, or TLS-strip would
# otherwise substitute an attacker DLL into the installer). Cross-check
# this value against the hashes published at https://www.wintun.net before bumping
# the version.
WINTUN_SHA256="07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51"
# SHA-256 of bin/amd64/wintun.dll inside that zip: the staged copy is reused
# across builds, so it is re-checked against this every time before bundling.
WINTUN_DLL_SHA256="e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce"
STAGING="target/installer-staging"

# ── Build ─────────────────────────────────────────────────────────────

# The workspace version, via Cargo (pkgid ends in `#0.2.1` or `#name@0.2.1`).
VERSION="$(cargo pkgid "${CARGO_LOCKED[@]}" -p spora-winui)"
VERSION="${VERSION##*[#@]}"
# NSIS's VIProductVersion takes exactly four numeric fields: drop any
# pre-release/build suffix and append a zero.
VERSION_NUMERIC="${VERSION%%[-+]*}.0"

echo ":: Building spora-wincore + spora-winui $VERSION for $TARGET (release)..."
cargo build "${CARGO_LOCKED[@]}" --release --target "$TARGET" -p spora-wincore -p spora-winui

# ── Stage files ───────────────────────────────────────────────────────

echo ":: Staging files..."
mkdir -p "$STAGING"
mkdir -p -- "$(dirname "$OUTFILE")"
# Keep build inputs private to this run and publish by renaming on the same
# filesystem, after the installer has been signed and checked.
BUILD_DIR=$(mktemp -d -- "$(dirname "$OUTFILE")/.spora-build.XXXXXX")
WINTUN_DOWNLOAD=
trap 'rm -rf -- "$BUILD_DIR"; if [ -n "$WINTUN_DOWNLOAD" ]; then rm -rf -- "$WINTUN_DOWNLOAD"; fi' EXIT
INSTALLER="$BUILD_DIR/${OUTFILE##*/}"

WINUI_EXE="$(pwd)/target/$TARGET/release/spora-winui.exe"
WINCORE_EXE="$(pwd)/target/$TARGET/release/spora-wincore.exe"
WINTUN_DLL="$(pwd)/$STAGING/wintun.dll"
# Wintun's licence, from the same verified zip; it ships next to the DLL.
WINTUN_LICENSE="$(pwd)/$STAGING/wintun-LICENSE.txt"

# Download wintun.dll (and its licence) if not already staged
if [ ! -f "$WINTUN_DLL" ] || [ ! -f "$WINTUN_LICENSE" ]; then
    echo ":: Downloading wintun.dll..."
    WINTUN_DOWNLOAD=$(mktemp -d -- "$STAGING/.wintun.XXXXXX")
    curl -fsSL "$WINTUN_URL" -o "$WINTUN_DOWNLOAD/wintun.zip"
    if ! echo "$WINTUN_SHA256  $WINTUN_DOWNLOAD/wintun.zip" | sha256sum -c - >/dev/null 2>&1; then
        echo ":: ERROR: wintun.zip SHA-256 mismatch — refusing to bundle an unverified driver" >&2
        echo "::   expected $WINTUN_SHA256" >&2
        echo "::   got      $(sha256sum "$WINTUN_DOWNLOAD/wintun.zip" | cut -d' ' -f1)" >&2
        exit 1
    fi
    unzip -qo "$WINTUN_DOWNLOAD/wintun.zip" -d "$WINTUN_DOWNLOAD"
    mv -fT -- "$WINTUN_DOWNLOAD/wintun/bin/amd64/wintun.dll" "$WINTUN_DLL"
    mv -fT -- "$WINTUN_DOWNLOAD/wintun/LICENSE.txt" "$WINTUN_LICENSE"
else
    echo ":: wintun.dll already staged, skipping download"
fi
if ! echo "$WINTUN_DLL_SHA256  $WINTUN_DLL" | sha256sum -c - >/dev/null 2>&1; then
    echo ":: ERROR: staged wintun.dll does not match the pinned SHA-256 — delete it and rebuild" >&2
    echo "::   $WINTUN_DLL" >&2
    exit 1
fi

# ── Generate icon ─────────────────────────────────────────────────────

# assets/spora.ico is the committed application icon: the spore mark on a
# square canvas centered on its circle (assets/logo-square.svg), rendered
# at 16-256px. Regenerate with: for n in 16 20 24 32 40 48 64 128 256; do
#   rsvg-convert -w $n -h $n assets/logo-square.svg -o /tmp/ico-$n.png; done
#   convert /tmp/ico-{16,20,24,32,40,48,64,128,256}.png assets/spora.ico
ICON="$(pwd)/assets/spora.ico"
[ -f "$ICON" ] || { echo ":: ERROR: $ICON missing" >&2; exit 1; }

# ── Licences ──────────────────────────────────────────────────────────

# Everything in this directory lands in $INSTDIR\licenses.
LICENSES="$BUILD_DIR/licenses"
mkdir "$LICENSES"
cp LICENSE "$LICENSES/LICENSE.txt"
cp NOTICE "$LICENSES/NOTICE.txt"
cp spora-winui/ui/fonts/OFL.txt "$LICENSES/IBM-Plex-OFL.txt"
cp "$WINTUN_LICENSE" "$LICENSES/wintun-LICENSE.txt"

# ── Build installer ───────────────────────────────────────────────────

NSIS_SIGN=()
if $SIGN; then
    # Cargo can reuse its original executables on subsequent builds.
    mkdir "$BUILD_DIR/bin"
    cp -- "$WINUI_EXE" "$WINCORE_EXE" "$BUILD_DIR/bin/"
    WINUI_EXE="$BUILD_DIR/bin/${WINUI_EXE##*/}"
    WINCORE_EXE="$BUILD_DIR/bin/${WINCORE_EXE##*/}"

    if [ -z "${SPORA_CERTUM_PIN:-}" ]; then
        if ! read -rsp 'Certum card PIN (enter a placeholder for a PIN-less card): ' SPORA_CERTUM_PIN </dev/tty; then
            echo ':: ERROR: a signing PIN is required. Set SPORA_CERTUM_PIN for a noninteractive build.' >&2
            exit 1
        fi
        echo
    fi
    export SPORA_CERTUM_PIN
    bash scripts/sign-windows.sh "$WINUI_EXE" "$WINCORE_EXE"
    NSIS_SIGN=(-DSIGN_UNINSTALLER)
fi

echo ":: Building NSIS installer..."
makensis -V2 "${NSIS_SIGN[@]}" \
    -DVERSION="$VERSION" \
    -DVERSION_NUMERIC="$VERSION_NUMERIC" \
    -DWINUI_EXE="$WINUI_EXE" \
    -DWINCORE_EXE="$WINCORE_EXE" \
    -DWINTUN_DLL="$WINTUN_DLL" \
    -DICON_FILE="$ICON" \
    -DLICENSES_DIR="$LICENSES" \
    -DOUTFILE_PATH="$INSTALLER" \
    installer/spora.nsi

if $SIGN; then
    bash scripts/sign-windows.sh "$INSTALLER"
    unset SPORA_CERTUM_PIN

    # Both Spora binaries are x86-64. NSIS uses its own 32-bit installer stub.
    for pe in "$WINUI_EXE" "$WINCORE_EXE"; do
        file -b "$pe" | grep -q 'PE32+ executable.*x86-64' \
            || { echo ":: ERROR: $pe is not an x86-64 Windows executable" >&2; exit 1; }
    done
    file -b "$INSTALLER" | grep -q 'Nullsoft Installer' \
        || { echo ":: ERROR: $INSTALLER is not an NSIS installer" >&2; exit 1; }
    # The ProductVersion strings in the version resources are UTF-16LE.
    for pe in "$WINUI_EXE" "$WINCORE_EXE" "$INSTALLER"; do
        strings -el "$pe" | grep -xF -A1 ProductVersion | grep -qxF "$VERSION" \
            || { echo ":: ERROR: $pe does not carry version $VERSION" >&2; exit 1; }
    done
    echo ":: Version stamp verified: $VERSION"
fi

mv -fT -- "$INSTALLER" "$OUTFILE"

# ── Done ──────────────────────────────────────────────────────────────

echo ""
echo "Installer ready: $OUTFILE (Spora $VERSION)"
ls -lh "$OUTFILE"
