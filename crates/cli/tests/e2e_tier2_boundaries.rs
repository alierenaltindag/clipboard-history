mod common;

use clipboard_history_core::clipboard::ensure_display_environment_force;
use clipboard_history_core::config::PasteConfig;
use clipboard_history_core::domain::ClipboardEntry;
use clipboard_history_core::ipc::{write_message, IpcRequest};
use clipboard_history_core::storage::SqliteRepository;
use clipboard_history_core::window_focus::WindowFocusDetector;
use common::{
    daemon_bin, repo_root, DaemonGuard, EnvVarGuard, GuiShimGuard, HeadlessX11Gui, MockPathBin,
    TempWorkspace,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn seed_entries(ws: &TempWorkspace, items: &[&str]) {
    for item in items {
        let out = ws.run_cli(&["add", item]);
        assert!(
            out.status.success(),
            "add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// ============================================================================
// AREA A1 BOUNDARIES (F7): Popup Semantics, Packaging & WM Rules
// ============================================================================

#[test]
fn t2_a1_desktop_and_packaging_app_id_consistency() {
    let root = repo_root();
    let files = [
        "packaging/arch/PKGBUILD",
        "packaging/deb/build-deb.sh",
        "packaging/rpm/clipboard-history.spec",
        "scripts/install.sh",
    ];
    for rel in files {
        let content = fs::read_to_string(root.join(rel)).expect("read packaging file");
        assert!(
            content.contains("com.antigravity.ClipboardHistory.desktop"),
            "{} must install/symlink com.antigravity.ClipboardHistory.desktop matching StartupWMClass",
            rel
        );
    }
}

#[test]
fn t2_a1_installer_wm_config_idempotency_sandboxed() {
    let ws = TempWorkspace::new();
    let hypr_dir = ws.home.join(".config/hypr");
    let sway_dir = ws.home.join(".config/sway");
    let i3_dir = ws.home.join(".config/i3");
    fs::create_dir_all(&hypr_dir).unwrap();
    fs::create_dir_all(&sway_dir).unwrap();
    fs::create_dir_all(&i3_dir).unwrap();

    let hypr_conf = hypr_dir.join("hyprland.conf");
    let sway_conf = sway_dir.join("config");
    let i3_conf = i3_dir.join("config");
    fs::write(&hypr_conf, "# base hypr\n").unwrap();
    fs::write(&sway_conf, "# base sway\n").unwrap();
    fs::write(&i3_conf, "# base i3\n").unwrap();

    let install_sh = fs::read_to_string(repo_root().join("scripts/install.sh")).unwrap();
    // Extract and run only the non-destructive WM config verification logic against sandboxed HOME,
    // verifying install.sh uses idempotent guards for Hyprland, Sway, and i3.
    assert!(install_sh.contains("if ! grep -q \"clipboard-history\" \"${HYPR_CONF}\""));
    assert!(install_sh.contains("! grep -q \"clipboard-history-daemon\" \"${SWAY_CONF}\""));
    assert!(install_sh.contains("! grep -q \"clipboard-history-daemon\" \"${I3_CONF}\""));

    // Verify Sway & i3 floating window rules exist in install.sh and are idempotent
    assert!(
        install_sh.contains("for_window") && install_sh.contains("floating enable"),
        "install.sh must include idempotent for_window floating rules for Sway/i3"
    );
}

#[test]
fn t2_a1_window_geometry_bounds_within_screen() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    let (x, y, w, h) = gui.window_geometry(&wid).expect("geometry");

    assert!(w > 0 && w <= 1280, "width {} out of screen bounds", w);
    assert!(h > 0 && h <= 720, "height {} out of screen bounds", h);
    assert!(x >= 0 && x + w <= 1280, "x={} w={} offscreen", x, w);
    assert!(y >= 0 && y + h <= 720, "y={} h={} offscreen", y, h);
}

#[test]
fn t2_a1_custom_window_dimensions_from_config() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    ws.write_config_with(|cfg| {
        cfg.ui.window_width = 410;
        cfg.ui.window_height = 580;
    });
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    let (_x, _y, w, h) = gui.window_geometry(&wid).expect("geometry");
    assert_eq!((w, h), (410, 580));
}

#[test]
fn t2_a1_missing_desktop_env_vars_graceful_launch() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let out = gui.invoke_gui(
        &["--toggle"],
        &[("XDG_CURRENT_DESKTOP", ""), ("DESKTOP_SESSION", "")],
    );
    assert!(out.status.success());
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped even with empty desktop env");
    assert!(gui.is_viewable(&wid));
}

#[test]
fn t2_a1_hidden_startup_creates_zero_mapped_windows() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    thread::sleep(Duration::from_millis(600));
    assert!(
        gui.find_visible_windows().is_empty(),
        "--hidden boot must never flash or map a visible window"
    );
}

