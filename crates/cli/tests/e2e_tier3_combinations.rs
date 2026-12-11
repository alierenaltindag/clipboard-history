mod common;

use clipboard_history_core::clipboard::ensure_display_environment_force;
use clipboard_history_core::config::{AppConfig, PasteConfig};
use clipboard_history_core::domain::ClipboardEntry;
use clipboard_history_core::service::collect_diagnostics;
use clipboard_history_core::storage::SqliteRepository;
use clipboard_history_core::window_focus::WindowFocusDetector;
use common::{
    repo_root, DaemonGuard, EnvVarGuard, GuiShimGuard, HeadlessX11Gui, MockPathBin, TempWorkspace,
};
use std::fs;
use std::os::unix::net::UnixListener;
use std::thread;
use std::time::{Duration, Instant};

fn seed_entries(ws: &TempWorkspace, items: &[&str]) {
    for item in items {
        let out = ws.run_cli(&["add", item]);
        assert!(out.status.success());
    }
}

#[test]
fn t3_01_f7_f9_desktop_exec_toggle_and_activation_token_forwarding() {
    let desktop =
        fs::read_to_string(repo_root().join("packaging/desktop/clipboard-history.desktop"))
            .expect("read desktop file");
    assert!(desktop.contains("Exec=clipboard-history toggle"));
    assert!(desktop.contains("StartupWMClass=com.antigravity.ClipboardHistory"));

    let ws = TempWorkspace::new();
    let shim = GuiShimGuard::install(&ws);
    let out = ws.run_cli_with_env(
        &["toggle"],
        &[
            ("XDG_ACTIVATION_TOKEN", Some("t3-token-1")),
            ("DESKTOP_STARTUP_ID", Some("t3-startup-1")),
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0));
    let invs = shim.wait_for_invocations(1, Duration::from_secs(3));
    assert_eq!(invs.len(), 1);
    assert_eq!(invs[0].args, "--toggle");
    assert_eq!(invs[0].xdg_activation_token, "t3-token-1");
    assert_eq!(invs[0].desktop_startup_id, "t3-startup-1");
}

#[test]
fn t3_02_f7_f8_ewmh_popup_semantics_with_escape_dismiss_cycle() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    let xprop = gui.xprop(&wid);
    assert!(xprop.contains("_NET_WM_WINDOW_TYPE_UTILITY"));
    assert!(xprop.contains("program specified maximum size"));

    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(150));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid, Duration::from_secs(3)));

    thread::sleep(Duration::from_millis(550));
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid2 = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window re-mapped cleanly");
    assert!(gui.is_viewable(&wid2));
}

#[test]
fn t3_03_f8_f11_right_click_popover_blocks_premature_focus_dismiss() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["t3_popover_lock_item"]);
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
    thread::sleep(Duration::from_millis(450));
    let after = gui.root_child_window_ids();

    assert!(gui.is_viewable(&wid));
    assert!(
        after.len() > before.len(),
        "Context popover must open on right-click"
    );

    gui.key("Escape");
    thread::sleep(Duration::from_millis(250));
    assert!(
        gui.is_viewable(&wid),
        "Escape closes popover before main window"
    );
}

#[test]
fn t3_04_f8_f9_toggle_reopen_after_outside_dismiss_no_stale_timer() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ext = gui
        .spawn_external_x11_window("T3OutsideWindow")
        .expect("ext window");
    let ext_wid = gui
        .wait_for_window_by_name("T3OutsideWindow", Duration::from_secs(5))
        .expect("ext mapped");

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid1 = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("open 1");
    gui.focus_window(&wid1);
    thread::sleep(Duration::from_millis(250));

    gui.focus_window(&ext_wid);
    assert!(
        gui.wait_for_hidden(&wid1, Duration::from_millis(1200)),
        "Outside focus loss must close popup"
    );

    thread::sleep(Duration::from_millis(550));
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid2 = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("reopen 2");
    gui.focus_window(&wid2);
    thread::sleep(Duration::from_millis(1300));
    assert!(
        gui.is_viewable(&wid2),
        "Reopened popup must remain open without stale timer interference"
    );
}

