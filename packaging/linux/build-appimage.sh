#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
VERSION="${VERSION:-0.2.15-beta}"
ARCH="$(uname -m)"
APPDIR="${ROOT_DIR}/target/AppDir"
OUT="${ROOT_DIR}/dist/MDDownloadManager-${VERSION}-${ARCH}.AppImage"

cd "${ROOT_DIR}"
cargo build --release -p md-gui

rm -rf "${APPDIR}"
mkdir -p "${APPDIR}/usr/bin" "${APPDIR}/usr/share/applications" "${APPDIR}/usr/share/icons/hicolor/512x512/apps" "${ROOT_DIR}/dist"

install -m 755 "${ROOT_DIR}/target/release/md-gui" "${APPDIR}/usr/bin/md-gui"
install -m 755 "${ROOT_DIR}/packaging/linux/AppRun" "${APPDIR}/AppRun"
install -m 644 "${ROOT_DIR}/packaging/linux/md-download-manager.desktop" "${APPDIR}/md-download-manager.desktop"
install -m 644 "${ROOT_DIR}/packaging/linux/md-download-manager.desktop" "${APPDIR}/usr/share/applications/md-download-manager.desktop"
install -m 644 "${ROOT_DIR}/assets/logo.png" "${APPDIR}/md-download-manager.png"
install -m 644 "${ROOT_DIR}/assets/logo.png" "${APPDIR}/usr/share/icons/hicolor/512x512/apps/md-download-manager.png"
ln -sf "md-download-manager.png" "${APPDIR}/.DirIcon"

if command -v appimagetool >/dev/null 2>&1; then
    TOOL="appimagetool"
else
    TOOL="${ROOT_DIR}/target/appimagetool-${ARCH}.AppImage"
    if [ ! -f "${TOOL}" ]; then
        echo "Downloading appimagetool..."
        curl -fL "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${ARCH}.AppImage" -o "${TOOL}"
        chmod +x "${TOOL}"
    fi
fi

ARCH="${ARCH}" "${TOOL}" --appimage-extract-and-run "${APPDIR}" "${OUT}"
echo "Built: ${OUT}"