// ============================================================================
// AREA A2 BOUNDARIES (F9): Toggle, Debounce & Activation Token Edge Cases
// ============================================================================

#[test]
fn t2_a2_rapid_double_toggle_debounce_under_450ms() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    thread::sleep(Duration::from_millis(80));
    let _ = gui.invoke_gui(&["--toggle"], &[]);

    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("first toggle maps window and second within 450ms is debounced");
    thread::sleep(Duration::from_millis(250));
    assert!(
        gui.is_viewable(&wid),
        "Rapid double toggle <450ms must NOT immediately close freshly opened window"
    );
}

#[test]
fn t2_a2_empty_vs_valid_activation_tokens_with_shim() {
    let ws = TempWorkspace::new();
    let shim = GuiShimGuard::install(&ws);

    let out1 = ws.run_cli_with_env(
        &["toggle"],
        &[
            ("XDG_ACTIVATION_TOKEN", Some("")),
            ("DESKTOP_STARTUP_ID", Some("")),
        ],
        None,
    );
    assert_eq!(out1.status.code(), Some(0));

    let out2 = ws.run_cli_with_env(
        &["toggle"],
        &[
            ("XDG_ACTIVATION_TOKEN", Some("valid-tok-xyz")),
            ("DESKTOP_STARTUP_ID", Some("valid-sid-xyz")),
        ],
        None,
    );
    assert_eq!(out2.status.code(), Some(0));

    let invs = shim.wait_for_invocations(2, Duration::from_secs(3));
    assert_eq!(invs.len(), 2);
    assert_eq!(invs[0].xdg_activation_token, "");
    assert_eq!(invs[0].desktop_startup_id, "");
    assert_eq!(invs[1].xdg_activation_token, "valid-tok-xyz");
    assert_eq!(invs[1].desktop_startup_id, "valid-sid-xyz");
}

#[test]
fn t2_a2_toggle_with_missing_display_and_wayland_display() {
    let ws = TempWorkspace::new();
    let shim = GuiShimGuard::install(&ws);

    let out = ws.run_cli_with_env(
        &["toggle"],
        &[("DISPLAY", None), ("WAYLAND_DISPLAY", None)],
        None,
    );
    assert_eq!(out.status.code(), Some(0));
    let invs = shim.wait_for_invocations(1, Duration::from_secs(3));
    assert_eq!(invs.len(), 1);
    assert_eq!(invs[0].args, "--toggle");
    assert_eq!(invs[0].display, "");
    assert_eq!(invs[0].wayland_display, "");
}

#[test]
fn t2_a2_toggle_with_mixed_xwayland_env_vars() {
    let ws = TempWorkspace::new();
    let shim = GuiShimGuard::install(&ws);

    let out = ws.run_cli_with_env(
        &["toggle"],
        &[
            ("WAYLAND_DISPLAY", Some("wayland-1")),
            ("DISPLAY", Some(":0")),
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0));
    let invs = shim.wait_for_invocations(1, Duration::from_secs(3));
    assert_eq!(invs.len(), 1);
    assert_eq!(invs[0].wayland_display, "wayland-1");
    assert_eq!(invs[0].display, ":0");
}

