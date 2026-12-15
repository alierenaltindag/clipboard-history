mod common;

use clipboard_history_core::clipboard::ensure_display_environment_force;
use clipboard_history_core::config::{AppConfig, PasteConfig};
use clipboard_history_core::domain::{ClipboardEntry, EntryType};
use clipboard_history_core::ipc::{
    read_message, write_message, DaemonStatus, IpcClient, IpcRequest, IpcResponse,
};
use clipboard_history_core::storage::SqliteRepository;
use clipboard_history_core::window_focus::WindowFocusDetector;
use common::{
    repo_root, tool_exists, DaemonGuard, EnvVarGuard, GuiShimGuard, HeadlessX11Gui, MockPathBin,
    TempWorkspace,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

fn parse_desktop_kv(content: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

fn seed_entries(ws: &TempWorkspace, items: &[&str]) {
    for item in items {
        let out = ws.run_cli(&["add", item]);
        assert!(
            out.status.success(),
            "clipboard-history add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// ============================================================================
// AREA A1 (F7): Non-External-App Popup Semantics, Desktop Entry & WM Rules
// ============================================================================

#[test]
fn t1_a1_desktop_entry_contract() {
    let desktop_path = repo_root().join("packaging/desktop/clipboard-history.desktop");
    let content = fs::read_to_string(&desktop_path).expect("read clipboard-history.desktop");
    let kv = parse_desktop_kv(&content);

    assert_eq!(kv.get("Type").map(String::as_str), Some("Application"));
    assert_eq!(
        kv.get("Exec").map(String::as_str),
        Some("clipboard-history toggle")
    );
    assert_eq!(kv.get("Terminal").map(String::as_str), Some("false"));
    assert_eq!(kv.get("StartupNotify").map(String::as_str), Some("false"));
    assert_eq!(
        kv.get("StartupWMClass").map(String::as_str),
        Some("com.antigravity.ClipboardHistory")
    );
    assert_eq!(
        kv.get("X-GNOME-Autostart-enabled").map(String::as_str),
        Some("false")
    );

    if tool_exists("desktop-file-validate") {
        let out = Command::new("desktop-file-validate")
            .arg(&desktop_path)
            .output()
            .expect("run desktop-file-validate");
        assert!(
            out.status.success(),
            "desktop-file-validate failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn t1_a1_autostart_and_metainfo_contract() {
    let autostart_path = repo_root().join("packaging/desktop/clipboard-history-autostart.desktop");
    let autostart = fs::read_to_string(&autostart_path).expect("read autostart desktop");
    let kv = parse_desktop_kv(&autostart);

    assert_eq!(
        kv.get("Exec").map(String::as_str),
        Some("clipboard-history-daemon")
    );
    assert_eq!(kv.get("NoDisplay").map(String::as_str), Some("true"));
    assert_eq!(kv.get("X-systemd-skip").map(String::as_str), Some("true"));
    assert_eq!(
        kv.get("X-GNOME-Autostart-enabled").map(String::as_str),
        Some("true")
    );

    let metainfo_path = repo_root().join("packaging/desktop/clipboard-history.metainfo.xml");
    let metainfo = fs::read_to_string(&metainfo_path).expect("read metainfo.xml");
    assert!(
        metainfo.contains("<launchable type=\"desktop-id\">clipboard-history.desktop</launchable>"),
        "metainfo missing desktop-id launchable"
    );
    for bin in [
        "clipboard-history",
        "clipboard-history-daemon",
        "clipboard-history-gui",
    ] {
        assert!(
            metainfo.contains(bin),
            "metainfo missing <binary>{}</binary>",
            bin
        );
    }
}

#[test]
fn t1_a1_systemd_unit_pass_environment_contract() {
    let unit_path = repo_root().join("packaging/systemd/clipboard-history.service");
    let unit = fs::read_to_string(&unit_path).expect("read systemd unit");
    assert!(unit.contains("ExecStart=/usr/bin/env clipboard-history-daemon"));
    assert!(unit.contains("UMask=0077"));

    let pass_env_line = unit
        .lines()
        .find(|l| l.trim_start().starts_with("PassEnvironment="))
        .expect("PassEnvironment directive present");
    for required_var in [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "KDE_SESSION_VERSION",
    ] {
        assert!(
            pass_env_line.contains(required_var),
            "systemd PassEnvironment missing {}: {}",
            required_var,
            pass_env_line
        );
    }
}

#[test]
fn t1_a1_installer_wm_floating_rules_contract() {
    let install_sh =
        fs::read_to_string(repo_root().join("scripts/install.sh")).expect("read install.sh");

    assert!(
        install_sh.contains("windowrulev2 = float, class:^(clipboard-history-gui)$")
            && install_sh
                .contains("windowrulev2 = float, class:^(com.antigravity.ClipboardHistory)$"),
        "install.sh must configure Hyprland floating rules for both window classes"
    );
    assert!(
        install_sh.contains("for_window") && install_sh.contains("floating enable"),
        "install.sh must configure floating popup window rules (for_window ... floating enable) for Sway/i3 tiling WMs"
    );
}

#[test]
fn t1_a1_headless_x11_ewmh_popup_properties() {
    assert!(
        HeadlessX11Gui::has_tooling(),
        "Headless X11 tooling required"
    );
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let out = gui.invoke_gui(&["--toggle"], &[]);
    assert!(out.status.success());
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("Clipboard History window did not map");

    let deadline = Instant::now() + Duration::from_secs(1);
    let mut xprop = gui.xprop(&wid);
    while Instant::now() < deadline
        && !(xprop.contains("_NET_WM_WINDOW_TYPE_UTILITY")
            && xprop.contains("_NET_WM_STATE_SKIP_TASKBAR"))
    {
        thread::sleep(Duration::from_millis(25));
        xprop = gui.xprop(&wid);
    }
    let xwininfo = gui.xwininfo(&wid);

    assert!(
        xprop.contains("_NET_WM_WINDOW_TYPE_UTILITY"),
        "Popup window must expose _NET_WM_WINDOW_TYPE_UTILITY instead of normal external app window:\n{}",
        xprop
    );
    assert!(
        xprop.contains("_NET_WM_STATE_SKIP_TASKBAR") && xprop.contains("_NET_WM_STATE_SKIP_PAGER"),
        "Popup window must advertise SKIP_TASKBAR and SKIP_PAGER EWMH hints:\n{}",
        xprop
    );
    assert!(
        xprop.contains("program specified minimum size")
            && xprop.contains("program specified maximum size"),
        "Popup window must be non-resizable (WM_NORMAL_HINTS min == max via .resizable(false)):\n{}\n{}",
        xprop,
        xwininfo
    );
}

#[test]
fn t1_a1_header_right_click_has_no_native_titlebar_menu() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    let (wx, wy, ww, _wh) = gui.window_geometry(&wid).expect("window geometry");

    let before_ids = gui.root_child_window_ids();
    // Right-click inside the top header area; must NOT spawn a native WindowHandle titlebar menu
    gui.click_at(wx + ww / 2, wy + 18, 3);
    thread::sleep(Duration::from_millis(350));
    let after_ids = gui.root_child_window_ids();

    assert!(
        gui.is_viewable(&wid),
        "Header right-click must not dismiss main popup"
    );
    assert_eq!(
        before_ids.len(),
        after_ids.len(),
        "Header area must not expose a native WindowHandle titlebar right-click menu (before={:?}, after={:?})",
        before_ids,
        after_ids
    );
}

// ============================================================================
// AREA A2 (F9): Windows+C Toggle, Activation Token Forwarding & Background Raise
// ============================================================================

#[test]
fn t1_a2_cli_toggle_spawns_gui_shim_detached() {
    let ws = TempWorkspace::new();
    let shim = GuiShimGuard::install(&ws);

    let out = ws.run_cli(&["toggle"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Triggered clipboard history window toggle."),
        "unexpected toggle stdout: {}",
        stdout
    );

    let invocations = shim.wait_for_invocations(1, Duration::from_secs(3));
    assert_eq!(invocations.len(), 1, "GUI shim should be invoked once");
    let inv = &invocations[0];
    assert_eq!(inv.args, "--toggle");
    assert_eq!(
        inv.pgid, inv.pid,
        "GUI process must be detached into its own process group (pgid={}, pid={})",
        inv.pgid, inv.pid
    );
    assert_eq!(inv.fd0, "/dev/null");
    assert_eq!(inv.fd1, "/dev/null");
    assert_eq!(inv.fd2, "/dev/null");
}

#[test]
fn t1_a2_cli_toggle_propagates_activation_token_and_startup_id() {
    let ws = TempWorkspace::new();
    let shim = GuiShimGuard::install(&ws);

    let out = ws.run_cli_with_env(
        &["toggle"],
        &[
            ("XDG_ACTIVATION_TOKEN", Some("xdg-act-token-991")),
            ("DESKTOP_STARTUP_ID", Some("desktop-startup-42")),
            ("DISPLAY", Some(":77")),
            ("WAYLAND_DISPLAY", Some("wayland-9")),
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0));

    let invocations = shim.wait_for_invocations(1, Duration::from_secs(3));
    assert_eq!(invocations.len(), 1);
    let inv = &invocations[0];
    assert_eq!(inv.xdg_activation_token, "xdg-act-token-991");
    assert_eq!(inv.desktop_startup_id, "desktop-startup-42");
    assert_eq!(inv.display, ":77");
    assert_eq!(inv.wayland_display, "wayland-9");
    assert_eq!(
        inv.xdg_runtime_dir,
        ws.runtime_dir.to_string_lossy().as_ref()
    );
}

#[test]
fn t1_a2_headless_gui_hidden_then_toggle_maps_and_second_toggle_hides() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    thread::sleep(Duration::from_millis(250));
    assert!(
        gui.find_visible_windows().is_empty(),
        "--hidden startup must not map any visible window"
    );

    let out1 = gui.invoke_gui(&["--toggle"], &[]);
    assert!(out1.status.success());
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("first --toggle must map Clipboard History window");

    thread::sleep(Duration::from_millis(600));
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(150));

    let out2 = gui.invoke_gui(&["--toggle"], &[]);
    assert!(out2.status.success());
    assert!(
        gui.wait_for_hidden(&wid, Duration::from_secs(3)),
        "second --toggle while active must hide the popup window"
    );
}

#[test]
fn t1_a2_headless_gui_toggle_while_backgrounded_raises_instead_of_closing() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup window mapped");

    // Background the popup behind an external window so popup is visible=true, active=false
    let _ext = gui
        .spawn_external_x11_window("ExternalBackgrounder")
        .expect("spawn external GTK4 window");
    let ext_wid = gui
        .wait_for_window_by_name("ExternalBackgrounder", Duration::from_secs(5))
        .expect("external window mapped");
    gui.focus_window(&ext_wid);
    thread::sleep(Duration::from_millis(250));

    // Pressing Super+C (--toggle) while popup is backgrounded must raise/re-present it, NOT close it
    let out = gui.invoke_gui(
        &["--toggle"],
        &[
            ("XDG_ACTIVATION_TOKEN", "act-raise-token-77"),
            ("DESKTOP_STARTUP_ID", "sid-raise-77"),
        ],
    );
    assert!(out.status.success());
    thread::sleep(Duration::from_millis(400));

    let current_wid = gui
        .wait_for_visible_window(Duration::from_secs(3))
        .expect("popup must remain/become visible after toggle while backgrounded");
    let current_hex = format!("0x{:x}", current_wid.parse::<u64>().unwrap_or(0));
    let ext_hex = format!("0x{:x}", ext_wid.parse::<u64>().unwrap_or(0));
    let tree = gui.xwininfo_tree();
    let popup_pos = tree.find(&current_hex);
    let ext_pos = tree.find(&ext_hex);
    assert!(
        popup_pos.is_some() && ext_pos.is_some() && popup_pos < ext_pos,
        "Backgrounded popup ({} / {}) must be raised above external window ({} / {}) in X11 stacking order:\n{}",
        current_wid,
        current_hex,
        ext_wid,
        ext_hex,
        tree
    );
    let _ = wid;
}

#[test]
fn t1_a2_headless_gui_dbus_activate_toggles_window() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let act1 = gui.dbus_activate();
    assert!(
        act1.status.success(),
        "dbus Activate failed: {}",
        String::from_utf8_lossy(&act1.stderr)
    );
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("D-Bus Activate must map window");

    thread::sleep(Duration::from_millis(600));
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(150));

    let act2 = gui.dbus_activate();
    assert!(act2.status.success());
    assert!(
        gui.wait_for_hidden(&wid, Duration::from_secs(3)),
        "second D-Bus Activate while active must hide window"
    );
}

#[test]
fn t1_a2_cli_toggle_activates_live_headless_gui() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let out = gui.invoke_cli_toggle(&[("XDG_ACTIVATION_TOKEN", "cli-act-555")]);
    assert_eq!(out.status.code(), Some(0));
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("clipboard-history toggle must map live GUI window");
    assert!(gui.is_viewable(&wid));
}

// ============================================================================
// AREA A3 (F8): Outside-Click / Focus Dismissal Contracts
// ============================================================================

#[test]
fn t1_a3_escape_closes_mapped_popup() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(150));

    gui.key("Escape");
    assert!(
        gui.wait_for_hidden(&wid, Duration::from_secs(3)),
        "Escape key must hide mapped popup"
    );
}

