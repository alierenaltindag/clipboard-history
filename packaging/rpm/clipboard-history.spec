Name:           clipboard-history
Version:        1.2.14
Release:        1%{?dist}
Summary:        High-performance Universal Clipboard History utility for Linux

License:        MIT or Apache-2.0
URL:            https://github.com/alierenaltindag/clipboard-history
Source0:        %{name}-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gcc
BuildRequires:  pkgconfig
BuildRequires:  libX11-devel
BuildRequires:  libXtst-devel

Requires:       libX11
Requires:       libXtst
Recommends:     wl-clipboard
Recommends:     xdotool
Recommends:     tesseract

%description
Modern Win+V clipboard alternative for Wayland and X11 desktop environments,
supporting rich text, images, file lists, and instant fuzzy search.

%prep
%autosetup

%build
cargo build --release --workspace

%install
rm -rf $RPM_BUILD_ROOT
mkdir -p $RPM_BUILD_ROOT%{_bindir}
mkdir -p $RPM_BUILD_ROOT%{_datadir}/applications
mkdir -p $RPM_BUILD_ROOT%{_datadir}/metainfo
mkdir -p $RPM_BUILD_ROOT%{_datadir}/icons/hicolor/scalable/apps
mkdir -p $RPM_BUILD_ROOT%{_sysconfdir}/xdg/autostart
mkdir -p $RPM_BUILD_ROOT%{_userunitdir}

install -m 755 target/release/clipboard-history $RPM_BUILD_ROOT%{_bindir}/
install -m 755 target/release/clipboard-history-daemon $RPM_BUILD_ROOT%{_bindir}/
install -m 755 target/release/clipboard-history-gui $RPM_BUILD_ROOT%{_bindir}/

install -m 644 packaging/desktop/clipboard-history.desktop $RPM_BUILD_ROOT%{_datadir}/applications/
ln -sf clipboard-history.desktop $RPM_BUILD_ROOT%{_datadir}/applications/com.antigravity.ClipboardHistory.desktop
install -m 644 packaging/desktop/clipboard-history-autostart.desktop $RPM_BUILD_ROOT%{_sysconfdir}/xdg/autostart/
install -m 644 packaging/desktop/clipboard-history.metainfo.xml $RPM_BUILD_ROOT%{_datadir}/metainfo/
install -m 644 packaging/desktop/icons/clipboard-history.svg $RPM_BUILD_ROOT%{_datadir}/icons/hicolor/scalable/apps/
cp -r packaging/desktop/icons/hicolor/* $RPM_BUILD_ROOT%{_datadir}/icons/hicolor/
install -m 644 packaging/systemd/clipboard-history.service $RPM_BUILD_ROOT%{_userunitdir}/

%preun
if [ "$1" -eq 0 ]; then
    CLI_BIN="%{_bindir}/clipboard-history"
    if [ -x "$CLI_BIN" ]; then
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

%files
%{_bindir}/clipboard-history
%{_bindir}/clipboard-history-daemon
%{_bindir}/clipboard-history-gui
%{_datadir}/applications/clipboard-history.desktop
%{_datadir}/applications/com.antigravity.ClipboardHistory.desktop
%{_sysconfdir}/xdg/autostart/clipboard-history-autostart.desktop
%{_datadir}/metainfo/clipboard-history.metainfo.xml
%{_datadir}/icons/hicolor/*/apps/clipboard-history.*
%{_userunitdir}/clipboard-history.service

%changelog
* Fri Oct 02 2026 Ali Eren Altındağ <alierenaltindaag@gmail.com> - 0.1.0-1
- Initial release