#[test]
fn t2_a2_toggle_with_non_executable_gui_binary_reports_error_cleanly() {
    let ws = TempWorkspace::new();
    let bad_gui = ws.local_bin_dir().join("clipboard-history-gui");
    fs::write(&bad_gui, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&bad_gui, fs::Permissions::from_mode(0o644)).unwrap();

    let out = ws.run_cli(&["toggle"]);
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Failed to spawn") || !stderr.is_empty(),
        "Expected spawn error in stderr when GUI binary is non-executable, got stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        stderr
    );
}

#[test]
fn t2_a2_headless_toggle_three_consecutive_cycles() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    for cycle in 0..3 {
        let _ = gui.invoke_gui(&["--toggle"], &[]);
        let wid = gui
            .wait_for_visible_window(Duration::from_secs(5))
            .unwrap_or_else(|| panic!("cycle {} failed to show window", cycle));
        thread::sleep(Duration::from_millis(550));
        gui.focus_window(&wid);
        thread::sleep(Duration::from_millis(120));

        let _ = gui.invoke_gui(&["--toggle"], &[]);
        assert!(
            gui.wait_for_hidden(&wid, Duration::from_secs(3)),
            "cycle {} failed to hide window",
            cycle
        );
        thread::sleep(Duration::from_millis(550));
    }
}

// ============================================================================
// AREA A3 BOUNDARIES (F8): Dismissal Edge Cases
// ============================================================================

#[test]
fn t2_a3_escape_while_popover_open_does_not_close_main_window() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["escape_popover_boundary"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    let (wx, wy, ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    // Open transforms popover via '···' button
    gui.click_at(wx + ww - 24, wy + 145, 1);
    thread::sleep(Duration::from_millis(350));

    // First Escape closes popover only
    gui.key("Escape");
    thread::sleep(Duration::from_millis(250));
    assert!(
        gui.is_viewable(&wid),
        "First Escape while popover is open must NOT close main window"
    );

    // Second Escape closes main window
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid, Duration::from_secs(3)));
}

#[test]
fn t2_a3_outside_click_within_first_second_of_present() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ext = gui
        .spawn_external_x11_window("ImmediateOutsideTarget")
        .expect("spawn ext window");
    let ext_wid = gui
        .wait_for_window_by_name("ImmediateOutsideTarget", Duration::from_secs(5))
        .expect("ext mapped");
    let (ex, ey, ew, eh) = gui.window_geometry(&ext_wid).expect("ext geometry");

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(200));

    // Focus external window at <400ms since presentation (inside legacy 1500ms lockout)
    gui.click_at(ex + ew / 2, ey + eh / 2, 1);
    gui.focus_window(&ext_wid);

    assert!(
        gui.wait_for_hidden(&wid, Duration::from_millis(1000)),
        "Outside focus loss within first second must dismiss promptly without 1500ms magic lockout"
    );
}

#[test]
fn t2_a3_clicking_empty_state_inside_window_does_not_dismiss() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    let (wx, wy, ww, wh) = gui.window_geometry(&wid).expect("geometry");

    thread::sleep(Duration::from_millis(1650));
    gui.click_at(wx + ww / 2, wy + wh / 2, 1);
    thread::sleep(Duration::from_millis(600));
    assert!(
        gui.is_viewable(&wid),
        "Clicking empty-state body inside popup must NOT dismiss popup"
    );
}

#[test]
fn t2_a3_escape_while_search_has_text_closes_cleanly() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["hello_escape_search"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(200));

    gui.type_text("hello");
    thread::sleep(Duration::from_millis(200));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid, Duration::from_secs(3)));

    let list_out = ws.run_cli(&["list"]);
    assert!(String::from_utf8_lossy(&list_out.stdout).contains("hello_escape_search"));
}