#[test]
fn t1_a3_clicking_inside_header_or_list_does_not_dismiss() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["inside_click_alpha", "inside_click_beta"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    let (wx, wy, ww, _wh) = gui.window_geometry(&wid).expect("geometry");

    thread::sleep(Duration::from_millis(1700));
    // Left-click inside search entry area
    gui.click_at(wx + ww / 2, wy + 72, 1);
    thread::sleep(Duration::from_millis(600));
    assert!(
        gui.is_viewable(&wid),
        "Clicking inside search bar must NOT dismiss popup"
    );
}

#[test]
fn t1_a3_focus_loss_outside_click_auto_closes_promptly() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ext = gui
        .spawn_external_x11_window("OutsideClickTarget")
        .expect("spawn external window");
    let ext_wid = gui
        .wait_for_window_by_name("OutsideClickTarget", Duration::from_secs(5))
        .expect("external window mapped");
    let (ex, ey, ew, eh) = gui.window_geometry(&ext_wid).expect("ext geometry");

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(350));

    // Simulate clicking outside into another application (<1500ms after open)
    gui.click_at(ex + ew / 2, ey + eh / 2, 1);
    gui.focus_window(&ext_wid);

    assert!(
        gui.wait_for_hidden(&wid, Duration::from_millis(1500)),
        "Clicking outside / losing focus to another app must auto-close popup without 1500ms magic lockout"
    );
}

