#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
VERSION="${VERSION:-0.2.20-beta}"
ARCH="$(uname -m)"
APP_BUNDLE="${ROOT_DIR}/target/MD Download Manager.app"
ICONSET="${ROOT_DIR}/target/logo.iconset"
STAGE="${ROOT_DIR}/target/dmg-stage"
OUT="${ROOT_DIR}/dist/MDDownloadManager-${VERSION}-${ARCH}.dmg"

cd "${ROOT_DIR}"
cargo build --release -p md-gui

rm -rf "${APP_BUNDLE}" "${ICONSET}" "${STAGE}"
mkdir -p "${APP_BUNDLE}/Contents/MacOS" "${APP_BUNDLE}/Contents/Resources" "${ICONSET}" "${STAGE}" "${ROOT_DIR}/dist"

install -m 755 "${ROOT_DIR}/target/release/md-gui" "${APP_BUNDLE}/Contents/MacOS/md-gui"
install -m 644 "${ROOT_DIR}/packaging/macos/Info.plist" "${APP_BUNDLE}/Contents/Info.plist"

# Build .icns from assets/logo.png using macOS native sips + iconutil.
for size in 16 32 128 256 512; do
    sips -z "${size}" "${size}" "${ROOT_DIR}/assets/logo.png" --out "${ICONSET}/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    if [ "${double}" -le 1024 ]; then
        sips -z "${double}" "${double}" "${ROOT_DIR}/assets/logo.png" --out "${ICONSET}/icon_${size}x${size}@2x.png" >/dev/null
    fi
done
iconutil -c icns "${ICONSET}" -o "${APP_BUNDLE}/Contents/Resources/logo.icns"

# Ad-hoc sign so Gatekeeper allows local launch (replace with Developer ID for notarization).
codesign --force --deep --sign - "${APP_BUNDLE}"

cp -R "${APP_BUNDLE}" "${STAGE}/"
ln -s /Applications "${STAGE}/Applications"

hdiutil create -volname "MD Download Manager" -srcfolder "${STAGE}" -ov -format UDZO "${OUT}"
echo "Built: ${OUT}"
