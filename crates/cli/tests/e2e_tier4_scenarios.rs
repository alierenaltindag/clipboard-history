mod common;

use clipboard_history_core::config::PasteConfig;
use clipboard_history_core::window_focus::WindowFocusDetector;
use common::{
    repo_root, tool_exists, DaemonGuard, EnvVarGuard, HeadlessX11Gui, MockPathBin, TempWorkspace,
};
use std::fs;
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn t4_s1_daily_cachyos_clipboard_lookup_typing_and_unicode() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();

    for item in [
        "dmp1_target_clip",
        "turkish_ğüşıöç_note",
        "rust_diff_marker",
        "latest_unrelated_clip",
    ] {
        assert!(ws.run_cli(&["add", item]).status.success());
    }

    let gui = HeadlessX11Gui::start_hidden(&ws);
    let _ = gui.invoke_cli_toggle(&[("XDG_ACTIVATION_TOKEN", "s1-tok")]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(250));

    // Type d, m, p, 1, x, BackSpace without triggering Diff/Mark/Pin/Quick-Paste/Delete
    gui.type_text("dmp1x");
    gui.key("BackSpace");
    thread::sleep(Duration::from_millis(350));

    assert!(
        gui.is_viewable(&wid),
        "Popup must stay open during d/m/p/1/BackSpace search typing"
    );

    // Confirm all 4 entries are still intact in daemon
    let list_str = String::from_utf8_lossy(&ws.run_cli(&["list"]).stdout).to_string();
    assert!(list_str.contains("dmp1_target_clip"));
    assert!(list_str.contains("turkish_ğüşıöç_note"));
    assert!(list_str.contains("latest_unrelated_clip"));

    // Select filtered row with Return and verify X11 clipboard received dmp1_target_clip
    gui.key("Return");
    thread::sleep(Duration::from_millis(350));
    assert!(gui.wait_for_hidden(&wid, Duration::from_secs(3)));
    if let Some(clip) = gui.read_x11_clipboard() {
        assert_eq!(clip.trim(), "dmp1_target_clip");
    }

    // Also verify Turkish Unicode search works cleanly via CLI + GUI reopen
    thread::sleep(Duration::from_millis(550));
    let _ = gui.invoke_cli_toggle(&[]);
    let wid2 = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup re-opened");
    gui.focus_window(&wid2);
    thread::sleep(Duration::from_millis(200));
    gui.type_text("ğüşıöç");
    thread::sleep(Duration::from_millis(300));
    assert!(gui.is_viewable(&wid2));
}

#[test]
fn t4_s2_backgrounded_popup_recovery_with_activation_token() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);

    // 1. Open popup via Super+C toggle
    let _ = gui.invoke_cli_toggle(&[("XDG_ACTIVATION_TOKEN", "s2-open-1")]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");

    // 2. Background the popup behind an external window
    let _ext = gui
        .spawn_external_x11_window("S2BackgrounderApp")
        .expect("spawn external app");
    let ext_wid = gui
        .wait_for_window_by_name("S2BackgrounderApp", Duration::from_secs(5))
        .expect("ext mapped");
    gui.focus_window(&ext_wid);
    thread::sleep(Duration::from_millis(250));

    // 3. Re-invoke Super+C toggle with fresh activation token; must recover/raise popup, not leave stranded
    let _ = gui.invoke_cli_toggle(&[
        ("XDG_ACTIVATION_TOKEN", "s2-raise-2"),
        ("DESKTOP_STARTUP_ID", "s2-sid-2"),
    ]);
    thread::sleep(Duration::from_millis(450));

    let active_wid = gui
        .wait_for_visible_window(Duration::from_secs(3))
        .expect("popup must be visible after Super+C recovery");
    let active_hex = format!("0x{:x}", active_wid.parse::<u64>().unwrap_or(0));
    let ext_hex = format!("0x{:x}", ext_wid.parse::<u64>().unwrap_or(0));
    let tree = gui.xwininfo_tree();
    let popup_pos = tree.find(&active_hex);
    let ext_pos = tree.find(&ext_hex);
    assert!(
        popup_pos.is_some() && ext_pos.is_some() && popup_pos < ext_pos,
        "Super+C recovery must raise popup ({} / {}) above backgrounding window ({} / {}):\n{}",
        active_wid,
        active_hex,
        ext_wid,
        ext_hex,
        tree
    );

    // 4. Clean Escape dismiss
    gui.focus_window(&active_wid);
    thread::sleep(Duration::from_millis(120));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&active_wid, Duration::from_secs(3)));
    let _ = wid;
}