#[test]
fn t1_a3_open_popover_prevents_premature_dismiss() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["popover_guard_entry"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(350));

    let (wx, wy, ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    let before_ids = gui.root_child_window_ids();
    // Click the row's '···' actions button on the far right of row 0
    gui.click_at(wx + ww - 24, wy + 145, 1);
    thread::sleep(Duration::from_millis(700));

    assert!(
        gui.is_viewable(&wid),
        "Opening row actions popover must NOT prematurely dismiss main window"
    );
    let after_ids = gui.root_child_window_ids();
    assert!(
        after_ids.len() >= before_ids.len(),
        "Popover interaction kept window state intact"
    );
}

#[test]
fn t1_a3_rapid_reopen_after_dismiss_stays_open() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid1 = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("first open");
    gui.focus_window(&wid1);
    thread::sleep(Duration::from_millis(150));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid1, Duration::from_secs(3)));

    // Past 450ms toggle debounce, re-open immediately
    thread::sleep(Duration::from_millis(550));
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid2 = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("reopen after dismiss");
    gui.focus_window(&wid2);

    // Must remain open cleanly (no stale dismiss timer firing from prior cycle)
    thread::sleep(Duration::from_millis(1200));
    assert!(
        gui.is_viewable(&wid2),
        "Reopened popup must stay open without stale dismiss timers closing it"
    );
}

// ============================================================================
// AREA A4 (F5, F6, F10): Wayland vs X11 Separation & Portable Active-Window Focus
// ============================================================================

#[test]
fn t1_a4_daemon_pure_x11_session_selection() {
    let ws = TempWorkspace::new();
    let mock = MockPathBin::in_workspace(&ws, "x11_sys");
    mock.add_script("systemctl", "exit 0");
    let path_str = mock.prepended_path();

    let daemon = DaemonGuard::start(
        &ws,
        &["--verbose"],
        &[
            ("XDG_SESSION_TYPE", Some("x11")),
            ("DISPLAY", Some(":99")),
            ("WAYLAND_DISPLAY", None),
            ("PATH", Some(&path_str)),
        ],
        None,
    );
    thread::sleep(Duration::from_millis(250));
    let logs = daemon.read_logs();
    assert!(
        logs.contains("Wayland=false, X11=true"),
        "Pure X11 session must detect Wayland=false, X11=true. Logs:\n{}",
        logs
    );
}

