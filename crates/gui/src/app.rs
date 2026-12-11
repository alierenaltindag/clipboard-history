#[cfg(feature = "gtk")]
use crate::focus_dismiss::{decide_toggle_action_for_window, ToggleAction};
#[cfg(feature = "gtk")]
use crate::window::ClipboardWindow;
#[cfg(feature = "gtk")]
use clipboard_history_core::config::AppConfig;
#[cfg(feature = "gtk")]
use gtk4::prelude::*;
#[cfg(feature = "gtk")]
use std::cell::{Cell, RefCell};
#[cfg(feature = "gtk")]
use std::rc::Rc;
#[cfg(feature = "gtk")]
use tracing::info;

#[cfg(feature = "gtk")]
pub struct ClipboardApp {
    app: libadwaita::Application,
}

#[cfg(feature = "gtk")]
impl ClipboardApp {
    pub fn new() -> Self {
        let app = libadwaita::Application::builder()
            .application_id("com.antigravity.ClipboardHistory")
            .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
            .build();

        let window_cell: Rc<RefCell<Option<ClipboardWindow>>> = Rc::new(RefCell::new(None));

        let win_startup = Rc::clone(&window_cell);
        app.connect_startup(move |app| {
            info!("GUI Application startup");
            // Hold application in memory indefinitely so hiding the window does not terminate the app
            Box::leak(Box::new(app.hold()));
            let config = AppConfig::load_or_default();
            let win = ClipboardWindow::new(app, config);
            *win_startup.borrow_mut() = Some(win);

            // Periodically check for incoming pairing requests and display actionable prompt modal
            let active_dialogs: Rc<RefCell<std::collections::HashSet<String>>> =
                Rc::new(RefCell::new(std::collections::HashSet::new()));
            let active_dialog_windows: Rc<
                RefCell<std::collections::HashMap<String, gtk4::Window>>,
            > = Rc::new(RefCell::new(std::collections::HashMap::new()));
            let win_ref_dialog = Rc::clone(&win_startup);
            let pairing_poll_in_flight = Rc::new(Cell::new(false));

            glib::timeout_add_local(std::time::Duration::from_millis(3000), move || {
                if pairing_poll_in_flight.get() {
                    return glib::ControlFlow::Continue;
                }

                pairing_poll_in_flight.set(true);
                let in_flight = Rc::clone(&pairing_poll_in_flight);
                let active_set = Rc::clone(&active_dialogs);
                let active_wins = Rc::clone(&active_dialog_windows);
                let win_r = Rc::clone(&win_ref_dialog);
                glib::MainContext::default().spawn_local(async move {
                    use clipboard_history_core::ipc::{IpcClient, IpcRequest, IpcResponse};
                    if let Ok(client) = IpcClient::connect().await {
                        if let Ok(IpcResponse::PendingPairings(requests)) =
                            client.send(&IpcRequest::GetPendingPairingRequests).await
                        {
                            let current_ids: std::collections::HashSet<String> =
                                requests.iter().map(|r| r.request_id.clone()).collect();

                            // Close any open pairing dialogs whose requests are no longer pending
                            active_wins.borrow_mut().retain(|id, win| {
                                if !current_ids.contains(id) {
                                    win.close();
                                    false
                                } else {
                                    true
                                }
                            });
                            active_set
                                .borrow_mut()
                                .retain(|id| current_ids.contains(id));

                            for req in requests {
                                if req.desktop_notification_active {
                                    continue;
                                }
                                if !active_set.borrow().contains(&req.request_id) {
                                    active_set.borrow_mut().insert(req.request_id.clone());
                                    let req_id = req.request_id.clone();
                                    let active_rm = Rc::clone(&active_set);
                                    let win_guard = win_r.borrow();
                                    let parent = win_guard.as_ref().map(|w| &w.window);
                                    let dlg = crate::pairing_dialog::PairingDialog::show(
                                        parent, req, active_rm,
                                    );
                                    drop(win_guard);
                                    active_wins.borrow_mut().insert(req_id, dlg);
                                }
                            }
                        }
                    }
                    in_flight.set(false);
                });
                glib::ControlFlow::Continue
            });
        });

        let last_toggle = Rc::new(RefCell::new(
            std::time::Instant::now() - std::time::Duration::from_secs(10),
        ));
        let toggle_reopen_seq = Rc::new(Cell::new(0u64));

        let win_activate = Rc::clone(&window_cell);
        let toggle_act = Rc::clone(&last_toggle);
        let seq_act = Rc::clone(&toggle_reopen_seq);
        app.connect_activate(move |_| {
            let now = std::time::Instant::now();
            if now.duration_since(*toggle_act.borrow()) < std::time::Duration::from_millis(450) {
                return;
            }
            *toggle_act.borrow_mut() = now;

            Self::handle_toggle_window(&win_activate, None, &seq_act);
        });

        let win_cmd = Rc::clone(&window_cell);
        let toggle_cmd = Rc::clone(&last_toggle);
        let seq_cmd = Rc::clone(&toggle_reopen_seq);
        app.connect_command_line(move |_, cmd_line| {
            let args = cmd_line.arguments();
            let has_toggle = args.iter().any(|a| a == "--toggle" || a == "-t");
            let has_settings = args.iter().any(|a| a == "--settings" || a == "-s");
            let has_hidden = args
                .iter()
                .any(|a| a == "--hidden" || a == "--background" || a == "-b");

            if has_hidden {
                // Silently initialize in background without presenting window
                return 0;
            }

            let activation_token = Self::extract_activation_token(cmd_line);

            if has_settings {
                let win_settings = Rc::clone(&win_cmd);
                glib::MainContext::default().spawn_local(async move {
                    let cfg = Self::fetch_config_or_default().await;
                    let win_guard = win_settings.borrow();
                    if let Some(win) = win_guard.as_ref() {
                        win.set_config(cfg.clone());
                    }
                    let parent = win_guard.as_ref().map(|w| &w.window);
                    crate::settings_dialog::SettingsDialog::show(parent, cfg);
                });
            } else if has_toggle {
                let now = std::time::Instant::now();
                if now.duration_since(*toggle_cmd.borrow()) < std::time::Duration::from_millis(450)
                {
                    return 0;
                }
                *toggle_cmd.borrow_mut() = now;

                Self::handle_toggle_window(&win_cmd, activation_token, &seq_cmd);
            } else {
                let now = std::time::Instant::now();
                if now.duration_since(*toggle_cmd.borrow()) < std::time::Duration::from_millis(450)
                {
                    return 0;
                }
                *toggle_cmd.borrow_mut() = now;

                let is_backgrounded = win_cmd.borrow().as_ref().is_some_and(|w| {
                    w.window.is_visible()
                        && !w.window.is_active()
                        && w.has_been_active_since_present()
                        && !w.was_recently_deactivated(std::time::Duration::from_millis(350))
                });
                if is_backgrounded {
                    Self::handle_toggle_window(&win_cmd, activation_token, &seq_cmd);
                } else if let Some(win) = win_cmd.borrow().as_ref() {
                    win.present_near_cursor_with_token(activation_token.as_deref());
                }
            }
            0
        });

        Self { app }
    }