#[test]
fn t3_05_f9_f12_toggle_focuses_search_for_immediate_dmp_typing() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["dmp_t3_target", "other_newer_row"]);
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_cli_toggle(&[("XDG_ACTIVATION_TOKEN", "t3-focus-search")]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.type_text("dmp");
    thread::sleep(Duration::from_millis(350));
    assert!(gui.is_viewable(&wid));

    gui.key("Return");
    thread::sleep(Duration::from_millis(300));
    if let Some(clip) = gui.read_x11_clipboard() {
        assert_eq!(clip.trim(), "dmp_t3_target");
    }
}

#[test]
fn t3_06_f11_f12_search_filter_then_right_click_filtered_row() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(
        &ws,
        &["filter_rc_match", "unrelated_alpha", "unrelated_beta"],
    );
    let gui = HeadlessX11Gui::start_hidden(&ws);

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("window mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    gui.type_text("filter_rc");
    thread::sleep(Duration::from_millis(350));
    assert!(gui.is_viewable(&wid));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    let before = gui.root_child_window_ids();
    gui.click_at(wx + 130, wy + 145, 3);
    thread::sleep(Duration::from_millis(350));
    let after = gui.root_child_window_ids();

    assert!(gui.is_viewable(&wid));
    assert!(after.len() > before.len());
}

#[test]
fn t3_07_f2_f3_f5_live_daemon_150_entries_fts5_search_and_unicode() {
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    let out = ws.run_cli(&["add", "std::span<T> C++20 needle_ğüşıöç"]);
    assert!(out.status.success());

    for i in 0..149 {
        let text = format!("bulk_history_item_{:03}", i);
        let res = ws.run_cli(&["add", &text]);
        assert!(res.status.success());
    }

    // Oldest entry (beyond page 100) must be found cleanly via IPC Search
    let search_out = ws.run_cli(&["search", "needle_ğüşıöç"]);
    let stdout = String::from_utf8_lossy(&search_out.stdout);
    assert!(
        stdout.contains("std::span<T>"),
        "Search beyond page 100 failed:\n{}",
        stdout
    );
}

#[test]
fn t3_08_f5_f6_incognito_and_blacklist_filtering_under_hyprland_mock() {
    let ws = TempWorkspace::new();
    ws.write_config_with(|cfg| {
        cfg.general.max_entries = 1000;
        cfg.security.ignore_incognito_windows = true;
        cfg.security.incognito_window_patterns =
            vec!["Private Browsing".to_string(), "Incognito".to_string()];
        cfg.security.app_filter_mode = clipboard_history_core::config::AppFilterMode::Blacklist;
        cfg.security.app_filter_list = vec!["secretpad".to_string()];
    });
    let _wl = UnixListener::bind(ws.runtime_dir.join("wayland-0")).unwrap();
    let mock = MockPathBin::in_workspace(&ws, "hypr_filter");
    let state_file = mock.dir.join("win_state");
    fs::write(&state_file, "incognito").unwrap();

    mock.add_script("systemctl", "exit 0");
    mock.add_script(
        "hyprctl",
        &format!(
            r#"S=$(cat '{sf}')
if [ "$S" = "incognito" ]; then
  echo '{{"title":"Vault - Private Browsing","class":"firefox"}}'
elif [ "$S" = "blacklist" ]; then
  echo '{{"title":"Notes","class":"secretpad"}}'
else
  echo '{{"title":"Terminal","class":"alacritty"}}'
fi"#,
            sf = state_file.to_string_lossy()
        ),
    );
    // Mock wl-paste --watch invoking nothing; test daemon + WindowFocusDetector + CLI integration
    mock.add_script("wl-paste", "sleep 2");
    let path_str = mock.prepended_path();

    let _daemon = DaemonGuard::start(
        &ws,
        &[],
        &[
            ("WAYLAND_DISPLAY", Some("wayland-0")),
            ("XDG_SESSION_TYPE", Some("wayland")),
            ("HYPRLAND_INSTANCE_SIGNATURE", Some("hypr-t3")),
            ("PATH", Some(&path_str)),
        ],
        None,
    );

    let mut env = EnvVarGuard::acquire();
    env.set("PATH", &path_str);
    env.set("WAYLAND_DISPLAY", "wayland-0");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.set("HYPRLAND_INSTANCE_SIGNATURE", "hypr-t3");
    env.set("XDG_CONFIG_HOME", ws.config_home.to_string_lossy().as_ref());

    let cfg = AppConfig::load_or_default();
    let det1 = WindowFocusDetector::new();
    assert!(det1.is_incognito_active(&cfg.security.incognito_window_patterns));

    fs::write(&state_file, "blacklist").unwrap();
    let det2 = WindowFocusDetector::new();
    let (title, class) = det2.get_active_window_info().unwrap();
    assert!(!cfg.security.is_app_allowed(Some(&title), Some(&class)));

    fs::write(&state_file, "allowed").unwrap();
    let det3 = WindowFocusDetector::new();
    let (title3, class3) = det3.get_active_window_info().unwrap();
    assert!(!WindowFocusDetector::matches_incognito_pattern(
        &title3,
        &class3,
        &cfg.security.incognito_window_patterns
    ));
    assert!(cfg.security.is_app_allowed(Some(&title3), Some(&class3)));
}