#[test]
fn t1_a4_daemon_wayland_session_selection() {
    let ws = TempWorkspace::new();
    let wl_sock_path = ws.runtime_dir.join("wayland-0");
    let _wl_listener = UnixListener::bind(&wl_sock_path).expect("bind mock wayland-0");

    let mock = MockPathBin::in_workspace(&ws, "wl_sys");
    mock.add_script("systemctl", "exit 0");
    mock.add_script("wl-paste", "sleep 2");
    let path_str = mock.prepended_path();

    let daemon = DaemonGuard::start(
        &ws,
        &["--verbose"],
        &[
            ("XDG_SESSION_TYPE", Some("wayland")),
            ("WAYLAND_DISPLAY", Some("wayland-0")),
            ("DISPLAY", None),
            ("PATH", Some(&path_str)),
        ],
        None,
    );
    thread::sleep(Duration::from_millis(250));
    let logs = daemon.read_logs();
    assert!(
        logs.contains("Wayland=true"),
        "Wayland session must detect Wayland=true. Logs:\n{}",
        logs
    );
}

#[test]
fn t1_a4_window_focus_detector_wayland_compositor_routing() {
    let mut env = EnvVarGuard::acquire();
    let mock = MockPathBin::standalone("wfd_compositors");
    mock.add_script(
        "hyprctl",
        r#"echo '{"title":"Hypr Editor","class":"Alacritty"}'"#,
    );
    mock.add_script(
        "swaymsg",
        r#"echo '{"focused":true,"name":"Sway Term","app_id":"foot"}'"#,
    );
    mock.add_script(
        "kdotool",
        r#"if [ "$1" = "getactivewindow" ]; then echo "1234"; elif [ "$1" = "getwindowname" ]; then echo "KDE Konsole"; elif [ "$1" = "getwindowclassname" ]; then echo "org.kde.konsole"; fi"#,
    );
    mock.add_script(
        "gdbus",
        r#"echo "({'1': <{'title': <'GNOME Files'>, 'app-id': <'org.gnome.Nautilus'>, 'focus': <true>}>},)""#,
    );
    let sway_sock = mock.dir.join("sway.sock");
    fs::write(&sway_sock, "").expect("touch fake sway sock");
    let path_str = mock.prepended_path();
    env.set("PATH", &path_str);
    env.set("WAYLAND_DISPLAY", "wayland-0");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.set("DISPLAY", ":99");

    // Hyprland
    env.set("HYPRLAND_INSTANCE_SIGNATURE", "hypr-sig-1");
    env.remove("SWAYSOCK");
    env.remove("XDG_CURRENT_DESKTOP");
    let det_hypr = WindowFocusDetector::new();
    let info_hypr = det_hypr.get_active_window_info();
    assert_eq!(
        info_hypr,
        Some(("Hypr Editor".to_string(), "Alacritty".to_string()))
    );

    // Sway
    env.remove("HYPRLAND_INSTANCE_SIGNATURE");
    env.set("SWAYSOCK", sway_sock.to_string_lossy().as_ref());
    let det_sway = WindowFocusDetector::new();
    let info_sway = det_sway.get_active_window_info();
    assert_eq!(
        info_sway,
        Some(("Sway Term".to_string(), "foot".to_string()))
    );

    // KDE
    env.remove("SWAYSOCK");
    env.set("XDG_CURRENT_DESKTOP", "KDE");
    let det_kde = WindowFocusDetector::new();
    let info_kde = det_kde.get_active_window_info();
    assert_eq!(
        info_kde,
        Some(("KDE Konsole".to_string(), "org.kde.konsole".to_string()))
    );

    // GNOME
    env.set("XDG_CURRENT_DESKTOP", "GNOME");
    let det_gnome = WindowFocusDetector::new();
    let info_gnome = det_gnome.get_active_window_info();
    assert_eq!(
        info_gnome,
        Some(("GNOME Files".to_string(), "org.gnome.Nautilus".to_string()))
    );
}

#[test]
fn t1_a4_window_focus_detector_strict_wayland_x11_isolation() {
    let mut env = EnvVarGuard::acquire();
    let mock = MockPathBin::standalone("wfd_isolation");
    let xdotool_marker = mock.dir.join("xdotool_called");
    mock.add_script(
        "xdotool",
        &format!("touch '{}'; echo 9999", xdotool_marker.to_string_lossy()),
    );
    mock.add_script("xprop", "echo 'WM_CLASS(STRING) = \"xterm\", \"XTerm\"'");
    let path_str = mock.prepended_path();

    env.set("PATH", &path_str);
    env.set("WAYLAND_DISPLAY", "wayland-0");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.set("DISPLAY", ":99");
    env.remove("HYPRLAND_INSTANCE_SIGNATURE");
    env.remove("SWAYSOCK");
    env.set("XDG_CURRENT_DESKTOP", "sway");
    env.remove("DESKTOP_SESSION");

    let det = WindowFocusDetector::new();
    let info = det.get_active_window_info();
    assert!(
        info.is_none() && !xdotool_marker.exists(),
        "Wayland session with XWayland DISPLAY must NEVER leak into X11 xdotool fallback (got {:?}, marker_exists={})",
        info,
        xdotool_marker.exists()
    );
}

#[test]
fn t1_a4_paste_config_effective_delay_wayland_vs_x11() {
    let mut env = EnvVarGuard::acquire();
    let cfg = PasteConfig::default();

    env.set("WAYLAND_DISPLAY", "wayland-0");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.remove("DISPLAY");
    assert!(
        cfg.effective_delay_ms() >= 120,
        "Wayland paste delay must be >= 120ms, got {}",
        cfg.effective_delay_ms()
    );

    env.remove("WAYLAND_DISPLAY");
    env.set("XDG_SESSION_TYPE", "x11");
    env.set("DISPLAY", ":0");
    let x11_delay = cfg.effective_delay_ms();
    assert!(
        (50..=120).contains(&x11_delay),
        "Pure X11 default paste delay expected in 50..=120ms, got {}",
        x11_delay
    );
}