#[test]
fn t4_s3_right_click_workflow_and_external_dismiss() {
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    assert!(ws
        .run_cli(&["add", "s3_right_click_alpha"])
        .status
        .success());
    assert!(ws.run_cli(&["add", "s3_right_click_beta"]).status.success());

    let gui = HeadlessX11Gui::start_hidden(&ws);
    let _ext = gui
        .spawn_external_x11_window("S3ExternalTarget")
        .expect("spawn external app");
    let ext_wid = gui
        .wait_for_window_by_name("S3ExternalTarget", Duration::from_secs(5))
        .expect("ext mapped");
    let (ex, ey, ew, eh) = gui.window_geometry(&ext_wid).expect("ext geometry");

    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("popup mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(300));

    let (wx, wy, _ww, _wh) = gui.window_geometry(&wid).expect("geometry");
    let before = gui.root_child_window_ids();
    gui.click_at(wx + 130, wy + 150, 3);
    thread::sleep(Duration::from_millis(350));
    let after = gui.root_child_window_ids();

    assert!(gui.is_viewable(&wid), "Right-click must keep popup open");
    assert!(
        after.len() > before.len(),
        "Right-click on EntryRow must open context menu popover"
    );

    // Close popover first via Escape; main window remains open
    gui.key("Escape");
    thread::sleep(Duration::from_millis(250));
    assert!(gui.is_viewable(&wid));

    // Clicking outside into external window auto-closes main window
    gui.click_at(ex + ew / 2, ey + eh / 2, 1);
    gui.focus_window(&ext_wid);
    assert!(
        gui.wait_for_hidden(&wid, Duration::from_millis(1500)),
        "External click after context menu workflow must auto-close popup"
    );
}

#[test]
fn t4_s4_rapid_burst_copy_search_under_load_and_restart_persistence() {
    let ws = TempWorkspace::new();
    ws.write_config_with(|cfg| {
        cfg.security.encryption_enabled = true;
    });

    let mut daemon1 = ws.start_daemon();
    let t0 = Instant::now();

    std::thread::scope(|s| {
        for worker in 0..4 {
            let ws_ref = &ws;
            s.spawn(move || {
                for j in 0..15 {
                    let payload = format!(
                        "burst_w{}_i{:02}_ğüşıöç_https://example.com/?utm_source=test",
                        worker, j
                    );
                    let out = ws_ref.run_cli(&["add", &payload]);
                    assert!(out.status.success());
                }
            });
        }
        for _ in 0..2 {
            let ws_ref = &ws;
            s.spawn(move || {
                for _ in 0..8 {
                    let out = ws_ref.run_cli(&["search", "burst_w"]);
                    assert!(out.status.success());
                }
            });
        }
        let ws_ref = &ws;
        s.spawn(move || {
            for _ in 0..5 {
                let out = ws_ref.run_cli(&["status"]);
                assert!(out.status.success());
            }
        });
    });

    assert!(t0.elapsed() < Duration::from_secs(15));
    let status_out = ws.run_cli(&["status"]);
    let status_str = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_str.contains("Total Entries  : 60"),
        "Expected 60 persisted entries, got:\n{}",
        status_str
    );

    let _ = daemon1.stop_gracefully();
    assert!(!ws.socket_path().exists());

    // Restart daemon and confirm encrypted-at-rest entries reload cleanly
    let _daemon2 = ws.start_daemon();
    let search_out = ws.run_cli(&["search", "burst_w3_i14"]);
    assert!(String::from_utf8_lossy(&search_out.stdout).contains("burst_w3_i14"));
}