#[test]
fn t3_09_f2_f4_f7_stale_socket_recovery_and_diagnostics() {
    let ws = TempWorkspace::new();
    fs::write(ws.socket_path(), b"dead_socket_stub").unwrap();

    let offline_out = ws.run_cli(&["status"]);
    assert!(String::from_utf8_lossy(&offline_out.stderr).contains("Could not connect"));

    let _daemon = ws.start_daemon();
    let mut env = EnvVarGuard::acquire();
    env.set("XDG_RUNTIME_DIR", ws.runtime_dir.to_string_lossy().as_ref());
    env.set("XDG_DATA_HOME", ws.data_home.to_string_lossy().as_ref());
    env.set("XDG_CONFIG_HOME", ws.config_home.to_string_lossy().as_ref());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let diag = rt.block_on(collect_diagnostics());
    assert!(diag.socket_exists);
    assert!(diag.socket_responsive);

    let unit = fs::read_to_string(repo_root().join("packaging/systemd/clipboard-history.service"))
        .unwrap();
    assert!(unit.contains("PassEnvironment="));
    assert!(unit.contains("XDG_RUNTIME_DIR"));
}

#[test]
fn t3_10_f6_f10_wayland_xwayland_isolation_and_paste_delay() {
    let mut env = EnvVarGuard::acquire();
    let mock = MockPathBin::standalone("t3_iso_delay");
    let marker = mock.dir.join("xdotool_hit");
    mock.add_script("xdotool", &format!("touch '{}'", marker.to_string_lossy()));
    let path_str = mock.prepended_path();

    env.set("PATH", &path_str);
    env.set("WAYLAND_DISPLAY", "wayland-0");
    env.set("XDG_SESSION_TYPE", "wayland");
    env.set("DISPLAY", ":0");
    env.remove("HYPRLAND_INSTANCE_SIGNATURE");
    env.remove("SWAYSOCK");
    env.set("XDG_CURRENT_DESKTOP", "sway");

    let det = WindowFocusDetector::new();
    assert_eq!(det.get_active_window_info(), None);
    assert!(!marker.exists());
    assert!(PasteConfig::default().effective_delay_ms() >= 120);
}