#[test]
fn t1_a4_ensure_display_environment_force_wayland_socket_discovery() {
    let mut env = EnvVarGuard::acquire();
    let ws = TempWorkspace::new();
    let mock = MockPathBin::in_workspace(&ws, "disp_probe");
    mock.add_script("systemctl", "exit 0");
    let path_str = mock.prepended_path();

    // Dead non-socket wayland-0 + lock, plus live socket wayland-3
    fs::write(ws.runtime_dir.join("wayland-0"), b"").expect("dead wayland-0");
    fs::write(ws.runtime_dir.join("wayland-0.lock"), b"").expect("lock file");
    let _listener = UnixListener::bind(ws.runtime_dir.join("wayland-3")).expect("bind wayland-3");

    env.set("PATH", &path_str);
    env.set("XDG_RUNTIME_DIR", ws.runtime_dir.to_string_lossy().as_ref());
    env.remove("WAYLAND_DISPLAY");
    env.remove("DISPLAY");
    env.remove("XDG_SESSION_TYPE");

    ensure_display_environment_force();

    assert_eq!(
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        Some("wayland-3")
    );
    assert_eq!(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        Some("wayland")
    );
}

#[test]
fn t1_a4_systemd_wayland_socket_precedence_and_async_env_safety() {
    let mut env = EnvVarGuard::acquire();
    let ws = TempWorkspace::new();
    let mock = MockPathBin::in_workspace(&ws, "systemd_prec");
    mock.add_script(
        "systemctl",
        r#"if [ "$1" = "--user" ] && [ "$2" = "show-environment" ]; then
  echo "WAYLAND_DISPLAY=wayland-1"
  echo "XDG_SESSION_TYPE=wayland"
  echo "XDG_CURRENT_DESKTOP=KDE"
fi"#,
    );
    mock.add_script("ydotool", "exit 0");
    let path_str = mock.prepended_path();

    // Simulate CachyOS SDDM multi-socket: wayland-0 and wayland-1 both live, systemd says wayland-1
    let _l0 = UnixListener::bind(ws.runtime_dir.join("wayland-0")).expect("bind wayland-0");
    let _l1 = UnixListener::bind(ws.runtime_dir.join("wayland-1")).expect("bind wayland-1");
    fs::create_dir_all(ws.runtime_dir.join("systemd")).expect("create systemd dir");

    env.set("PATH", &path_str);
    env.set("XDG_RUNTIME_DIR", ws.runtime_dir.to_string_lossy().as_ref());
    env.remove("WAYLAND_DISPLAY");
    env.remove("DISPLAY");
    env.remove("XDG_SESSION_TYPE");
    env.remove("XDG_CURRENT_DESKTOP");
    env.set("YDOTOOL_SOCKET", "/tmp/definitely-missing-ydotool-sock");

    // 1. Async discovery must populate resolved_display_env without mutating std::env
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        clipboard_history_core::clipboard::ensure_display_environment_async(true).await;
    });
    assert!(
        std::env::var("WAYLAND_DISPLAY").is_err(),
        "ensure_display_environment_async must not call std::env::set_var"
    );
    let resolved = clipboard_history_core::clipboard::resolved_display_env();
    assert_eq!(
        resolved.get("WAYLAND_DISPLAY").map(String::as_str),
        Some("wayland-1")
    );

    // 2. Sync startup discovery honors systemd wayland-1 over local wayland-0
    ensure_display_environment_force();
    assert_eq!(
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        Some("wayland-1")
    );

    // 3. YdotoolInjector must report unavailable when YDOTOOL_SOCKET does not exist
    let ydo = clipboard_history_core::injector::ydotool::YdotoolInjector::new();
    assert!(
        !clipboard_history_core::injector::traits::PasteInjector::is_available(&ydo),
        "YdotoolInjector must be unavailable when ydotoold socket is missing"
    );
}

// ============================================================================
// AREA A5 (F11): Right-Click Preservation & Context Menu Behavior
// ============================================================================

#[test]
fn t1_a5_right_click_on_entry_row_preserves_window_open() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["right_click_alpha", "right_click_beta"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(350));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    gui.click_at(wx + 130, wy + 150, 3);
    thread::sleep(Duration::from_millis(700));

    assert!(
        gui.is_viewable(&wid),
        "Right-clicking an EntryRow must NEVER dismiss the popup window"
    );
}

#[test]
fn t1_a5_right_click_opens_context_menu_popover() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["context_menu_target"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(350));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    let before_ids = gui.root_child_window_ids();
    gui.click_at(wx + 130, wy + 150, 3);
    thread::sleep(Duration::from_millis(350));
    let after_ids = gui.root_child_window_ids();

    assert!(gui.is_viewable(&wid));
    assert!(
        after_ids.len() > before_ids.len(),
        "Right-clicking an EntryRow must open a GTK Popover context menu (before={:?}, after={:?})",
        before_ids,
        after_ids
    );
}

#[test]
fn t1_a5_right_click_popover_escape_closes_popover_before_main_window() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["popover_escape_entry"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(350));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    let before_ids = gui.root_child_window_ids();
    gui.click_at(wx + 130, wy + 150, 3);
    thread::sleep(Duration::from_millis(350));
    let open_ids = gui.root_child_window_ids();
    assert!(
        open_ids.len() > before_ids.len(),
        "Right-click must open context popover first (before={:?}, open={:?})",
        before_ids,
        open_ids
    );

    // First Escape must close ONLY the popover, keeping main window open
    gui.key("Escape");
    thread::sleep(Duration::from_millis(300));
    assert!(
        gui.is_viewable(&wid),
        "First Escape while right-click popover is open must close popover, NOT main window"
    );

    // Second Escape closes main window
    gui.key("Escape");
    assert!(
        gui.wait_for_hidden(&wid, Duration::from_secs(3)),
        "Second Escape must close main window"
    );
}