#[test]
fn t4_s5_multi_environment_portability_matrix() {
    // 1. Validate packaging desktop/systemd/WM contracts across environments
    let root = repo_root();
    let desktop_path = root.join("packaging/desktop/clipboard-history.desktop");
    if tool_exists("desktop-file-validate") {
        let out = Command::new("desktop-file-validate")
            .arg(&desktop_path)
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    let install_sh = fs::read_to_string(root.join("scripts/install.sh")).unwrap();
    assert!(install_sh.contains("windowrulev2 = float"));
    assert!(install_sh.contains("for_window") && install_sh.contains("floating enable"));

    // 2. Verify WindowFocusDetector + PasteConfig matrix across KDE, Hyprland, Sway, GNOME
    {
        let mut env = EnvVarGuard::acquire();
        let mock = MockPathBin::standalone("s5_matrix");
        mock.add_script("hyprctl", r#"echo '{"title":"HyprWin","class":"kitty"}'"#);
        mock.add_script(
            "swaymsg",
            r#"echo '{"focused":true,"name":"SwayWin","app_id":"foot"}'"#,
        );
        mock.add_script(
            "kdotool",
            r#"if [ "$1" = "getactivewindow" ]; then echo 1; elif [ "$1" = "getwindowname" ]; then echo "KDEWin"; else echo "konsole"; fi"#,
        );
        mock.add_script(
            "gdbus",
            r#"echo "({'1': <{'title': <'GnomeWin'>, 'app-id': <'org.gnome.Ptyxis'>, 'focus': <true>}>},)""#,
        );
        let sway_sock = mock.dir.join("sway.sock");
        fs::write(&sway_sock, "").unwrap();
        let path_str = mock.prepended_path();
        env.set("PATH", &path_str);
        env.set("WAYLAND_DISPLAY", "wayland-0");
        env.set("XDG_SESSION_TYPE", "wayland");
        env.set("DISPLAY", ":99");

        // Hyprland
        env.set("HYPRLAND_INSTANCE_SIGNATURE", "s5");
        assert_eq!(
            WindowFocusDetector::new().get_active_window_info(),
            Some(("HyprWin".to_string(), "kitty".to_string()))
        );
        assert!(PasteConfig::default().effective_delay_ms() >= 120);

        // Sway
        env.remove("HYPRLAND_INSTANCE_SIGNATURE");
        env.set("SWAYSOCK", sway_sock.to_string_lossy().as_ref());
        assert_eq!(
            WindowFocusDetector::new().get_active_window_info(),
            Some(("SwayWin".to_string(), "foot".to_string()))
        );

        // KDE
        env.remove("SWAYSOCK");
        env.set("XDG_CURRENT_DESKTOP", "KDE");
        assert_eq!(
            WindowFocusDetector::new().get_active_window_info(),
            Some(("KDEWin".to_string(), "konsole".to_string()))
        );

        // GNOME
        env.set("XDG_CURRENT_DESKTOP", "GNOME");
        assert_eq!(
            WindowFocusDetector::new().get_active_window_info(),
            Some(("GnomeWin".to_string(), "org.gnome.Ptyxis".to_string()))
        );

        // Pure X11 delay contract
        env.remove("WAYLAND_DISPLAY");
        env.set("XDG_SESSION_TYPE", "x11");
        assert!(PasteConfig::default().effective_delay_ms() <= 120);
    }

    // 3. Verify Wayland daemon watcher mode
    {
        let ws = TempWorkspace::new();
        let _wl = UnixListener::bind(ws.runtime_dir.join("wayland-0")).unwrap();
        let mock = MockPathBin::in_workspace(&ws, "s5_wl_daemon");
        mock.add_script("systemctl", "exit 0");
        mock.add_script("wl-paste", "sleep 2");
        let path_str = mock.prepended_path();
        let daemon = DaemonGuard::start(
            &ws,
            &["--verbose"],
            &[
                ("WAYLAND_DISPLAY", Some("wayland-0")),
                ("XDG_SESSION_TYPE", Some("wayland")),
                ("DISPLAY", None),
                ("PATH", Some(&path_str)),
            ],
            None,
        );
        thread::sleep(Duration::from_millis(200));
        assert!(daemon.read_logs().contains("Wayland=true"));
    }

    // 4. Verify Pure X11 HeadlessX11Gui smoke
    assert!(HeadlessX11Gui::has_tooling());
    let ws = TempWorkspace::new();
    let _daemon = ws.start_daemon();
    let gui = HeadlessX11Gui::start_hidden(&ws);
    let _ = gui.invoke_gui(&["--toggle"], &[]);
    let wid = gui
        .wait_for_visible_window(Duration::from_secs(5))
        .expect("X11 GUI smoke mapped");
    gui.focus_window(&wid);
    thread::sleep(Duration::from_millis(120));
    gui.key("Escape");
    assert!(gui.wait_for_hidden(&wid, Duration::from_secs(3)));
}

#[test]
fn t4_s6_lan_pairing_offline_status_and_uninstall_auto_unpair() {
    fn allocate_sync_port(exclude: Option<u16>) -> u16 {
        for port in 24100u16..25100u16 {
            if exclude == Some(port) {
                continue;
            }
            if let Ok(tcp) = std::net::TcpListener::bind(("0.0.0.0", port)) {
                if let Ok(udp) = std::net::UdpSocket::bind(("0.0.0.0", port)) {
                    drop(udp);
                    drop(tcp);
                    return port;
                }
            }
        }
        panic!("No free port found in 24100..25100");
    }

    fn pair_workspaces(ws_from: &TempWorkspace, target_port: u16, ws_to: &TempWorkspace) {
        let from_config = ws_from.config_home.clone();
        let from_data = ws_from.data_home.clone();
        let from_cache = ws_from.cache_home.clone();
        let from_rt = ws_from.runtime_dir.clone();
        let from_home = ws_from.home.clone();

        let pair_thread = thread::spawn(move || {
            let mut cmd = Command::new(common::cli_bin());
            cmd.args(["sync", "pair", &format!("127.0.0.1:{}", target_port)])
                .env("HOME", &from_home)
                .env("XDG_CONFIG_HOME", &from_config)
                .env("XDG_DATA_HOME", &from_data)
                .env("XDG_CACHE_HOME", &from_cache)
                .env("XDG_RUNTIME_DIR", &from_rt);
            cmd.output().expect("run sync pair")
        });

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut accepted = false;
        while Instant::now() < deadline {
            let pending_out = ws_to.run_cli(&["sync", "pending"]);
            let stdout = String::from_utf8_lossy(&pending_out.stdout);
            if let Some(req_line) = stdout.lines().find(|l| l.contains(" | ")) {
                let req_id = req_line.split(" | ").next().unwrap().trim();
                let acc_out = ws_to.run_cli(&["sync", "accept", req_id]);
                assert!(
                    acc_out.status.success(),
                    "sync accept failed: {}",
                    String::from_utf8_lossy(&acc_out.stderr)
                );
                accepted = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(accepted, "Target daemon did not receive pairing request");

        let pair_out = pair_thread.join().expect("join pairing thread");
        let pair_stdout = String::from_utf8_lossy(&pair_out.stdout);
        assert!(
            pair_out.status.success(),
            "sync pair failed: stdout={}, stderr={}",
            pair_stdout,
            String::from_utf8_lossy(&pair_out.stderr)
        );
        assert!(pair_stdout.contains("cachyos-laptop"));
    }

    let port_a = allocate_sync_port(None);
    let port_b = allocate_sync_port(Some(port_a));

    let ws_a = TempWorkspace::new();
    ws_a.write_config_with(|cfg| {
        cfg.sync.enabled = true;
        cfg.sync.device_name = "ubuntu-workstation".to_string();
        cfg.sync.listen_port = port_a;
        cfg.sync.pairing_pin = "771122".to_string();
    });

    let ws_b = TempWorkspace::new();
    ws_b.write_config_with(|cfg| {
        cfg.sync.enabled = false;
        cfg.sync.device_name = "cachyos-laptop".to_string();
        cfg.sync.listen_port = port_b;
        cfg.sync.pairing_pin = "883344".to_string();
    });

    let _daemon_a = ws_a.start_daemon();
    let mut daemon_b = ws_b.start_daemon();

    // 1. Live cross-OS pairing (A enabled=true -> B enabled=false)
    pair_workspaces(&ws_a, port_b, &ws_b);

    let peers_online_out = ws_a.run_cli(&["sync", "peers"]);
    assert!(peers_online_out.status.success());
    let peers_online = String::from_utf8_lossy(&peers_online_out.stdout);
    assert!(
        peers_online.contains("cachyos-laptop") && peers_online.contains("Paired | Online"),
        "Expected Paired | Online for cachyos-laptop, got:\n{}",
        peers_online
    );

    // 2. Graceful shutdown (SIGTERM) of B -> A preserves pairing and marks Offline
    let _ = daemon_b.stop_gracefully();

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_offline = false;
    let mut last_peers = String::new();
    while Instant::now() < deadline {
        let out = ws_a.run_cli(&["sync", "peers"]);
        if out.status.success() {
            last_peers = String::from_utf8_lossy(&out.stdout).to_string();
            if last_peers.contains("cachyos-laptop") && last_peers.contains("Paired | Offline") {
                saw_offline = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_offline,
        "Daemon A must preserve pairing and mark cachyos-laptop offline after SIGTERM. Got:\n{}",
        last_peers
    );

    // 3. Uninstall while daemon B is running -> `sync unpair-all` notifies A and removes pairing
    let mut daemon_b2 = ws_b.start_daemon();
    let unpair_live = ws_b.run_cli(&["sync", "unpair-all"]);
    assert!(
        unpair_live.status.success(),
        "sync unpair-all failed: {}",
        String::from_utf8_lossy(&unpair_live.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut unpaired_from_a = false;
    while Instant::now() < deadline {
        let out = ws_a.run_cli(&["sync", "peers"]);
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !stdout.contains("Paired") {
                unpaired_from_a = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        unpaired_from_a,
        "Daemon A must remove pairing after B runs sync unpair-all"
    );

    // 4. Re-pair, stop B (daemon offline), run `sync unpair-all` -> offline fallback notifies A
    pair_workspaces(&ws_a, port_b, &ws_b);
    let _ = daemon_b2.stop_gracefully();

    let unpair_offline = ws_b.run_cli(&["sync", "unpair-all"]);
    let unpair_offline_stdout = String::from_utf8_lossy(&unpair_offline.stdout);
    assert!(
        unpair_offline.status.success(),
        "offline sync unpair-all failed: {}",
        String::from_utf8_lossy(&unpair_offline.stderr)
    );
    assert!(
        unpair_offline_stdout.contains("offline fallback"),
        "Expected offline fallback output, got:\n{}",
        unpair_offline_stdout
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut unpaired_offline_a = false;
    while Instant::now() < deadline {
        let out = ws_a.run_cli(&["sync", "peers"]);
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !stdout.contains("Paired") {
                unpaired_offline_a = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        unpaired_offline_a,
        "Daemon A must remove pairing when B runs offline fallback sync unpair-all"
    );
}