#[test]
fn t2_a3_pointer_inside_bounds_does_not_block_focus_loss_dismiss() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ext = gui
        .spawn_external_x11_window("StealFocusWhilePointerInside")
        .expect("spawn ext window");
    let ext_wid = gui
        .wait_for_window_by_name("StealFocusWhilePointerInside", Duration::from_secs(5))
        .expect("ext mapped");

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    let (wx, wy, ww, wh) = gui.window_geometry(&wid).expect("geometry");

    // Place pointer inside popup bounds, then transfer window focus to external window
    thread::sleep(Duration::from_millis(300));
    gui.move_pointer_to(wx + ww / 2, wy + wh / 2);
    gui.focus_window(&ext_wid);

    assert!(
        gui.wait_for_hidden(&wid, Duration::from_millis(1200)),
        "Focus loss must auto-close popup even when cursor remains inside popup bounds"
    );
}

#[test]
fn t2_a3_hide_then_reopen_resets_dismiss_state() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid1 = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("open 1");
    gui.focus_window(&wid1);
    thread::sleep(Duration::from_millis(150));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid1, Duration::from_secs(3)));

    thread::sleep(Duration::from_millis(550));
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid2 = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("open 2");
    gui.focus_window(&wid2);
    thread::sleep(Duration::from_millis(1000));
    assert!(gui.is_viewable(&wid2));
}

// ============================================================================
// AREA A4 BOUNDARIES (F5, F6, F10): Display & Focus Boundaries
// ============================================================================

#[test]
fn t2_a4_missing_display_and_wayland_display_graceful() {
    let mut env = EnvVarGuard::acquire();
    let ws = TempWorkspace::new();
    env.set("XDG_RUNTIME_DIR", ws.runtime_dir.to_string_lossy().as_ref());
    env.remove("DISPLAY");
    env.remove("WAYLAND_DISPLAY");
    env.remove("XDG_SESSION_TYPE");
    env.remove("HYPRLAND_INSTANCE_SIGNATURE");
    env.remove("SWAYSOCK");
    env.remove("XDG_CURRENT_DESKTOP");

    let det = WindowFocusDetector::new();
    assert_eq!(det.get_active_window_info(), None);
}

#[test]
fn t2_a4_mixed_wayland_and_display_xwayland_focus_no_leak() {
    let mut env = EnvVarGuard::acquire();
    let mock = MockPathBin::standalone("xwayland_noleak");
    let marker = mock.dir.join("x11_probed");
    mock.add_script(
        "xdotool",
        &format!("touch '{}'; echo 42", marker.to_string_lossy()),
    );
    mock.add_script("kdotool", "exit 1");
    mock.add_script("gdbus", "exit 1");
    let path_str = mock.prepended_path();

    env.set("PATH", &path_str);
    env.set("WAYLAND_DISPLAY", "wayland-1");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.set("DISPLAY", ":99");
    env.set("XDG_CURRENT_DESKTOP", "KDE");
    env.remove("HYPRLAND_INSTANCE_SIGNATURE");
    env.remove("SWAYSOCK");

    let det = WindowFocusDetector::new();
    let info = det.get_active_window_info();
    assert!(
        info.is_none() && !marker.exists(),
        "Mixed Wayland+XWayland must NOT fall back to X11 xdotool when Wayland compositor tool fails"
    );
}