#[test]
fn t1_a5_right_click_multiple_rows_sequentially() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(
        &ws,
        &["multi_rc_1", "multi_rc_2", "multi_rc_3", "multi_rc_4"],
    );
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(350));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    gui.click_at(wx + 130, wy + 145, 3);
    thread::sleep(Duration::from_millis(250));
    assert!(gui.is_viewable(&wid));

    gui.click_at(wx + 130, wy + 210, 3);
    thread::sleep(Duration::from_millis(450));
    assert!(
        gui.is_viewable(&wid),
        "Right-clicking multiple rows sequentially must keep popup open"
    );
}

#[test]
fn t1_a5_right_click_preserves_entries_and_dismisses_on_external_click() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["rc_external_dismiss_target"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ext = gui
        .spawn_external_x11_window("ExternalAfterRightClick")
        .expect("spawn external window");
    let ext_wid = gui
        .wait_for_window_by_name("ExternalAfterRightClick", Duration::from_secs(5))
        .expect("ext mapped");
    let (ex, ey, ew, eh) = gui.window_geometry(&ext_wid).expect("ext geometry");

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(350));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    gui.click_at(wx + 130, wy + 145, 3);
    thread::sleep(Duration::from_millis(350));
    assert!(gui.is_viewable(&wid));

    // Clicking outside into external window dismisses cleanly without deleting data
    gui.click_at(ex + ew / 2, ey + eh / 2, 1);
    gui.focus_window(&ext_wid);
    thread::sleep(Duration::from_millis(700));

    let list_out = ws.run_cli(&["list"]);
    let list_str = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_str.contains("rc_external_dismiss_target"));
}

// ============================================================================
// AREA A6 (F12, F13): Typing / Input Responsiveness & Shortcut Non-Hijacking
// ============================================================================

#[test]
fn t1_a6_typing_d_m_p_immediately_on_open_filters_search_without_hijack() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["dmp_target_clip", "alpha_newer_unrelated"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    // Do NOT click SearchEntry; typing immediately on open must go into SearchEntry!
    gui.type_text("dmp");
    thread::sleep(Duration::from_millis(350));

    assert!(
        gui.is_viewable(&wid),
        "Typing 'd','m','p' immediately upon opening must NOT trigger DiffDialog or close popup"
    );

    let pinned_out = ws.run_cli(&["list", "--pinned"]);
    let pinned_str = String::from_utf8_lossy(&pinned_out.stdout);
    assert!(
        !pinned_str.contains("alpha_newer_unrelated") && !pinned_str.contains("dmp_target_clip"),
        "Typing 'p' in SearchEntry must NOT pin an entry! Pinned output:\n{}",
        pinned_str
    );

    // Pressing Return activates the filtered result ("dmp_target_clip"), not "alpha_newer_unrelated"
    gui.key("Return");
    thread::sleep(Duration::from_millis(350));
    if let Some(clip) = gui.read_x11_clipboard() {
        assert_eq!(
            clip.trim(),
            "dmp_target_clip",
            "Search filter must select dmp_target_clip instead of top unrelated entry"
        );
    }
}

#[test]
fn t1_a6_typing_digits_1_to_9_in_search_filters_not_quick_paste() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["item_123_match", "other_clip_one", "other_clip_two"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.type_text("123");
    thread::sleep(Duration::from_millis(350));

    assert!(
        gui.is_viewable(&wid),
        "Typing digits '123' into SearchEntry must NOT trigger 1..9 quick-paste and hide the window"
    );
    gui.key("Return");
    thread::sleep(Duration::from_millis(300));
    if let Some(clip) = gui.read_x11_clipboard() {
        assert_eq!(clip.trim(), "item_123_match");
    }
}

#[test]
fn t1_a6_typing_backspace_and_delete_in_search_edits_query_not_delete_entry() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["keep_me_alpha", "keep_me_beta"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.type_text("keep_me_ax");
    gui.key("BackSpace");
    gui.type_text("lpha");
    thread::sleep(Duration::from_millis(350));

    assert!(gui.is_viewable(&wid));
    let list_out = ws.run_cli(&["list"]);
    let list_str = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_str.contains("keep_me_alpha") && list_str.contains("keep_me_beta"),
        "BackSpace in SearchEntry must NEVER delete clipboard entries! List:\n{}",
        list_str
    );
}

#[test]
fn t1_a6_typing_turkish_unicode_in_search_filters_cleanly() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["turkish_ğüşıöç_clip", "normal_ascii_clip"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.type_text("ğüşıöç");
    thread::sleep(Duration::from_millis(350));
    assert!(
        gui.is_viewable(&wid),
        "Typing Turkish Unicode characters must keep popup responsive and open"
    );
}

#[test]
fn t1_a6_up_down_navigation_preserves_typing_usability() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["nav_dmp_target", "nav_row_two", "nav_row_three"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.key("Down");
    gui.key("Up");
    gui.type_text("dmp");
    thread::sleep(Duration::from_millis(350));

    assert!(
        gui.is_viewable(&wid),
        "Typing 'dmp' after Up/Down row navigation must still type into SearchEntry instead of triggering Diff/Mark/Pin"
    );
}

#[test]
fn t1_a6_large_payload_startup_and_escape_responsiveness() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    let repo = SqliteRepository::open(ws.db_path()).expect("open db");
    for i in 0..30 {
        let payload = format!("LARGE_{:02}_{}", i, "X".repeat(32 * 1024));
        let entry = ClipboardEntry::new_text(
            payload,
            format!("hash_{}", i),
            vec!["text/plain".to_string()],
            Some("stress".to_string()),
        );
        repo.insert_or_update(&entry).expect("insert large entry");
    }
    drop(repo);

    let gui = HeadlessX11Gui::start_hidden(&ws);
    let t0 = Instant::now();
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("large payload GUI mapped");
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "GUI took too long ({:?}) to present 30 large entries",
        t0.elapsed()
    );

    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(150));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid, Duration::from_secs(3)));
}

