#!/bin/sh
# Build ymp and install it somewhere on PATH.
#   ./install.sh              -> ~/.local/bin
#   YMP_INSTALL_DIR=/usr/local ./install.sh
set -eu

cd "$(dirname "$0")"
DEST="${YMP_INSTALL_DIR:-$HOME/.local/bin}"

cargo build --release

mkdir -p "$DEST"
TMP="$DEST/.ymp.tmp.$$"
cleanup() { rm -f "$TMP" 2>/dev/null || true; }
trap cleanup EXIT INT TERM HUP

cp target/release/ymp "$TMP"
chmod 755 "$TMP"

# Clear quarantine when present. On recent macOS com.apple.provenance itself
# cannot be removed, which is fine for a freshly created file; the failure
# mode that kills ymp is overwriting a running daemon's binary in place.
if command -v xattr >/dev/null 2>&1; then
    xattr -c "$TMP" 2>/dev/null || true
fi

# Verify the fresh inode before touching the installed path.
VERSION="$("$TMP" -v 2>/dev/null || true)"
if [ -z "$VERSION" ]; then
    printf 'error: freshly built binary could not be executed: %s\n' "$TMP" >&2
    exit 1
fi

# Atomic rename: old daemons keep their (valid) old inode; new launches use
# the fresh inode with intact macOS code-signing pages.
mv -f "$TMP" "$DEST/ymp"
trap - EXIT INT TERM HUP

if ! "$DEST/ymp" -v >/dev/null 2>&1; then
    printf 'error: installed binary failed to start: %s\n' "$DEST/ymp" >&2
    printf 'try: xattr -c "%s"\n' "$DEST/ymp" >&2
    exit 1
fi

printf 'installed %s -> %s\n' "$("$DEST/ymp" -v)" "$DEST/ymp"

# Running sessions keep the old binary in memory until they are restarted.
SESSIONS="$("$DEST/ymp" sessions --json 2>/dev/null || true)"
case "$SESSIONS" in
    *'"name"'*)
        printf 'note: running ymp session(s) keep the previous binary until you run `ymp quit --all` or restart them\n'
        ;;
esac

case ":$PATH:" in
    *":$DEST:"*) ;;
    *) printf 'note: %s is not on PATH, add it to your shell profile\n' "$DEST" ;;
esac