    fn extract_activation_token(cmd_line: &gio::ApplicationCommandLine) -> Option<String> {
        let from_env = cmd_line
            .getenv("XDG_ACTIVATION_TOKEN")
            .or_else(|| cmd_line.getenv("DESKTOP_STARTUP_ID"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if from_env.is_some() {
            return from_env;
        }

        cmd_line
            .platform_data()
            .and_then(|data| {
                let dict = glib::VariantDict::new(Some(&data));
                dict.lookup::<String>("desktop-startup-id").ok().flatten()
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn handle_toggle_window(
        win_cell: &Rc<RefCell<Option<ClipboardWindow>>>,
        activation_token: Option<String>,
        reopen_seq: &Rc<Cell<u64>>,
    ) {
        let next_seq = reopen_seq.get().wrapping_add(1);
        reopen_seq.set(next_seq);

        let action = {
            let guard = win_cell.borrow();
            let Some(win) = guard.as_ref() else {
                return;
            };
            decide_toggle_action_for_window(
                win.window.is_visible(),
                win.window.is_active(),
                win.has_been_active_since_present(),
                win.was_recently_deactivated(std::time::Duration::from_millis(350)),
            )
        };

        match action {
            ToggleAction::Hide => {
                if let Some(win) = win_cell.borrow().as_ref() {
                    win.hide_popup();
                }
            }
            ToggleAction::UnmapAndPresent => {
                let is_wayland = win_cell
                    .borrow()
                    .as_ref()
                    .is_some_and(|w| ClipboardWindow::is_wayland_backend(Some(&w.window)));
                if is_wayland {
                    if let Some(win) = win_cell.borrow().as_ref() {
                        win.hide_popup();
                    }
                    let win_reopen = Rc::clone(win_cell);
                    let seq_cell = Rc::clone(reopen_seq);
                    glib::idle_add_local_once(move || {
                        if seq_cell.get() != next_seq {
                            return;
                        }
                        if let Some(win) = win_reopen.borrow().as_ref() {
                            win.present_near_cursor_with_token(activation_token.as_deref());
                        }
                    });
                } else if let Some(win) = win_cell.borrow().as_ref() {
                    win.present_near_cursor_with_token(activation_token.as_deref());
                }
            }
            ToggleAction::Present => {
                if let Some(win) = win_cell.borrow().as_ref() {
                    if let Some(tok) = activation_token.as_deref() {
                        win.present_near_cursor_with_token(Some(tok));
                    } else {
                        win.present_near_cursor();
                    }
                }
            }
        }
    }

    async fn fetch_config_or_default() -> AppConfig {
        use clipboard_history_core::ipc::{IpcClient, IpcRequest, IpcResponse};
        let Ok(client) = IpcClient::connect().await else {
            return AppConfig::load_or_default();
        };
        match client.send(&IpcRequest::GetConfig).await {
            Ok(IpcResponse::Config(cfg)) => *cfg,
            _ => AppConfig::load_or_default(),
        }
    }

    pub fn run(&self) -> i32 {
        self.app
            .run_with_args(&std::env::args().collect::<Vec<_>>())
            .into()
    }
}

/// Gracefully restarts the GUI process by releasing D-Bus ownership and spawning the updated binary.
pub fn restart_gui_application(open_settings: bool) {
    let gui_bin = clipboard_history_core::service::find_gui_binary()
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("clipboard-history-gui"));

    let bin_str = gui_bin.to_string_lossy().to_string();
    let flag = if open_settings {
        "--settings"
    } else {
        "--toggle"
    };
    info!("Restarting GUI application: {} {}", bin_str, flag);

    #[cfg(unix)]
    {
        use std::process::Command;
        let mut cmd = Command::new("sh");
        // Increased sleep to 0.6s to allow D-Bus bus name release and avoid GApplication name acquisition races
        cmd.args(["-c", &format!("sleep 0.6; exec '{}' {}", bin_str, flag)])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());

        use std::os::unix::process::CommandExt;
        cmd.process_group(0);

        let _ = cmd.spawn();
    }

    std::process::exit(0);
}
