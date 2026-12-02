#!/bin/sh
# Builds target/Boris.app.
#
# Signing, in order of preference:
#   1. BORIS_SIGN_IDENTITY (e.g. "Developer ID Application: …") — distributable.
#   2. A valid "Apple Development" certificate (free, via Xcode → Settings →
#      Accounts → Manage Certificates). It carries a Team ID, which is what the
#      Keychain keys "Always Allow" on — so one approval survives rebuilds.
#      For local use only: its name includes your Apple ID email, which ends up
#      in the app's signature. `scripts/bundle.sh --public` skips it — use that
#      for anything you publish.
#   3. A local "Boris Local Signing" certificate. Stable, but it has no Team
#      ID, so the Keychain falls back to the binary's hash and re-prompts
#      after every build.
#   4. Ad-hoc — each build looks like a new app to the Keychain.
#
# `--public` also strips local paths from the binary: Rust records the source
# path of every crate it compiles (for panic messages), which would otherwise
# carry this machine's home folder and user name into the release. Public
# builds use their own target directory so local builds stay incremental.
set -eu
cd "$(dirname "$0")/.."

PUBLIC=""
[ "${1:-}" = "--public" ] && PUBLIC=1

if [ -n "$PUBLIC" ]; then
  CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
  export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$CARGO_HOME_DIR=/cargo --remap-path-prefix=$PWD=/boris --remap-path-prefix=$HOME=/home"
  export CARGO_TARGET_DIR="$PWD/target/public"
  BIN="$CARGO_TARGET_DIR/release/boris"
else
  BIN=target/release/boris
fi

cargo build --release -p boris-mac

APP=target/Boris.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/boris"

ICONSET=target/Boris.iconset
rm -rf "$ICONSET" && mkdir -p "$ICONSET"
for s in 16 32 128 256 512; do
  sips -z $s $s assets/icon-512.png --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
  d=$((s * 2)); [ $d -le 512 ] && sips -z $d $d assets/icon-512.png --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Boris.icns"

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Boris</string>
  <key>CFBundleDisplayName</key><string>Boris</string>
  <key>CFBundleIdentifier</key><string>com.withboris.native</string>
  <key>CFBundleExecutable</key><string>boris</string>
  <key>CFBundleIconFile</key><string>Boris</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.news</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSPrincipalClass</key><string>NSApplication</string>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>com.withboris.native</string>
      <key>CFBundleURLSchemes</key><array><string>boris</string></array>
    </dict>
  </array>
</dict>
</plist>
PLIST

DEV_ID=""
if [ -z "$PUBLIC" ]; then
  DEV_ID=$(security find-identity -v -p codesigning 2>/dev/null | awk '/"Apple Development: / {print $2; exit}')
fi
LOCAL_ID=$(security find-identity -p codesigning 2>/dev/null | awk '/"Boris Local Signing"/ {print $2; exit}')
if [ -n "${BORIS_SIGN_IDENTITY:-}" ]; then
  codesign --force --options runtime --timestamp -s "$BORIS_SIGN_IDENTITY" "$APP"
elif [ -n "$DEV_ID" ]; then
  codesign --force -s "$DEV_ID" "$APP"
elif [ -n "$LOCAL_ID" ]; then
  codesign --force -s "$LOCAL_ID" "$APP"
else
  echo "note: no signing identity found; ad-hoc signing (Keychain will re-prompt after each build)"
  codesign --force -s - "$APP"
fi
codesign --verify --verbose=1 "$APP"
if [ -n "$PUBLIC" ]; then
  # Nothing about this machine or its owner may ship: no home-folder paths,
  # no signing-certificate or old addresses. (A bare user name can't be
  # checked: it may be an ordinary word inside a library's data.)
  BAD='/Users/|@pm[.]me|noreply|akeir|andrewkeir|W9V3NCV29V'
  if grep -rlaE "$BAD" "$APP" >/dev/null; then
    echo "error: the public build contains local paths or identifying text:" >&2
    grep -rlaE "$BAD" "$APP" >&2
    exit 1
  fi
fi
echo "Built $APP"