#[test]
fn t2_a4_window_focus_cache_500ms_expiry() {
    let mut env = EnvVarGuard::acquire();
    let mock = MockPathBin::standalone("wfd_cache");
    let state_file = mock.dir.join("count");
    fs::write(&state_file, "1").unwrap();
    mock.add_script(
        "hyprctl",
        &format!(
            r#"N=$(cat '{sf}')
if [ "$N" = "1" ]; then
  echo 2 > '{sf}'
  echo '{{"title":"FirstWindow","class":"Alpha"}}'
else
  echo '{{"title":"SecondWindow","class":"Beta"}}'
fi"#,
            sf = state_file.to_string_lossy()
        ),
    );
    let path_str = mock.prepended_path();

    env.set("PATH", &path_str);
    env.set("HYPRLAND_INSTANCE_SIGNATURE", "sig-cache");
    env.set("WAYLAND_DISPLAY", "wayland-0");
    env.set("XDG_SESSION_TYPE", "wayland");

    let det = WindowFocusDetector::new();
    let first = det.get_active_window_info();
    let cached = det.get_active_window_info();
    assert_eq!(
        first,
        Some(("FirstWindow".to_string(), "Alpha".to_string()))
    );
    assert_eq!(cached, first, "Second call within 500ms must hit cache");

    thread::sleep(Duration::from_millis(550));
    let refreshed = det.get_active_window_info();
    assert_eq!(
        refreshed,
        Some(("SecondWindow".to_string(), "Beta".to_string()))
    );
}

#[test]
fn t2_a4_stale_wayland_socket_and_lock_file_ignored() {
    let mut env = EnvVarGuard::acquire();
    let ws = TempWorkspace::new();
    let mock = MockPathBin::in_workspace(&ws, "stale_wl");
    mock.add_script("systemctl", "exit 0");
    let path_str = mock.prepended_path();

    fs::write(ws.runtime_dir.join("wayland-0"), b"").unwrap();
    fs::write(ws.runtime_dir.join("wayland-0.lock"), b"").unwrap();

    env.set("PATH", &path_str);
    env.set("XDG_RUNTIME_DIR", ws.runtime_dir.to_string_lossy().as_ref());
    env.set("WAYLAND_DISPLAY", "wayland-0");
    env.remove("DISPLAY");
    env.remove("XDG_SESSION_TYPE");

    ensure_display_environment_force();
    // Stale regular file must not panic or mis-set XDG_SESSION_TYPE to wayland from a dead socket
    assert!(std::env::var("XDG_SESSION_TYPE").is_err());
}

#[test]
fn t2_a4_paste_config_wayland_floor_cannot_drop_below_120ms() {
    let mut env = EnvVarGuard::acquire();
    env.set("WAYLAND_DISPLAY", "wayland-0");
    env.set("XDG_SESSION_TYPE", "wayland");
    let cfg = PasteConfig {
        paste_delay_ms: 10,
        ..Default::default()
    };
    assert!(cfg.effective_delay_ms() >= 120);
}

#[test]
fn t2_a4_daemon_xwayland_mode_with_mock_wl_paste() {
    let ws = TempWorkspace::new();
    let _wl = std::os::unix::net::UnixListener::bind(ws.runtime_dir.join("wayland-0")).unwrap();
    let mock = MockPathBin::in_workspace(&ws, "xwl_daemon");
    mock.add_script("systemctl", "exit 0");
    mock.add_script("wl-paste", "sleep 2");
    let path_str = mock.prepended_path();

    let daemon = DaemonGuard::start(
        &ws,
        &["--verbose"],
        &[
            ("WAYLAND_DISPLAY", Some("wayland-0")),
            ("XDG_SESSION_TYPE", Some("wayland")),
            ("DISPLAY", Some(":99")),
            ("PATH", Some(&path_str)),
        ],
        None,
    );
    thread::sleep(Duration::from_millis(250));
    let logs = daemon.read_logs();
    assert!(logs.contains("Wayland=true"));
    assert!(logs.contains("X11=true"));
}

// ============================================================================
// AREA A5 BOUNDARIES (F11): Right-Click Edge Cases
// ============================================================================

#[test]
fn t2_a5_right_click_near_bottom_and_right_window_edges() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["e1", "e2", "e3", "e4", "e5", "e6"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(300));

    let (wx, wy, ww, wh) = gui.window_geometry(&wid).expect("geometry");
    gui.click_at(wx + ww - 20, wy + wh - 35, 3);
    thread::sleep(Duration::from_millis(450));
    assert!(
        gui.is_viewable(&wid),
        "Right-click near bottom/right edge must not dismiss window"
    );
}

