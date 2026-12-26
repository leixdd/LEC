#!/usr/bin/env bash
# Installs Local Email Client for the current user, no root needed, so it opens from the app
# launcher (SUPER+SPACE on Omarchy) like any other app. build.sh copies this script into
# dist/linux next to the binary, the .desktop entry and the icon; run it from there:
#
#   ./dist/linux/install.sh               install, or upgrade in place (also while the app runs)
#   ./dist/linux/install.sh --uninstall   remove the three installed files again
#
# Installs:
#   ~/.local/bin/local-email-client
#   ${XDG_DATA_HOME:-~/.local/share}/applications/local-email-client.desktop
#   ${XDG_DATA_HOME:-~/.local/share}/icons/hicolor/scalable/apps/local-email-client.svg
#
# Mail, settings and saved passwords (~/.local/share/local-email-client, ~/.config/
# local-email-client and the keyring) are never touched, not even by --uninstall.
set -euo pipefail

APP="local-email-client"
SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

usage() {
  echo "Usage: $0 [--uninstall]"
}

MODE="install"
for ARG in "$@"; do
  case "$ARG" in
    --uninstall) MODE="uninstall" ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

if [ "$(uname -s)" != "Linux" ]; then
  echo "install.sh is for Linux only." >&2
  exit 1
fi
if [ "$(id -u)" = "0" ]; then
  echo "Run install.sh as your own user, without sudo: it installs into your home folder." >&2
  exit 1
fi
if [ -z "${HOME:-}" ] || [ ! -d "$HOME" ]; then
  echo "HOME is not set to a folder." >&2
  exit 1
fi

DATA_HOME="${XDG_DATA_HOME:-}"
# The XDG spec says a relative XDG_DATA_HOME is invalid and must be ignored.
case "$DATA_HOME" in /*) ;; *) DATA_HOME="$HOME/.local/share" ;; esac

BIN_DIR="$HOME/.local/bin"
APPS_DIR="$DATA_HOME/applications"
ICON_THEME_DIR="$DATA_HOME/icons/hicolor"
ICON_DIR="$ICON_THEME_DIR/scalable/apps"

BIN="$BIN_DIR/$APP"
DESKTOP="$APPS_DIR/$APP.desktop"
ICON="$ICON_DIR/$APP.svg"

# Tells the launcher and the icon theme that something changed. Optional: a missing tool or
# a failure here never fails the install.
refresh_caches() {
  if command -v update-desktop-database >/dev/null 2>&1 && [ -d "$APPS_DIR" ]; then
    update-desktop-database -q "$APPS_DIR" >/dev/null 2>&1 || true
  fi
  if [ -d "$ICON_THEME_DIR" ]; then
    touch "$ICON_THEME_DIR" 2>/dev/null || true
    # Only refresh a cache that is already there: creating one in the home folder would hide
    # icons that other apps add later without updating it.
    if [ -f "$ICON_THEME_DIR/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
      gtk-update-icon-cache -q -t -f "$ICON_THEME_DIR" >/dev/null 2>&1 || true
    fi
  fi
}

if [ "$MODE" = "uninstall" ]; then
  REMOVED=0
  for F in "$BIN" "$DESKTOP" "$ICON"; do
    if [ -e "$F" ] || [ -L "$F" ]; then
      rm -f -- "$F"
      echo "Removed $F"
      REMOVED=1
    fi
  done
  [ "$REMOVED" = 1 ] || echo "Local Email Client is not installed for this user: nothing to remove."
  refresh_caches
  echo "Your mail, settings and saved passwords were left in place."
  exit 0
fi

for F in "$APP" "$APP.desktop" "$APP.svg"; do
  if [ ! -f "$SRC/$F" ]; then
    echo "Missing $SRC/$F. Build first with ./build.sh, then run ./dist/linux/install.sh." >&2
    exit 1
  fi
done

# Copies to a temporary file in the target folder, then renames it over the old one: the
# rename is atomic and works while the old binary is running ("text file busy" otherwise).
put() { # put <source file> <target> <mode>
  local TMP
  TMP="$(dirname "$2")/.$(basename "$2").tmp.$$"
  cp -- "$1" "$TMP"
  chmod "$3" "$TMP"
  mv -f -- "$TMP" "$2"
}

# The Exec value: the absolute path, always in double quotes, escaped as the Desktop Entry
# spec asks (\ " ` $ inside the quotes, then \ again for the string value, and % as %%).
exec_value() {
  local P="$1"
  P="${P//\\/\\\\}"
  P="${P//\"/\\\"}"
  P="${P//\`/\\\`}"
  P="${P//\$/\\\$}"
  P="${P//\\/\\\\}"
  P="${P//%/%%}"
  printf '"%s"' "$P"
}

case "$BIN" in
  *$'\n'* | *$'\r'* | *$'\t'*)
    echo "Your home folder path contains a line break or tab; a desktop entry can't point at it." >&2
    exit 1
    ;;
esac

mkdir -p "$BIN_DIR" "$APPS_DIR" "$ICON_DIR"

UPGRADE=0
[ ! -e "$BIN" ] || UPGRADE=1

trap 'rm -f -- "$BIN_DIR/.$APP.tmp.$$" "$APPS_DIR/.$APP.desktop.tmp.$$" "$ICON_DIR/.$APP.svg.tmp.$$" "$APPS_DIR/.$APP.desktop.new.$$"' EXIT

put "$SRC/$APP" "$BIN" 755
put "$SRC/$APP.svg" "$ICON" 644

# The desktop entry from dist/linux with Exec pointing at the installed binary, so it starts
# even when ~/.local/bin is not on the graphical session's PATH.
NEW="$APPS_DIR/.$APP.desktop.new.$$"
EXEC="$(exec_value "$BIN")"
while IFS= read -r LINE || [ -n "$LINE" ]; do
  case "$LINE" in
    Exec=*) printf 'Exec=%s\n' "$EXEC" ;;
    TryExec=*) ;;
    *) printf '%s\n' "$LINE" ;;
  esac
done <"$SRC/$APP.desktop" >"$NEW"
put "$NEW" "$DESKTOP" 644
rm -f -- "$NEW"

refresh_caches

if [ "$UPGRADE" = 1 ]; then
  echo "Upgraded Local Email Client:"
else
  echo "Installed Local Email Client:"
fi
echo "  $BIN"
echo "  $DESKTOP"
echo "  $ICON"
echo "Open it from your app launcher (SUPER+SPACE on Omarchy): search for \"Local Email Client\"."
[ "$UPGRADE" = 0 ] || echo "If the app is open, quit and reopen it to use the new version."

if [ -e "/usr/bin/$APP" ]; then
  echo "Note: a package-installed copy is at /usr/bin/$APP. This per-user copy takes precedence in the app launcher."
fi
case ":${PATH:-}:" in
  *":$BIN_DIR:"*) ;;
  *) echo "Note: $BIN_DIR is not on your PATH. The launcher works anyway; add it to PATH to start the app by name in a terminal." ;;
esac
echo "To uninstall: $(printf '%q' "$SRC/install.sh") --uninstall (your mail and settings are kept)."