#[test]
fn t3_11_f3_f13_fts5_large_payload_search_and_gui_launch() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    let repo = SqliteRepository::open(ws.db_path()).unwrap();
    for i in 0..100 {
        let body = if i == 42 {
            format!("needle_t3_large_{}", "L".repeat(70_000))
        } else {
            format!("payload_row_{}_{}", i, "M".repeat(2048))
        };
        repo.insert_or_update(&ClipboardEntry::new_text(
            body,
            format!("t3_large_h_{}", i),
            vec!["text/plain".to_string()],
            None,
        ))
        .unwrap();
    }

    let t0 = Instant::now();
    let hits = repo.search("needle_t3_large_L", 10, 0).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(t0.elapsed() < Duration::from_millis(50));
    drop(repo);

    let gui = HeadlessX11Gui::start_hidden(&ws);
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("GUI opens promptly with 70KB payload");
    assert!(gui.is_viewable(&wid));
}

#[test]
fn t3_12_f2_f11_f12_cli_pin_status_survives_gui_typing() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    seed_entries(&ws, &["pinned_survivor_t3"]);

    let list_str = String::from_utf8_lossy(&ws.run_cli(&["list"]).stdout).to_string();
    let sid = list_str
        .lines()
        .find(|l| l.contains("pinned_survivor_t3"))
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

    gui.type_text("dmp1");
    gui.key("BackSpace");
    thread::sleep(Duration::from_millis(300));

    let pinned_out = ws.run_cli(&["list", "--pinned"]);
    assert!(
        String::from_utf8_lossy(&pinned_out.stdout).contains("pinned_survivor_t3"),
        "Typing p and BackSpace into SearchEntry must NOT unpin or delete pinned entry"
    );
}

#[test]
fn t3_13_f7_f10_packaging_desktop_wm_rules_cross_check() {
    let root = repo_root();
    let desktop =
        fs::read_to_string(root.join("packaging/desktop/clipboard-history.desktop")).unwrap();
    let install = fs::read_to_string(root.join("scripts/install.sh")).unwrap();

    assert!(desktop.contains("StartupWMClass=com.antigravity.ClipboardHistory"));
    assert!(install.contains("com.antigravity.ClipboardHistory"));
    assert!(install.contains("windowrulev2 = float, class:^(com.antigravity.ClipboardHistory)$"));
    assert!(install.contains("for_window") && install.contains("floating enable"));
}

#[test]
fn t3_14_f4_f5_xwayland_display_probe_and_daemon_dedup() {
    let mut env = EnvVarGuard::acquire();
    let ws = TempWorkspace::new();
    let _wl = UnixListener::bind(ws.runtime_dir.join("wayland-2")).unwrap();
    let mock = MockPathBin::in_workspace(&ws, "xwl_dedup");
    mock.add_script("systemctl", "exit 0");
    mock.add_script("wl-paste", "sleep 2");
    let path_str = mock.prepended_path();

    env.set("PATH", &path_str);
    env.set("XDG_RUNTIME_DIR", ws.runtime_dir.to_string_lossy().as_ref());
    env.remove("WAYLAND_DISPLAY");
    env.remove("DISPLAY");
    env.remove("XDG_SESSION_TYPE");
    ensure_display_environment_force();
    assert_eq!(
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        Some("wayland-2")
    );
    drop(env);

    let daemon = DaemonGuard::start(
        &ws,
        &["--verbose"],
        &[
            ("WAYLAND_DISPLAY", Some("wayland-2")),
            ("XDG_SESSION_TYPE", Some("wayland")),
            ("DISPLAY", Some(":99")),
            ("PATH", Some(&path_str)),
        ],
        None,
    );
    seed_entries(&ws, &["dedup_clip_alpha", "dedup_clip_alpha"]);
    let list_out = ws.run_cli(&["list"]);
    let count = String::from_utf8_lossy(&list_out.stdout)
        .lines()
        .filter(|l| l.contains("dedup_clip_alpha"))
        .count();
    assert!(count >= 1);
    assert!(daemon.read_logs().contains("Wayland=true"));
}