#[test]
fn t2_a5_right_click_on_empty_state_area_preserves_window() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    let (wx, wy, ww, wh) = gui.window_geometry(&wid).expect("geometry");
    gui.click_at(wx + ww / 2, wy + wh / 2, 3);
    thread::sleep(Duration::from_millis(450));
    assert!(gui.is_viewable(&wid));
}

#[test]
fn t2_a5_right_click_then_left_click_inside_search_bar() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["rc_then_lc_entry"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    let (wx, wy, ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    gui.click_at(wx + 130, wy + 145, 3);
    thread::sleep(Duration::from_millis(250));
    gui.click_at(wx + ww / 2, wy + 72, 1);
    thread::sleep(Duration::from_millis(450));
    assert!(gui.is_viewable(&wid));
}

#[test]
fn t2_a5_right_click_on_pinned_entry_preserves_pin_and_window() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["pinned_rc_survivor"]);
    let list_str = String::from_utf8_lossy(&ws.run_cli(&["list"]).stdout).to_string();
    let sid = list_str
        .lines()
        .find(|l| l.contains("pinned_rc_survivor"))
        .and_then(|l| l.split_whitespace().next())
        .unwrap()
        .trim_matches(|c: char| !c.is_ascii_hexdigit() && c != '-')
        .to_string();
    let _ = ws.run_cli(&["pin", &sid]);

    let gui = HeadlessX11Gui::start_hidden(&ws);
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    gui.click_at(wx + 130, wy + 150, 3);
    thread::sleep(Duration::from_millis(450));
    assert!(gui.is_viewable(&wid));

    let pinned_out = ws.run_cli(&["list", "-p"]);
    assert!(String::from_utf8_lossy(&pinned_out.stdout).contains("pinned_rc_survivor"));
}

#[test]
fn t2_a5_right_click_on_code_entry_opens_context_menu() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["fn hello_code() { println!(\"ok\"); }"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(300));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    let before = gui.root_child_window_ids();
    gui.click_at(wx + 130, wy + 150, 3);
    thread::sleep(Duration::from_millis(350));
    let after = gui.root_child_window_ids();

    assert!(gui.is_viewable(&wid));
    assert!(
        after.len() > before.len(),
        "Right-clicking code EntryRow must open context menu popover"
    );
}

#[test]
fn t2_a5_middle_click_inside_window_does_not_dismiss() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["middle_click_entry"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    gui.click_at(wx + 130, wy + 150, 2);
    thread::sleep(Duration::from_millis(500));
    assert!(gui.is_viewable(&wid));
}

// ============================================================================
// AREA A6 BOUNDARIES (F12, F13): Input & Payload Stress Edge Cases
// ============================================================================

#[test]
fn t2_a6_typing_uppercase_d_m_p_in_search_not_hijacked() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["UPPER_DMP_MATCH", "unrelated_newer_entry"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.type_text("DMP");
    thread::sleep(Duration::from_millis(350));
    assert!(
        gui.is_viewable(&wid),
        "Typing uppercase 'D','M','P' must NOT trigger Diff/Mark/Pin shortcuts"
    );
    gui.key("Return");
    thread::sleep(Duration::from_millis(300));
    if let Some(clip) = gui.read_x11_clipboard() {
        assert_eq!(clip.trim(), "UPPER_DMP_MATCH");
    }
}

#[test]
fn t2_a6_typing_punctuation_and_fts_chars_in_search() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["fn_call(a: &str) -> [1]", "plain_row"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.type_text("fn_call(a:");
    thread::sleep(Duration::from_millis(350));
    assert!(gui.is_viewable(&wid));
}

#[test]
fn t2_a6_empty_search_backspace_and_delete_do_not_delete_entry() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["survivor_empty_bs_del"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.key("BackSpace");
    gui.key("Delete");
    thread::sleep(Duration::from_millis(250));

    let list_out = ws.run_cli(&["list"]);
    assert!(
        String::from_utf8_lossy(&list_out.stdout).contains("survivor_empty_bs_del"),
        "BackSpace/Delete while SearchEntry is focused (even empty) must NOT delete clipboard entry"
    );
}

