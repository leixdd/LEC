#!/usr/bin/env bash
# On macOS: builds Apple Silicon and Intel release binaries, packages each as an ad-hoc signed
# "Local Email Client.app" in dist/macos-arm64 and dist/macos-x64, and zips each as
# dist/local-email-client-<version>-macos-<arch>.zip.
# On Linux (Arch): checks the pacman packages, builds, and stages the binary and its .desktop
# entry in dist/linux. On Windows (Git Bash): builds and zips the exe and README as
# dist/local-email-client-<version>-windows-x64.zip (build.ps1 does the same from PowerShell).
set -euo pipefail
cd "$(dirname "$0")"

NAME="Local Email Client"
EXE="local-email-client"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*)
    # Windows (Git Bash, MSYS2 or Cygwin): a portable zip of the exe and the README, as
    # build.ps1 makes. Needs the MSVC build tools (see README). Git's /usr/bin/link.exe is not
    # the MSVC linker: when it comes first on PATH, cargo is pointed at the MSVC one.
    if [ -z "${CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER:-}" ] && [ "$(command -v link.exe || true)" = "/usr/bin/link.exe" ]; then
      VSWHERE="/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe"
      if [ -x "$VSWHERE" ]; then
        LINKER="$("$VSWHERE" -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -find 'VC/Tools/MSVC/*/bin/Hostx64/x64/link.exe' | tr -d '\r' | tail -n 1)"
        [ -z "$LINKER" ] || export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER="$LINKER"
      fi
    fi
    cargo build --release

    DIST="dist/windows"
    ZIP="dist/$EXE-$VERSION-windows-x64.zip"
    rm -rf "$DIST" "$ZIP"
    mkdir -p "$DIST"
    cp "target/release/$EXE.exe" "$DIST/$EXE.exe"
    cp README.md "$DIST/README.md"
    powershell.exe -NoProfile -NonInteractive -Command "Compress-Archive -Path '$DIST/*' -DestinationPath '$ZIP' -Force"
    echo "Built $DIST/$EXE.exe and $ZIP ($VERSION)"
    exit 0
    ;;
esac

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

for ARCH in arm64 x64; do
  case "$ARCH" in
    arm64) TARGET="aarch64-apple-darwin" ;;
    x64) TARGET="x86_64-apple-darwin" ;;
  esac
  cargo build --release --target "$TARGET"

  APP="dist/macos-$ARCH/$NAME.app"
  ZIP="dist/$EXE-$VERSION-macos-$ARCH.zip"
  rm -rf "$APP" "$ZIP"
  mkdir -p "$APP/Contents/MacOS"
  cp "target/$TARGET/release/$EXE" "$APP/Contents/MacOS/$EXE"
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
  ditto -c -k --keepParent "$APP" "$ZIP"
  echo "Built $APP and $ZIP ($VERSION)"
done