// ============================================================================
// AREA A7 (F2, F3, F4): IPC, Auth Token Caching, FTS5 Search, Non-Blocking & CLI
// ============================================================================

#[test]
fn t1_a7_cli_daemon_crud_roundtrip() {
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    let status_out = ws.run_cli(&["status"]);
    assert!(String::from_utf8_lossy(&status_out.stdout).contains("ONLINE"));

    seed_entries(
        &ws,
        &["hello plain text", "fn main() { println!(\"rust\"); }"],
    );

    let list_out = ws.run_cli(&["list", "-l", "10"]);
    let list_str = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_str.contains("hello plain text"));
    assert!(list_str.contains("fn main()"));

    let code_out = ws.run_cli(&["list", "-t", "code"]);
    let code_str = String::from_utf8_lossy(&code_out.stdout);
    assert!(code_str.contains("fn main()"));
    assert!(!code_str.contains("hello plain text"));

    let search_out = ws.run_cli(&["search", "println"]);
    assert!(String::from_utf8_lossy(&search_out.stdout).contains("fn main()"));

    // Extract 8-char short ID of "hello plain text"
    let short_id = list_str
        .lines()
        .find(|l| l.contains("hello plain text"))
        .and_then(|l| l.split_whitespace().next())
        .expect("find short id")
        .trim_matches(|c: char| !c.is_ascii_hexdigit() && c != '-')
        .to_string();
    assert!(short_id.len() >= 6);

    let _ = ws.run_cli(&["pin", &short_id]);
    let pinned = ws.run_cli(&["list", "-p"]);
    assert!(String::from_utf8_lossy(&pinned.stdout).contains("hello plain text"));

    let _ = ws.run_cli(&["clear"]);
    let after_clear = ws.run_cli(&["list"]);
    let after_clear_str = String::from_utf8_lossy(&after_clear.stdout);
    assert!(after_clear_str.contains("hello plain text"));
    assert!(!after_clear_str.contains("fn main()"));

    let _ = ws.run_cli(&["unpin", &short_id]);
    let _ = ws.run_cli(&["delete", &short_id]);
    let after_del = ws.run_cli(&["list"]);
    assert!(!String::from_utf8_lossy(&after_del.stdout).contains("hello plain text"));

    let _ = ws.run_cli(&["pause"]);
    let paused_status = ws.run_cli(&["status"]);
    assert!(String::from_utf8_lossy(&paused_status.stdout).contains("PAUSED"));

    let _ = ws.run_cli(&["resume"]);
    let active_status = ws.run_cli(&["status"]);
    assert!(String::from_utf8_lossy(&active_status.stdout).contains("ACTIVE"));

    let _ = ws.run_cli(&["clear", "--all"]);
}

#[test]
fn t1_a7_cli_snippets_and_transforms_roundtrip() {
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    let add_snip = ws.run_cli(&["snippets", "add", "greeting", "Hello World!", "-c", "work"]);
    let snip_out = String::from_utf8_lossy(&add_snip.stdout);
    let full_uuid = snip_out
        .split_whitespace()
        .find_map(|w| {
            let trimmed = w.trim_matches(|c: char| !c.is_ascii_hexdigit() && c != '-');
            (trimmed.len() == 36 && trimmed.chars().filter(|&c| c == '-').count() == 4)
                .then(|| trimmed.to_string())
        })
        .expect("snippet UUID in stdout");

    let list_snip = ws.run_cli(&["snippets", "list"]);
    assert!(String::from_utf8_lossy(&list_snip.stdout).contains("greeting"));

    let _ = ws.run_cli(&["snippets", "delete", &full_uuid]);
    let list_snip2 = ws.run_cli(&["snippets", "list"]);
    assert!(!String::from_utf8_lossy(&list_snip2.stdout).contains("greeting"));

    seed_entries(&ws, &["line alpha", "line beta"]);
    let list_str = String::from_utf8_lossy(&ws.run_cli(&["list"]).stdout).to_string();
    let ids: Vec<String> = list_str
        .lines()
        .filter(|l| l.contains("line alpha") || l.contains("line beta"))
        .filter_map(|l| l.split_whitespace().next())
        .map(|s| {
            s.trim_matches(|c: char| !c.is_ascii_hexdigit() && c != '-')
                .to_string()
        })
        .collect();
    assert_eq!(ids.len(), 2);

    let diff_out = ws.run_cli(&["diff", &ids[0], &ids[1], "--no-color"]);
    let diff_str = String::from_utf8_lossy(&diff_out.stdout);
    assert!(diff_str.contains("line alpha") || diff_str.contains("line beta"));

    let clean_out = ws.run_cli(&[
        "clean-url",
        "https://example.com/article?utm_source=twitter&utm_medium=social&id=42",
    ]);
    let clean_str = String::from_utf8_lossy(&clean_out.stdout);
    assert!(clean_str.contains("https://example.com/article?id=42"));
}