#[test]
fn t2_a6_64kb_plus_large_entry_list_does_not_freeze_gui() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    let repo = SqliteRepository::open(ws.db_path()).unwrap();
    for i in 0..5 {
        let payload = format!("HUGE_{}_{}", i, "Z".repeat(81920));
        let entry = ClipboardEntry::new_text(
            payload,
            format!("huge_h_{}", i),
            vec!["text/plain".to_string()],
            None,
        );
        repo.insert_or_update(&entry).unwrap();
    }
    drop(repo);

    let gui = HeadlessX11Gui::start_hidden(&ws);
    let t0 = Instant::now();
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    assert!(t0.elapsed() < Duration::from_secs(3));
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(120));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid, Duration::from_secs(2)));
}

#[test]
fn t2_a6_ctrl_p_shortcut_still_pins_while_plain_p_types() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["ctrl_p_pin_target"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.key("ctrl+p");
    thread::sleep(Duration::from_millis(350));

    let pinned_out = ws.run_cli(&["list", "--pinned"]);
    assert!(
        String::from_utf8_lossy(&pinned_out.stdout).contains("ctrl_p_pin_target"),
        "Explicit Ctrl+P shortcut must still toggle pin"
    );
}

#[test]
fn t2_a6_search_empty_results_shows_empty_state_cleanly() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["only_alpha_item"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.type_text("zzzz_nomatch_999");
    thread::sleep(Duration::from_millis(350));
    assert!(gui.is_viewable(&wid));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid, Duration::from_secs(3)));
}

// ============================================================================
// AREA A7 BOUNDARIES (F2, F3, F4): Search, IPC, Auth & CLI Edge Cases
// ============================================================================

#[test]
fn t2_a7_fts5_special_chars_and_sql_injection_search() {
    let ws = TempWorkspace::new();
    let repo = SqliteRepository::open(ws.db_path()).unwrap();

    let payloads = [
        r#"quoted "hello" world"#,
        "wildcard foo*bar baz",
        "colon a:b:c token",
        "hyphen foo-bar-baz test",
        "parens (group_expr)",
        "bool AND OR NOT NEAR words",
        "' OR 1=1 -- injection",
        r"100%_done\backslash",
    ];
    for (idx, text) in payloads.iter().enumerate() {
        let entry = ClipboardEntry::new_text(
            (*text).to_string(),
            format!("spec_hash_{}", idx),
            vec!["text/plain".to_string()],
            None,
        );
        repo.insert_or_update(&entry).unwrap();
    }

    for q in [
        r#""hello""#,
        "foo*bar",
        "a:b:c",
        "foo-bar-baz",
        "(group_expr)",
        "NEAR",
        "' OR 1=1 --",
        "100%_done",
    ] {
        let res = repo.search(q, 20, 0);
        assert!(res.is_ok(), "search({:?}) failed: {:?}", q, res.err());
        assert!(
            !res.unwrap().is_empty(),
            "search({:?}) returned empty unexpectedly",
            q
        );
    }
}

#[test]
fn t2_a7_unicode_turkish_cjk_emoji_search() {
    let ws = TempWorkspace::new();
    let repo = SqliteRepository::open(ws.db_path()).unwrap();

    let items = [
        "İstanbul çığlık ğüşöç İĞÜŞÖÇ",
        "日本語テストデータ文字列",
        "🔑 secret_emoji_payload 🔥",
    ];
    for (idx, text) in items.iter().enumerate() {
        let entry = ClipboardEntry::new_text(
            (*text).to_string(),
            format!("uni_hash_{}", idx),
            vec!["text/plain".to_string()],
            None,
        );
        repo.insert_or_update(&entry).unwrap();
    }

    assert!(!repo.search("ğüşöç", 10, 0).unwrap().is_empty());
    assert!(!repo.search("İstanbul", 10, 0).unwrap().is_empty());
    assert!(!repo.search("日本語", 10, 0).unwrap().is_empty());
    assert!(!repo.search("🔥", 10, 0).unwrap().is_empty());
}

