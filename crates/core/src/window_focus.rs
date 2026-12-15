use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::debug;

struct WindowInfoCache {
    timestamp: Instant,
    ttl: Duration,
    info: Option<(String, String)>,
}

pub struct WindowFocusDetector {
    cache: Mutex<Option<WindowInfoCache>>,
    query_lock: Mutex<()>,
}

impl WindowFocusDetector {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(None),
            query_lock: Mutex::new(()),
        }
    }

    fn run_command_with_timeout(
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Option<std::process::Output> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let stdout_handle = child.stdout.take().map(|mut stdout| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf);
                buf
            })
        });

        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break None,
            }
        };

        let status = status?;
        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        Some(std::process::Output {
            status,
            stdout,
            stderr: Vec::new(),
        })
    }

    fn is_x11_env(
        display: Option<&str>,
        wayland_display: Option<&str>,
        session_type: Option<&str>,
    ) -> bool {
        let has_display = display.is_some_and(|v| !v.trim().is_empty());
        let has_wayland = wayland_display.is_some_and(|v| !v.trim().is_empty());
        let session_is_wayland =
            session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"));
        has_display && !has_wayland && !session_is_wayland
    }

    fn detect_is_x11() -> bool {
        let display = std::env::var("DISPLAY").ok();
        let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
        let session_type = std::env::var("XDG_SESSION_TYPE").ok();
        Self::is_x11_env(
            display.as_deref(),
            wayland_display.as_deref(),
            session_type.as_deref(),
        )
    }

    /// Queries the currently active window title and class if accessible (cached and singleflight-coalesced to avoid process storms).
    pub fn get_active_window_info(&self) -> Option<(String, String)> {
        if let Ok(guard) = self.cache.lock() {
            if let Some(ref entry) = *guard {
                if entry.timestamp.elapsed() < entry.ttl {
                    return entry.info.clone();
                }
            }
        }

        // Singleflight serialize concurrent queries so cache misses coalesce into 1 subprocess call
        let _query_guard = self.query_lock.lock().unwrap_or_else(|e| e.into_inner());

        if let Ok(guard) = self.cache.lock() {
            if let Some(ref entry) = *guard {
                if entry.timestamp.elapsed() < entry.ttl {
                    return entry.info.clone();
                }
            }
        }

        let is_x11 = Self::detect_is_x11();
        let res = if is_x11 {
            self.get_x11_active_window()
        } else {
            self.get_wayland_active_window()
        };

        let is_kde = !is_x11
            && std::env::var("XDG_CURRENT_DESKTOP")
                .or_else(|_| std::env::var("DESKTOP_SESSION"))
                .unwrap_or_default()
                .to_ascii_lowercase()
                .pipe_contains_kde();
        let ttl = if is_kde {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(500)
        };

        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some(WindowInfoCache {
                timestamp: Instant::now(),
                ttl,
                info: res.clone(),
            });
        }

        res
    }

    /// Checks if the active window matches any configured incognito/secret pattern.
    #[allow(dead_code)]
    pub fn is_incognito_active(&self, patterns: &[String]) -> bool {
        if let Some((title, class)) = self.get_active_window_info() {
            Self::matches_incognito_pattern(&title, &class, patterns)
        } else {
            false
        }
    }

    /// Evaluates whether a given window title or class matches configured incognito patterns.
    pub fn matches_incognito_pattern(title: &str, class: &str, patterns: &[String]) -> bool {
        if patterns.is_empty() {
            return false;
        }

        let title_lower = title.to_lowercase();
        let class_lower = class.to_lowercase();

        for pat in patterns {
            let clean_pat = pat.trim().trim_matches('*').to_lowercase();
            if !clean_pat.is_empty()
                && (title_lower.contains(&clean_pat) || class_lower.contains(&clean_pat))
            {
                debug!(
                    "Active window (title='{}', class='{}') matched incognito pattern '{}'",
                    title, class, pat
                );
                return true;
            }
        }

        false
    }

    /// Evaluates whether a window is a terminal emulator based on its window title and class / app_id.
    pub fn is_terminal_window(title: &str, class: &str) -> bool {
        let terminal_classes = [
            "alacritty",
            "kitty",
            "gnome-terminal",
            "gnome-terminal-server",
            "org.gnome.terminal",
            "org.gnome.console",
            "kgx",
            "ptyxis",
            "org.gnome.ptyxis",
            "xterm",
            "uxterm",
            "foot",
            "footclient",
            "wezterm",
            "wezterm-gui",
            "org.wezfurlong.wezterm",
            "konsole",
            "org.kde.konsole",
            "xfce4-terminal",
            "tilix",
            "terminator",
            "urxvt",
            "rxvt",
            "st",
            "st-256color",
            "hyper",
            "ghostty",
            "rio",
            "tabby",
            "contour",
            "blackbox",
            "warp",
            "warp-terminal",
            "guake",
            "yakuake",
            "tilda",
            "terminology",
            "pantheon-terminal",
            "lxterminal",
            "mate-terminal",
            "deepin-terminal",
            "qterminal",
            "x-terminal-emulator",
            "termite",
            "sakura",
        ];

        let gui_classes = [
            "firefox",
            "google-chrome",
            "chromium",
            "brave-browser",
            "brave",
            "vivaldi",
            "vivaldi-stable",
            "opera",
            "microsoft-edge",
            "epiphany",
            "tor-browser",
            "code",
            "code-oss",
            "vscodium",
            "jetbrains-idea",
            "webstorm",
            "rustrover",
            "pycharm",
            "clion",
            "goland",
            "idea",
            "android-studio",
            "sublime_text",
            "gedit",
            "org.gnome.nautilus",
            "nautilus",
            "slack",
            "discord",
            "vlc",
            "libreoffice-writer",
            "steam",
            "postman",
            "obs-studio",
            "distrobox",
            "fastfetch",
            "calibre",
            "blender",
            "gimp",
            "wireshark",
            "insomnia",
            "inkscape",
            "audacity",
            "transmission",
            "ghostwriter",
        ];

        let class_lower = class.trim().to_lowercase();
        if class_lower.is_empty() {
            let title_lower = title.trim().to_lowercase();
            if title_lower.is_empty() {
                return false;
            }
            for term in &terminal_classes {
                if title_lower == *term || title_lower.ends_with(&format!(" - {}", term)) {
                    return true;
                }
            }
            return false;
        }

        // Exclude all JetBrains family IDEs and variants
        if class_lower.starts_with("jetbrains") || class_lower.contains("jetbrains") {
            return false;
        }

        // Explicit GUI applications must not be classified as terminals
        for gui in &gui_classes {
            if class_lower == *gui
                || class_lower.starts_with(&format!("{}.", gui))
                || class_lower.ends_with(&format!(".{}", gui))
                || class_lower.contains(gui)
            {
                return false;
            }
        }

        let matches_term = |target: &str, term: &str| -> bool {
            if term.len() <= 3 {
                target == term
                    || target.starts_with(&format!("{}-", term))
                    || target.ends_with(&format!("-{}", term))
                    || target.starts_with(&format!("{}.", term))
                    || target.ends_with(&format!(".{}", term))
            } else {
                target == term
                    || target.starts_with(&format!("{}.", term))
                    || target.ends_with(&format!(".{}", term))
                    || target.starts_with(&format!("{}-", term))
                    || target.ends_with(&format!("-{}", term))
                    || target.contains(&format!("{}-", term))
                    || target.contains(&format!("-{}", term))
                    || target.contains(&format!(".{}", term))
            }
        };

        for term in &terminal_classes {
            if matches_term(&class_lower, term) {
                return true;
            }
            for part in class_lower.split_whitespace() {
                if matches_term(part, term) {
                    return true;
                }
            }
        }

        if class_lower.contains("terminal") || class_lower.contains("console") {
            return true;
        }

        false
    }

    fn get_x11_active_window(&self) -> Option<(String, String)> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};

        if let Ok((conn, screen_num)) = x11rb::connect(None) {
            if let Some(screen) = conn.setup().roots.get(screen_num) {
                let root = screen.root;

                if let (Ok(active_reply), Ok(wm_reply), Ok(utf8_reply)) = (
                    conn.intern_atom(false, b"_NET_ACTIVE_WINDOW"),
                    conn.intern_atom(false, b"_NET_WM_NAME"),
                    conn.intern_atom(false, b"UTF8_STRING"),
                ) {
                    if let (Ok(active_atom), Ok(wm_atom), Ok(utf8_atom)) = (
                        active_reply.reply().map(|r| r.atom),
                        wm_reply.reply().map(|r| r.atom),
                        utf8_reply.reply().map(|r| r.atom),
                    ) {
                        if let Ok(active_win_reply) =
                            conn.get_property(false, root, active_atom, AtomEnum::WINDOW, 0, 1)
                        {
                            if let Ok(rep) = active_win_reply.reply() {
                                if let Some(active_win) =
                                    rep.value32().and_then(|mut iter| iter.next())
                                {
                                    if active_win != 0 {
                                        let title = if let Ok(reply) = conn.get_property(
                                            false, active_win, wm_atom, utf8_atom, 0, 1024,
                                        ) {
                                            if let Ok(r) = reply.reply() {
                                                String::from_utf8_lossy(&r.value).to_string()
                                            } else {
                                                String::new()
                                            }
                                        } else {
                                            String::new()
                                        };

                                        let class = if let Ok(reply) = conn.get_property(
                                            false,
                                            active_win,
                                            AtomEnum::WM_CLASS,
                                            AtomEnum::STRING,
                                            0,
                                            1024,
                                        ) {
                                            if let Ok(r) = reply.reply() {
                                                String::from_utf8_lossy(&r.value).replace('\0', " ")
                                            } else {
                                                String::new()
                                            }
                                        } else {
                                            String::new()
                                        };

                                        return Some((title, class));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Fallback using xdotool if available
        if let Some(output) = Self::run_command_with_timeout(
            "xdotool",
            &["getactivewindow"],
            Duration::from_millis(250),
        ) {
            if output.status.success() {
                let win_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !win_id.is_empty() {
                    let title = Self::run_command_with_timeout(
                        "xdotool",
                        &["getwindowname", &win_id],
                        Duration::from_millis(250),
                    )
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default();
                    let class = Self::run_command_with_timeout(
                        "xprop",
                        &["-id", &win_id, "WM_CLASS"],
                        Duration::from_millis(250),
                    )
                    .filter(|o| o.status.success())
                    .map(|o| {
                        let out = String::from_utf8_lossy(&o.stdout);
                        if let Some(pos) = out.find('=') {
                            out[pos + 1..].replace(['"', ','], "").trim().to_string()
                        } else {
                            String::new()
                        }
                    })
                    .unwrap_or_default();
                    return Some((title, class));
                }
            }
        }
        None
    }

    fn get_wayland_active_window(&self) -> Option<(String, String)> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .or_else(|_| std::env::var("DESKTOP_SESSION"))
            .unwrap_or_default()
            .to_lowercase();

        // 1. Try hyprctl (Hyprland) - only if actually running on Hyprland
        if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() && which::which("hyprctl").is_ok() {
            if let Some(output) = Self::run_command_with_timeout(
                "hyprctl",
                &["activewindow", "-j"],
                Duration::from_millis(250),
            ) {
                if output.status.success() {
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                        let title = val["title"].as_str().unwrap_or_default().to_string();
                        let class = val["class"].as_str().unwrap_or_default().to_string();
                        if !title.is_empty() || !class.is_empty() {
                            return Some((title, class));
                        }
                    }
                }
            }
        }

        // 2. Try swaymsg (Sway) - only if SWAYSOCK is set
        if std::env::var("SWAYSOCK").is_ok() && which::which("swaymsg").is_ok() {
            if let Some(output) = Self::run_command_with_timeout(
                "swaymsg",
                &["-t", "get_tree"],
                Duration::from_millis(250),
            ) {
                if output.status.success() {
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                        if let Some((title, app_id)) = find_focused_sway_node(&val) {
                            return Some((title, app_id));
                        }
                    }
                }
            }
        }

        // 3. Try KDE Plasma via kdotool or legacy qdbus (Plasma 5 only; KWin.activeWindow removed in Plasma 6)
        if desktop.contains("kde") || desktop.contains("plasma") {
            if which::which("kdotool").is_ok() {
                if let Some(output) = Self::run_command_with_timeout(
                    "kdotool",
                    &["getactivewindow"],
                    Duration::from_millis(250),
                ) {
                    if output.status.success() {
                        let win_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
                        if !win_id.is_empty() {
                            let name = Self::run_command_with_timeout(
                                "kdotool",
                                &["getwindowname", &win_id],
                                Duration::from_millis(250),
                            )
                            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                            .unwrap_or_default();
                            let class = Self::run_command_with_timeout(
                                "kdotool",
                                &["getwindowclassname", &win_id],
                                Duration::from_millis(250),
                            )
                            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                            .unwrap_or_default();
                            if !name.is_empty() || !class.is_empty() {
                                return Some((name, class));
                            }
                        }
                    }
                }
            }

            let kde_major = std::env::var("KDE_SESSION_VERSION")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0);
            if kde_major < 6 {
                for qdbus_bin in ["qdbus6", "qdbus"] {
                    if which::which(qdbus_bin).is_err() {
                        continue;
                    }
                    let Some(output) = Self::run_command_with_timeout(
                        qdbus_bin,
                        &["org.kde.KWin", "/KWin", "org.kde.KWin.activeWindow"],
                        Duration::from_millis(250),
                    ) else {
                        continue;
                    };
                    if output.status.success() {
                        let win_name = String::from_utf8_lossy(&output.stdout).trim().to_string();
                        if !win_name.is_empty() {
                            return Some((win_name.clone(), win_name));
                        }
                    }
                }
            }
        }

        // 4. Try GNOME Shell Introspect via gdbus - only if running GNOME
        if desktop.contains("gnome") && which::which("gdbus").is_ok() {
            if let Some(output) = Self::run_command_with_timeout(
                "gdbus",
                &[
                    "call",
                    "--session",
                    "--dest",
                    "org.gnome.Shell.Introspect",
                    "--object-path",
                    "/org/gnome/Shell/Introspect",
                    "--method",
                    "org.gnome.Shell.Introspect.GetWindows",
                ],
                Duration::from_millis(250),
            ) {
                if output.status.success() {
                    let out_str = String::from_utf8_lossy(&output.stdout);
                    if let Some(focus_idx) = out_str
                        .find("'has-focus': <true>")
                        .or_else(|| out_str.find("'focus': <true>"))
                    {
                        let start = out_str[..focus_idx].rfind('{').unwrap_or(0);
                        let end = out_str[focus_idx..]
                            .find('}')
                            .map(|e| focus_idx + e)
                            .unwrap_or(out_str.len());
                        let dict_str = &out_str[start..end];
                        let title = extract_gdbus_string(dict_str, "title");
                        let class = extract_gdbus_string(dict_str, "wm-class")
                            .or_else(|| extract_gdbus_string(dict_str, "app-id"));
                        if title.is_some() || class.is_some() {
                            return Some((title.unwrap_or_default(), class.unwrap_or_default()));
                        }
                    }
                }
            }
        }

        // Never leak XWayland / X11 xdotool queries into a Wayland session.
        None
    }
}

trait KdeDesktopStrExt {
    fn pipe_contains_kde(&self) -> bool;
}

impl KdeDesktopStrExt for str {
    fn pipe_contains_kde(&self) -> bool {
        self.contains("kde") || self.contains("plasma")
    }
}

impl Default for WindowFocusDetector {
    fn default() -> Self {
        Self::new()
    }
}

fn find_focused_sway_node(val: &serde_json::Value) -> Option<(String, String)> {
    if val["focused"].as_bool().unwrap_or(false) {
        let name = val["name"].as_str().unwrap_or_default().to_string();
        let app_id = val["app_id"]
            .as_str()
            .or_else(|| val["window_properties"]["class"].as_str())
            .unwrap_or_default()
            .to_string();
        return Some((name, app_id));
    }

    if let Some(nodes) = val["nodes"].as_array() {
        for node in nodes {
            if let Some(res) = find_focused_sway_node(node) {
                return Some(res);
            }
        }
    }

    if let Some(floating) = val["floating_nodes"].as_array() {
        for node in floating {
            if let Some(res) = find_focused_sway_node(node) {
                return Some(res);
            }
        }
    }

    None
}

fn extract_gdbus_string(haystack: &str, key: &str) -> Option<String> {
    let key_pat = format!("'{}': <'", key);
    if let Some(pos) = haystack.find(&key_pat) {
        let remainder = &haystack[pos + key_pat.len()..];
        if let Some(end) = remainder.find('\'') {
            return Some(remainder[..end].to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_matches_incognito_pattern() {
        let patterns = vec![
            "*incognito*".to_string(),
            "*private browsing*".to_string(),
            "*tor browser*".to_string(),
            "*keepass*".to_string(),
        ];

        // Should match incognito title in Chrome/Chromium
        assert!(WindowFocusDetector::matches_incognito_pattern(
            "New Tab - Google Chrome (Incognito)",
            "google-chrome",
            &patterns
        ));

        // Should match Firefox private browsing
        assert!(WindowFocusDetector::matches_incognito_pattern(
            "Mozilla Firefox (Private Browsing)",
            "firefox",
            &patterns
        ));

        // Should match by window class
        assert!(WindowFocusDetector::matches_incognito_pattern(
            "Passwords Database",
            "org.keepassxc.KeePassXC",
            &patterns
        ));

        // Should not match regular window
        assert!(!WindowFocusDetector::matches_incognito_pattern(
            "Cargo.toml - ClipboardHistory - Visual Studio Code",
            "code",
            &patterns
        ));

        // Empty patterns should never match
        assert!(!WindowFocusDetector::matches_incognito_pattern(
            "Incognito Window",
            "chrome",
            &[]
        ));
    }

    #[test]
    fn test_find_focused_sway_node() {
        let tree_json = serde_json::json!({
            "nodes": [
                {
                    "nodes": [
                        {
                            "focused": false,
                            "name": "Terminal",
                            "app_id": "alacritty"
                        },
                        {
                            "focused": true,
                            "name": "Mozilla Firefox Private Browsing",
                            "app_id": "firefox"
                        }
                    ]
                }
            ]
        });

        let focused = find_focused_sway_node(&tree_json);
        assert_eq!(
            focused,
            Some((
                "Mozilla Firefox Private Browsing".to_string(),
                "firefox".to_string()
            ))
        );
    }

    #[test]
    fn test_is_terminal_window() {
        // Terminal emulators must match
        for term in &[
            "alacritty",
            "kitty",
            "gnome-terminal-server",
            "org.gnome.Terminal",
            "xterm",
            "foot",
            "konsole",
            "wezterm-gui",
            "ptyxis",
            "ghostty",
            "st-256color",
            "footclient",
            "org.kde.konsole",
            "tilix",
            "terminator",
        ] {
            assert!(
                WindowFocusDetector::is_terminal_window("", term),
                "Terminal '{}' should be detected",
                term
            );
        }

        // Case insensitivity
        for term in &["ALACRITTY", "Kitty", "Gnome-Terminal", "XTERM", "WezTerm"] {
            assert!(
                WindowFocusDetector::is_terminal_window("", term),
                "Terminal '{}' should be detected case-insensitively",
                term
            );
        }

        // Non-terminal GUI applications must NOT match
        for non_term in &[
            "firefox",
            "google-chrome",
            "chromium",
            "code",
            "jetbrains-idea",
            "jetbrains-webstorm",
            "jetbrains-pycharm",
            "vscodium",
            "code-oss",
            "steam",
            "postman",
            "obs-studio",
            "webstorm",
            "rustrover",
            "distrobox",
            "fastfetch",
            "gedit",
            "org.gnome.Nautilus",
            "slack",
            "discord",
        ] {
            assert!(
                !WindowFocusDetector::is_terminal_window("Terminal Guide", non_term),
                "App '{}' should NOT be detected as terminal",
                non_term
            );
        }

        // Short terminals must match accurately
        for short_term in &["st", "rio", "kgx"] {
            assert!(
                WindowFocusDetector::is_terminal_window("", short_term),
                "Short terminal '{}' should be detected",
                short_term
            );
        }

        // Fallback by title when class is empty
        assert!(WindowFocusDetector::is_terminal_window("alacritty", ""));
        assert!(WindowFocusDetector::is_terminal_window(
            "bash - alacritty",
            ""
        ));

        // Empty title and class
        assert!(!WindowFocusDetector::is_terminal_window("", ""));
    }

    #[test]
    fn test_is_x11_env_detection() {
        assert!(WindowFocusDetector::is_x11_env(
            Some(":0"),
            None,
            Some("x11")
        ));
        assert!(!WindowFocusDetector::is_x11_env(
            Some(":0"),
            Some("wayland-0"),
            Some("wayland")
        ));
        assert!(!WindowFocusDetector::is_x11_env(
            Some(":0"),
            None,
            Some("Wayland")
        ));
        assert!(!WindowFocusDetector::is_x11_env(None, None, Some("x11")));
    }
}