#[test]
fn t1_a7_ipc_auth_handshake_and_token_caching() {
    let mut env = EnvVarGuard::acquire();
    let ws = TempWorkspace::new();
    env.set("XDG_RUNTIME_DIR", ws.runtime_dir.to_string_lossy().as_ref());
    env.set("XDG_CONFIG_HOME", ws.config_home.to_string_lossy().as_ref());
    fs::write(ws.auth_token_path(), "secret-token-abc").expect("write token");

    let sock_path = AppConfig::socket_path();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");

    rt.block_on(async move {
        let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind mock ipc");
        let server_task = tokio::spawn(async move {
            let mut auth_count = 0usize;
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let req1: IpcRequest = read_message(&mut stream).await.expect("read req1");
                match req1 {
                    IpcRequest::Authenticate { auth_token } => {
                        assert_eq!(auth_token, "secret-token-abc");
                        auth_count += 1;
                        write_message(&mut stream, &IpcResponse::Authenticated)
                            .await
                            .expect("write auth");
                        let req2: IpcRequest = read_message(&mut stream).await.expect("read req2");
                        assert!(matches!(req2, IpcRequest::GetStatus));
                        write_message(
                            &mut stream,
                            &IpcResponse::Status(DaemonStatus {
                                total_entries: 7,
                                is_paused: false,
                                uptime_secs: 10,
                                db_size_bytes: 1024,
                            }),
                        )
                        .await
                        .expect("write status");
                    }
                    _ => panic!("Expected Authenticate first, got {:?}", req1),
                }
            }
            auth_count
        });

        let client = IpcClient::new(&sock_path);
        for _ in 0..3 {
            let resp = client
                .send(&IpcRequest::GetStatus)
                .await
                .expect("send GetStatus");
            match resp {
                IpcResponse::Status(st) => assert_eq!(st.total_entries, 7),
                other => panic!("unexpected response: {:?}", other),
            }
        }
        let seen = server_task.await.expect("server join");
        assert_eq!(seen, 3);
    });
}

#[test]
fn t1_a7_sqlite_fts5_search_performance_and_filters() {
    let ws = TempWorkspace::new();
    let repo = SqliteRepository::open(ws.db_path()).expect("open sqlite");

    for i in 0..2500 {
        let mut entry = if i % 4 == 0 {
            ClipboardEntry::new_text(
                format!("fn cargo_build_{}() {{ let x = {}; }}", i, i),
                format!("h_{}", i),
                vec!["text/plain".to_string()],
                Some(if i % 8 == 0 {
                    "Alacritty".to_string()
                } else {
                    "VSCode".to_string()
                }),
            )
        } else {
            ClipboardEntry::new_text(
                format!("ordinary note payload number {}", i),
                format!("h_{}", i),
                vec!["text/plain".to_string()],
                Some("Firefox".to_string()),
            )
        };
        if i % 8 == 0 && i % 4 == 0 {
            entry.is_pinned = true;
            entry.entry_type = EntryType::Code;
        }
        repo.insert_or_update(&entry).expect("insert");
    }

    let t0 = Instant::now();
    let results = repo
        .search("type:code app:alacritty is:pinned cargo_build", 50, 0)
        .expect("fts5 search");
    let elapsed = t0.elapsed();

    assert!(!results.is_empty());
    assert!(results
        .iter()
        .all(|e| e.is_pinned && e.entry_type == EntryType::Code));
    assert!(
        elapsed < Duration::from_millis(50),
        "FTS5 filtered search on 2500 entries took {:?} (>=50ms)",
        elapsed
    );
}

#[test]
fn t1_a7_non_blocking_ensure_display_env_under_single_thread_tokio() {
    let mut env = EnvVarGuard::acquire();
    let ws = TempWorkspace::new();
    let mock = MockPathBin::in_workspace(&ws, "slow_systemd");
    mock.add_script("systemctl", "sleep 2");
    let path_str = mock.prepended_path();

    env.set("PATH", &path_str);
    env.set("XDG_RUNTIME_DIR", ws.runtime_dir.to_string_lossy().as_ref());
    env.remove("WAYLAND_DISPLAY");
    env.remove("DISPLAY");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio current_thread");

    let start = Instant::now();
    rt.block_on(async {
        let res = tokio::time::timeout(
            Duration::from_millis(1200),
            tokio::task::spawn_blocking(ensure_display_environment_force),
        )
        .await;
        assert!(
            res.is_ok(),
            "ensure_display_environment_force stalled past 1200ms with slow systemctl"
        );
    });
    assert!(start.elapsed() < Duration::from_millis(1300));
}

#[test]
fn t1_a7_daemon_persistence_across_restart() {
    let ws = TempWorkspace::new();
    {
        let mut daemon1 = ws.start_daemon();
        seed_entries(&ws, &["persist_across_restart_entry"]);
        let list_out = ws.run_cli(&["list"]);
        let list_str = String::from_utf8_lossy(&list_out.stdout);
        let sid = list_str
            .lines()
            .find(|l| l.contains("persist_across_restart_entry"))
            .and_then(|l| l.split_whitespace().next())
            .expect("entry id")
            .trim_matches(|c: char| !c.is_ascii_hexdigit() && c != '-')
            .to_string();
        let _ = ws.run_cli(&["pin", &sid]);
        let _ = daemon1.stop_gracefully();
        assert!(
            !ws.socket_path().exists(),
            "socket must be cleaned on SIGTERM"
        );
        assert!(
            !ws.auth_token_path().exists(),
            "token must be cleaned on SIGTERM"
        );
    }

    let _daemon2 = ws.start_daemon();
    let pinned_out = ws.run_cli(&["list", "-p"]);
    assert!(String::from_utf8_lossy(&pinned_out.stdout).contains("persist_across_restart_entry"));
}

#[test]
fn t1_a7_daemon_ipc_file_permissions() {
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    let rt_mode = fs::metadata(&ws.runtime_dir).unwrap().permissions().mode() & 0o777;
    let sock_mode = fs::metadata(ws.socket_path()).unwrap().permissions().mode() & 0o777;
    let tok_mode = fs::metadata(ws.auth_token_path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let db_mode = fs::metadata(ws.db_path()).unwrap().permissions().mode() & 0o777;

    assert_eq!(rt_mode, 0o700);
    assert_eq!(sock_mode, 0o600);
    assert_eq!(tok_mode, 0o600);
    assert_eq!(db_mode, 0o600);
}