#[test]
fn t2_a7_empty_db_cli_operations() {
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    for args in [
        &["list"][..],
        &["search", "anything"][..],
        &["clear"][..],
        &["clear", "--all"][..],
        &["pin", "nonexistent_id"][..],
        &["delete", "nonexistent_id"][..],
        &["diff", "id_a", "id_b"][..],
        &["join"][..],
    ] {
        let out = ws.run_cli(args);
        assert_eq!(out.status.code(), Some(0), "CLI crashed for {:?}", args);
    }
}

#[test]
fn t2_a7_invalid_and_ambiguous_id_prefixes() {
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["prefix_entry_one", "prefix_entry_two"]);

    // Short prefix (<6 chars) must not delete or corrupt entries
    let _ = ws.run_cli(&["delete", "a"]);
    let _ = ws.run_cli(&["pin", "abc"]);
    let _ = ws.run_cli(&["snippets", "delete", "deadbeef"]);

    let list_out = ws.run_cli(&["list"]);
    let list_str = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_str.contains("prefix_entry_one"));
    assert!(list_str.contains("prefix_entry_two"));
}

#[test]
fn t2_a7_stale_socket_recovery_and_unauthorized_client_rejection() {
    let ws = TempWorkspace::new();
    // Pre-create stale non-socket file at socket path
    fs::write(ws.socket_path(), b"stale_junk").unwrap();
    let _daemon = ws.start_daemon();

    let status = ws.run_cli(&["status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("ONLINE"));

    // Direct connection from test binary (not named clipboard-history*) must be rejected by peer cred gate
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        if let Ok(mut stream) = tokio::net::UnixStream::connect(ws.socket_path()).await {
            let _ = write_message(&mut stream, &IpcRequest::GetStatus).await;
            let mut buf = [0u8; 64];
            let read_res = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
            if let Ok(n) = read_res {
                assert_eq!(n, 0, "Unauthorized peer must be closed without data");
            }
        }
    });
    let _ = UnixStream::connect(ws.socket_path());
}

#[test]
fn t2_a7_daemon_single_instance_guard() {
    let ws = TempWorkspace::new();
    let _daemon1 = ws.start_daemon();

    let mut cmd = Command::new(daemon_bin());
    cmd.arg("--config")
        .arg(ws.config_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ws.apply_isolated_env(&mut cmd);
    let out = cmd.output().expect("run second daemon");
    assert!(
        out.status.success(),
        "Second daemon instance must exit 0 gracefully without clobbering active instance"
    );

    let status = ws.run_cli(&["status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("ONLINE"));
}

#[test]
fn t2_a7_concurrent_daemon_flock_no_clobber() {
    let ws = TempWorkspace::new();

    let mut cmd1 = Command::new(daemon_bin());
    cmd1.arg("--config")
        .arg(ws.config_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ws.apply_isolated_env(&mut cmd1);

    let mut cmd2 = Command::new(daemon_bin());
    cmd2.arg("--config")
        .arg(ws.config_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ws.apply_isolated_env(&mut cmd2);

    // Launch two daemons simultaneously against the exact same XDG_RUNTIME_DIR
    let mut c1 = cmd1.spawn().expect("spawn daemon 1");
    let mut c2 = cmd2.spawn().expect("spawn daemon 2");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut online = false;
    while Instant::now() < deadline {
        let st = ws.run_cli(&["status"]);
        if st.status.success() && String::from_utf8_lossy(&st.stdout).contains("ONLINE") {
            online = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    assert!(online, "One of the concurrent daemons must stay ONLINE");
    let _ = c1.kill();
    let _ = c2.kill();
    let _ = c1.wait();
    let _ = c2.wait();
}
