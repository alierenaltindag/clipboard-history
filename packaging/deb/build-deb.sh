#!/usr/bin/env bash
set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION="$(grep -m1 '^version =' "${PROJECT_ROOT}/Cargo.toml" | cut -d '"' -f2)"
ARCH="$(dpkg --print-architecture 2>/dev/null || echo "amd64")"
PACKAGE_NAME="clipboard-history_${VERSION}_${ARCH}"
BUILD_ROOT="${PROJECT_ROOT}/target/deb/${PACKAGE_NAME}"

echo "Building Debian package: ${PACKAGE_NAME}.deb..."
cargo build --release --workspace

rm -rf "${BUILD_ROOT}"
mkdir -p "${BUILD_ROOT}/DEBIAN"
mkdir -p "${BUILD_ROOT}/usr/bin"
mkdir -p "${BUILD_ROOT}/usr/share/applications"
mkdir -p "${BUILD_ROOT}/usr/share/metainfo"
mkdir -p "${BUILD_ROOT}/usr/share/icons/hicolor/scalable/apps"
mkdir -p "${BUILD_ROOT}/usr/lib/systemd/user"

# Control file
cat > "${BUILD_ROOT}/DEBIAN/control" << EOF
Package: clipboard-history
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Depends: libc6, libx11-6, libxtst6
Recommends: wl-clipboard, xdotool, tesseract-ocr
Maintainer: Ali Eren Altındağ <alierenaltindaag@gmail.com>
Description: High-performance Universal Clipboard History utility for Linux
 Modern Win+V alternative for Wayland and X11 desktop environments,
 supporting rich text, images, file lists, and instant search.
EOF

# Post-install script
cat > "${BUILD_ROOT}/DEBIAN/postinst" << 'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t /usr/share/icons/hicolor 2>/dev/null || true
fi
exit 0
EOF
chmod 755 "${BUILD_ROOT}/DEBIAN/postinst"

# Pre-remove script: notify paired LAN peers before binaries are removed
cat > "${BUILD_ROOT}/DEBIAN/prerm" << 'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    CLI_BIN=""
    for c in /usr/bin/clipboard-history /usr/local/bin/clipboard-history; do
        if [ -x "$c" ]; then
            CLI_BIN="$c"
            break
        fi
    done
    [ -z "$CLI_BIN" ] && CLI_BIN="$(command -v clipboard-history 2>/dev/null || true)"
    if [ -n "$CLI_BIN" ]; then
        SEEN_USERS=""
        for uid_dir in /run/user/*; do
            [ -d "$uid_dir" ] || continue
            uid="${uid_dir##*/}"
            case "$uid" in
                ''|*[!0-9]*) continue ;;
            esac
            [ "$uid" -eq 0 ] && continue
            user_name="$(id -nu "$uid" 2>/dev/null || true)"
            [ -n "$user_name" ] || continue
            SEEN_USERS="$SEEN_USERS $user_name "
            if command -v runuser >/dev/null 2>&1; then
                timeout 5 runuser -u "$user_name" -- env XDG_RUNTIME_DIR="/run/user/$uid" "$CLI_BIN" sync unpair-all >/dev/null 2>&1 || true
            else
                timeout 5 su -s /bin/sh "$user_name" -c "XDG_RUNTIME_DIR='/run/user/$uid' '$CLI_BIN' sync unpair-all" >/dev/null 2>&1 || true
            fi
        done
        for cfg_file in /home/*/.config/clipboard-history/config.toml; do
            [ -f "$cfg_file" ] || continue
            home_dir="${cfg_file%/.config/clipboard-history/config.toml}"
            user_name="${home_dir##*/}"
            case "$SEEN_USERS" in
                *" $user_name "*) continue ;;
            esac
            if command -v runuser >/dev/null 2>&1; then
                timeout 5 runuser -u "$user_name" -- env HOME="$home_dir" "$CLI_BIN" sync unpair-all >/dev/null 2>&1 || true
            else
                timeout 5 su -s /bin/sh "$user_name" -c "HOME='$home_dir' '$CLI_BIN' sync unpair-all" >/dev/null 2>&1 || true
            fi
        done
    fi
fi
exit 0
EOF
chmod 755 "${BUILD_ROOT}/DEBIAN/prerm"

# Binaries
cp -f "${PROJECT_ROOT}/target/release/clipboard-history" "${BUILD_ROOT}/usr/bin/"
cp -f "${PROJECT_ROOT}/target/release/clipboard-history-daemon" "${BUILD_ROOT}/usr/bin/"
cp -f "${PROJECT_ROOT}/target/release/clipboard-history-gui" "${BUILD_ROOT}/usr/bin/"
chmod 755 "${BUILD_ROOT}/usr/bin/"*

# Desktop, Metainfo, Icon, Systemd, XDG Autostart
cp -f "${PROJECT_ROOT}/packaging/desktop/clipboard-history.desktop" "${BUILD_ROOT}/usr/share/applications/"
ln -sf clipboard-history.desktop "${BUILD_ROOT}/usr/share/applications/com.antigravity.ClipboardHistory.desktop"
mkdir -p "${BUILD_ROOT}/etc/xdg/autostart"
cp -f "${PROJECT_ROOT}/packaging/desktop/clipboard-history-autostart.desktop" "${BUILD_ROOT}/etc/xdg/autostart/"
cp -f "${PROJECT_ROOT}/packaging/desktop/clipboard-history.metainfo.xml" "${METAINFO_DIR:-${BUILD_ROOT}/usr/share/metainfo/}"
cp -f "${PROJECT_ROOT}/packaging/desktop/icons/clipboard-history.svg" "${BUILD_ROOT}/usr/share/icons/hicolor/scalable/apps/"
ln -sf clipboard-history.svg "${BUILD_ROOT}/usr/share/icons/hicolor/scalable/apps/com.antigravity.ClipboardHistory.svg"

for size in 16 24 32 48 64 128 256 512; do
    if [[ -f "${PROJECT_ROOT}/packaging/desktop/icons/hicolor/${size}x${size}/apps/clipboard-history.png" ]]; then
        mkdir -p "${BUILD_ROOT}/usr/share/icons/hicolor/${size}x${size}/apps"
        cp -f "${PROJECT_ROOT}/packaging/desktop/icons/hicolor/${size}x${size}/apps/clipboard-history.png" "${BUILD_ROOT}/usr/share/icons/hicolor/${size}x${size}/apps/"
    fi
done

cp -f "${PROJECT_ROOT}/packaging/systemd/clipboard-history.service" "${BUILD_ROOT}/usr/lib/systemd/user/"

dpkg-deb --build "${BUILD_ROOT}" "${PROJECT_ROOT}/target/${PACKAGE_NAME}.deb"
echo "Debian package successfully built at: ${PROJECT_ROOT}/target/${PACKAGE_NAME}.deb"
