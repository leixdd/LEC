#!/usr/bin/env bash
# Builds a release binary and packages it as "dist/Local Email Client.app" (ad-hoc signed).
# On Linux (Arch): checks the pacman packages, builds, and stages the binary and its .desktop
# entry in dist/linux.
set -euo pipefail
cd "$(dirname "$0")"

NAME="Local Email Client"
EXE="local-email-client"
APP="dist/$NAME.app"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"

if [ "$(uname -s)" = "Linux" ]; then
  # Build tools and the libraries the app loads at run time. Lists what is missing, installs nothing.
  NEEDED="cargo gcc pkgconf wayland libxkbcommon fontconfig vulkan-icd-loader vulkan-driver"
  if command -v pacman >/dev/null; then
    MISSING="$(pacman -T $NEEDED | tr '\n' ' ' || true)"
    if [ -n "$MISSING" ]; then
      echo "Missing packages: $MISSING" >&2
      PKGS="$(echo "$MISSING" | sed 's/\bcargo\b/rustup/; s/\bvulkan-driver\b//; s/  */ /g; s/^ //; s/ $//')"
      [ -z "$PKGS" ] || echo "Install them with: sudo pacman -S --needed $PKGS" >&2
      case " $MISSING " in *" vulkan-driver "*) echo "vulkan-driver: install your GPU's Vulkan driver (vulkan-radeon, vulkan-intel, nvidia-utils or vulkan-swrast)." >&2 ;; esac
      exit 1
    fi
    for OPT in org.freedesktop.secrets xdg-desktop-portal xdg-desktop-portal-impl; do
      pacman -T "$OPT" >/dev/null || echo "Note: no $OPT package: see README (passwords, Download folder picker)." >&2
    done
  else
    echo "pacman not found: skipping the package check (see README for what to install)." >&2
  fi

  cargo build --release

  DIST="dist/linux"
  rm -rf "$DIST"
  mkdir -p "$DIST"
  cp "target/release/$EXE" "$DIST/$EXE"
  cp "$EXE.desktop" "$DIST/$EXE.desktop"
  echo "Built $DIST/$EXE and $DIST/$EXE.desktop ($VERSION)"
  exit 0
fi

cargo build --release

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "target/release/$EXE" "$APP/Contents/MacOS/$EXE"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleIdentifier</key><string>io.github.leixdd.local-email-client</string>
  <key>CFBundleExecutable</key><string>$EXE</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

codesign --force --sign - "$APP"
echo "Built $APP ($VERSION)"
