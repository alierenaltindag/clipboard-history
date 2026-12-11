#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Global lock for any test that mutates in-process environment variables.
pub static ENV_LOCK: Mutex<()> = Mutex::new(());

static WORKSPACE_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/cli should live two levels below workspace root")
        .to_path_buf()
}

pub fn cli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_clipboard-history"))
}

pub fn daemon_bin() -> PathBuf {
    if let Ok(override_path) = std::env::var("E2E_DAEMON_BIN") {
        let p = PathBuf::from(override_path);
        if p.exists() {
            return p;
        }
    }
    let sibling = cli_bin()
        .parent()
        .expect("cli binary has parent dir")
        .join("clipboard-history-daemon");
    if sibling.exists() {
        return sibling;
    }
    let target_debug = repo_root().join("target/debug/clipboard-history-daemon");
    if target_debug.exists() {
        return target_debug;
    }
    panic!(
        "clipboard-history-daemon binary not found (checked {} and {}). Run `cargo build --workspace --bins` first.",
        sibling.display(),
        target_debug.display()
    );
}

pub fn gui_bin() -> PathBuf {
    if let Ok(override_path) = std::env::var("E2E_GUI_BIN") {
        let p = PathBuf::from(override_path);
        if p.exists() {
            return p;
        }
    }
    let sibling = cli_bin()
        .parent()
        .expect("cli binary has parent dir")
        .join("clipboard-history-gui");
    if sibling.exists() {
        return sibling;
    }
    let target_debug = repo_root().join("target/debug/clipboard-history-gui");
    if target_debug.exists() {
        return target_debug;
    }
    panic!(
        "clipboard-history-gui binary not found (checked {} and {}). Run `cargo build --workspace --bins` first.",
        sibling.display(),
        target_debug.display()
    );
}

pub fn tool_exists(name: &str) -> bool {
    which::which(name).is_ok()
}

/// RAII environment variable guard for in-process tests (must be held alongside `ENV_LOCK`).
pub struct EnvVarGuard {
    _lock: MutexGuard<'static, ()>,
    saved: HashMap<String, Option<String>>,
}

impl EnvVarGuard {
    pub fn acquire() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            _lock: lock,
            saved: HashMap::new(),
        }
    }

    pub fn set(&mut self, key: &str, value: &str) {
        self.record(key);
        std::env::set_var(key, value);
    }

    pub fn remove(&mut self, key: &str) {
        self.record(key);
        std::env::remove_var(key);
    }

    fn record(&mut self, key: &str) {
        if !self.saved.contains_key(key) {
            self.saved.insert(key.to_string(), std::env::var(key).ok());
        }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (key, prev) in &self.saved {
            match prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Isolated RAII temporary workspace under `/tmp/ch_e2e_<pid>_<seq>` (<108 byte Unix socket paths).
pub struct TempWorkspace {
    pub root: PathBuf,
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub data_home: PathBuf,
    pub cache_home: PathBuf,
    pub runtime_dir: PathBuf,
}

impl TempWorkspace {
    pub fn new() -> Self {
        let seq = WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/ch_e2e_{}_{}", std::process::id(), seq));
        let _ = fs::remove_dir_all(&root);

        let home = root.join("h");
        let local_bin = home.join(".local/bin");
        let config_home = root.join("cfg");
        let data_home = root.join("data");
        let cache_home = root.join("cache");
        let runtime_dir = root.join("rt");

        for dir in [
            &home,
            &local_bin,
            &config_home,
            &config_home.join("clipboard-history"),
            &data_home,
            &data_home.join("clipboard-history"),
            &cache_home,
            &runtime_dir,
        ] {
            fs::create_dir_all(dir).expect("create isolated workspace dir");
        }
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 runtime_dir");

        let ws = Self {
            root,
            home,
            config_home,
            data_home,
            cache_home,
            runtime_dir,
        };

        let sock_len = ws.socket_path().as_os_str().len();
        assert!(
            sock_len < 104,
            "Unix socket path too long ({} bytes): {}",
            sock_len,
            ws.socket_path().display()
        );

        ws.write_safe_default_config();
        ws
    }

    pub fn config_dir(&self) -> PathBuf {
        self.config_home.join("clipboard-history")
    }

    pub fn config_path(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }

    pub fn data_dir(&self) -> PathBuf {
        self.data_home.join("clipboard-history")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir().join("history.db")
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.data_dir().join("blobs")
    }

    pub fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join("clipboard-history.sock")
    }

    pub fn auth_token_path(&self) -> PathBuf {
        self.runtime_dir.join("clipboard-history.token")
    }

    pub fn local_bin_dir(&self) -> PathBuf {
        self.home.join(".local/bin")
    }

    pub fn write_safe_default_config(&self) {
        self.write_config_with(|_| {});
    }

    pub fn write_config_with<F>(&self, configure: F)
    where
        F: FnOnce(&mut clipboard_history_core::config::AppConfig),
    {
        let mut cfg = clipboard_history_core::config::AppConfig::default();
        cfg.general.max_entries = 5000;
        cfg.general.capture_primary_selection = false;
        cfg.ui.tray_icon_enabled = false;
        cfg.updates.auto_check = false;
        cfg.sync.enabled = false;
        cfg.sync.listen_port = 0;
        configure(&mut cfg);
        cfg.save(self.config_path())
            .expect("save isolated AppConfig");
    }

    pub fn write_config_toml(&self, toml_content: &str) {
        let path = self.config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create config parent");
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        fs::write(&path, toml_content).expect("write config.toml");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod config.toml");
    }

    pub fn apply_isolated_env(&self, cmd: &mut Command) {
        cmd.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("XDG_CACHE_HOME", &self.cache_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "")
            .env("WAYLAND_DISPLAY", "")
            .env("DISPLAY", "")
            .env("XDG_SESSION_TYPE", "")
            .env("GSK_RENDERER", "cairo")
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("GSETTINGS_BACKEND", "memory")
            .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
            .env_remove("SWAYSOCK")
            .env_remove("XDG_CURRENT_DESKTOP")
            .env_remove("DESKTOP_SESSION")
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID");
    }

    pub fn run_cli(&self, args: &[&str]) -> Output {
        self.run_cli_with_env(args, &[], None)
    }

    pub fn run_cli_with_env(
        &self,
        args: &[&str],
        extra_env: &[(&str, Option<&str>)],
        path_prefix: Option<&Path>,
    ) -> Output {
        let mut cmd = Command::new(cli_bin());
        cmd.args(args);
        self.apply_isolated_env(&mut cmd);
        if let Some(prefix) = path_prefix {
            let sys_path = std::env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{}:{}", prefix.display(), sys_path));
        }
        for (k, v) in extra_env {
            match v {
                Some(val) => {
                    cmd.env(k, val);
                }
                None => {
                    cmd.env_remove(k);
                }
            }
        }
        cmd.output().expect("execute clipboard-history CLI")
    }

    pub fn start_daemon(&self) -> DaemonGuard {
        DaemonGuard::start(self, &[], &[], None)
    }
}

impl Default for TempWorkspace {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Manages a live isolated `clipboard-history-daemon` process with RAII cleanup.
pub struct DaemonGuard {
    child: Child,
    pub log_path: PathBuf,
    pub socket_path: PathBuf,
    pub auth_token_path: PathBuf,
}

impl DaemonGuard {
    pub fn start(
        ws: &TempWorkspace,
        extra_args: &[&str],
        extra_env: &[(&str, Option<&str>)],
        path_prefix: Option<&Path>,
    ) -> Self {
        let log_path = ws.runtime_dir.join(format!(
            "daemon_{}.log",
            WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let log_file = fs::File::create(&log_path).expect("create daemon log");
        let log_err = log_file.try_clone().expect("clone daemon log handle");

        let mut cmd = Command::new(daemon_bin());
        cmd.arg("--config")
            .arg(ws.config_path())
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .process_group(0);

        ws.apply_isolated_env(&mut cmd);
        if let Some(prefix) = path_prefix {
            let sys_path = std::env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{}:{}", prefix.display(), sys_path));
        }
        for (k, v) in extra_env {
            match v {
                Some(val) => {
                    cmd.env(k, val);
                }
                None => {
                    cmd.env_remove(k);
                }
            }
        }

        let mut child = cmd.spawn().expect("spawn clipboard-history-daemon");
        let socket_path = ws.socket_path();
        let auth_token_path = ws.auth_token_path();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                let logs = fs::read_to_string(&log_path).unwrap_or_default();
                panic!(
                    "clipboard-history-daemon exited prematurely ({}):\n{}",
                    status, logs
                );
            }
            if socket_path.exists() && auth_token_path.exists() {
                let out = ws.run_cli(&["status"]);
                let stdout = String::from_utf8_lossy(&out.stdout);
                if stdout.contains("ONLINE") {
                    ready = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }

        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            let logs = fs::read_to_string(&log_path).unwrap_or_default();
            panic!(
                "Timed out waiting for isolated clipboard-history-daemon ONLINE.\nLogs:\n{}",
                logs
            );
        }

        Self {
            child,
            log_path,
            socket_path,
            auth_token_path,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn read_logs(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    pub fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    pub fn stop_gracefully(&mut self) -> std::process::ExitStatus {
        let pid = self.child.id();
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status;
            }
            thread::sleep(Duration::from_millis(40));
        }
        let _ = self.child.kill();
        self.child.wait().expect("wait daemon child")
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let pid = self.child.id();
            let _ = Command::new("kill")
                .args(["-TERM", &format!("-{}", pid)])
                .status();
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = self.child.try_wait() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = Command::new("kill")
                .args(["-KILL", &format!("-{}", pid)])
                .status();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[derive(Debug, Clone)]
pub struct ShimInvocation {
    pub raw_line: String,
    pub args: String,
    pub pid: String,
    pub pgid: String,
    pub fd0: String,
    pub fd1: String,
    pub fd2: String,
    pub xdg_activation_token: String,
    pub desktop_startup_id: String,
    pub display: String,
    pub wayland_display: String,
    pub xdg_runtime_dir: String,
}

/// Installs an executable POSIX shim at `$TEST_HOME/.local/bin/clipboard-history-gui`
/// (highest precedence in `service::find_gui_binary()`).
pub struct GuiShimGuard {
    pub shim_path: PathBuf,
    pub log_path: PathBuf,
}

impl GuiShimGuard {
    pub fn install(ws: &TempWorkspace) -> Self {
        let shim_path = ws.local_bin_dir().join("clipboard-history-gui");
        let log_path = ws.runtime_dir.join("gui_shim.log");
        let _ = fs::remove_file(&log_path);

        let script = format!(
            r#"#!/bin/sh
LOG="{log}"
PID="$$"
PGID="$(ps -o pgid= -p "$$" 2>/dev/null | tr -d ' ')"
FD0="$(readlink /proc/$$/fd/0 2>/dev/null || echo unknown)"
FD1="$(readlink /proc/$$/fd/1 2>/dev/null || echo unknown)"
FD2="$(readlink /proc/$$/fd/2 2>/dev/null || echo unknown)"
printf 'ARGS=%s|PID=%s|PGID=%s|FD0=%s|FD1=%s|FD2=%s|ACT=%s|START=%s|DISP=%s|WL=%s|RT=%s\n' \
  "$*" "$PID" "$PGID" "$FD0" "$FD1" "$FD2" \
  "${{XDG_ACTIVATION_TOKEN:-}}" "${{DESKTOP_STARTUP_ID:-}}" \
  "${{DISPLAY:-}}" "${{WAYLAND_DISPLAY:-}}" "${{XDG_RUNTIME_DIR:-}}" >> "$LOG"
"#,
            log = log_path.display()
        );
        fs::write(&shim_path, script).expect("write GUI shim");
        fs::set_permissions(&shim_path, fs::Permissions::from_mode(0o755))
            .expect("chmod 0755 GUI shim");

        Self {
            shim_path,
            log_path,
        }
    }

    pub fn wait_for_invocations(&self, min_count: usize, timeout: Duration) -> Vec<ShimInvocation> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let entries = self.read_invocations();
            if entries.len() >= min_count {
                return entries;
            }
            thread::sleep(Duration::from_millis(25));
        }
        self.read_invocations()
    }

    pub fn read_invocations(&self) -> Vec<ShimInvocation> {
        let Ok(content) = fs::read_to_string(&self.log_path) else {
            return Vec::new();
        };
        content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let mut map = HashMap::new();
                for part in line.split('|') {
                    if let Some((k, v)) = part.split_once('=') {
                        map.insert(k, v);
                    }
                }
                ShimInvocation {
                    raw_line: line.to_string(),
                    args: map.get("ARGS").copied().unwrap_or("").to_string(),
                    pid: map.get("PID").copied().unwrap_or("").to_string(),
                    pgid: map.get("PGID").copied().unwrap_or("").to_string(),
                    fd0: map.get("FD0").copied().unwrap_or("").to_string(),
                    fd1: map.get("FD1").copied().unwrap_or("").to_string(),
                    fd2: map.get("FD2").copied().unwrap_or("").to_string(),
                    xdg_activation_token: map.get("ACT").copied().unwrap_or("").to_string(),
                    desktop_startup_id: map.get("START").copied().unwrap_or("").to_string(),
                    display: map.get("DISP").copied().unwrap_or("").to_string(),
                    wayland_display: map.get("WL").copied().unwrap_or("").to_string(),
                    xdg_runtime_dir: map.get("RT").copied().unwrap_or("").to_string(),
                }
            })
            .collect()
    }
}

impl Drop for GuiShimGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.shim_path);
    }
}

/// Manages temporary executable mock commands prepended to PATH.
pub struct MockPathBin {
    pub dir: PathBuf,
    _owned_root: Option<PathBuf>,
}

impl MockPathBin {
    pub fn in_workspace(ws: &TempWorkspace, name: &str) -> Self {
        let dir = ws.root.join(format!("mock_bin_{}", name));
        fs::create_dir_all(&dir).expect("create mock bin dir");
        Self {
            dir,
            _owned_root: None,
        }
    }

    pub fn standalone(tag: &str) -> Self {
        let seq = WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!(
            "/tmp/ch_mock_{}_{}_{}",
            tag,
            std::process::id(),
            seq
        ));
        fs::create_dir_all(&root).expect("create standalone mock bin dir");
        Self {
            dir: root.clone(),
            _owned_root: Some(root),
        }
    }

    pub fn add_script(&self, name: &str, script_body: &str) -> PathBuf {
        let path = self.dir.join(name);
        let full = if script_body.starts_with("#!") {
            script_body.to_string()
        } else {
            format!("#!/bin/sh\n{}\n", script_body)
        };
        fs::write(&path, full).expect("write mock script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod mock script");
        path
    }

    pub fn prepended_path(&self) -> String {
        let existing = std::env::var("PATH").unwrap_or_default();
        format!("{}:{}", self.dir.display(), existing)
    }
}

impl Drop for MockPathBin {
    fn drop(&mut self) {
        if let Some(ref root) = self._owned_root {
            let _ = fs::remove_dir_all(root);
        }
    }
}

/// Isolated headless X11 + D-Bus session running `clipboard-history-gui` on Xvfb.
pub struct HeadlessX11Gui {
    xvfb: Child,
    dbus: Child,
    gui: Option<Child>,
    pub display: String,
    pub xauthority: String,
    pub dbus_address: String,
    pub gui_log_path: PathBuf,
    ws_home: PathBuf,
    ws_config_home: PathBuf,
    ws_data_home: PathBuf,
    ws_cache_home: PathBuf,
    ws_runtime_dir: PathBuf,
}

impl HeadlessX11Gui {
    pub fn has_tooling() -> bool {
        tool_exists("xvfb-run")
            && tool_exists("Xvfb")
            && tool_exists("dbus-daemon")
            && tool_exists("xdotool")
            && tool_exists("xprop")
            && tool_exists("xwininfo")
    }

    pub fn start_hidden(ws: &TempWorkspace) -> Self {
        Self::start_with_args(ws, &["--hidden"])
    }

    pub fn start_with_args(ws: &TempWorkspace, gui_args: &[&str]) -> Self {
        assert!(
            Self::has_tooling(),
            "Headless X11 tooling (xvfb-run, Xvfb, dbus-daemon, xdotool, xprop, xwininfo) missing"
        );

        let server_num = 110 + (WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed) % 400);
        let mut xvfb = Command::new("xvfb-run")
            .args([
                "-a",
                "-n",
                &server_num.to_string(),
                "-s",
                "-screen 0 1280x720x24",
                "sh",
                "-c",
                "echo \"${DISPLAY}|${XAUTHORITY:-}\"; exec cat",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn xvfb-run");

        let xvfb_stdout = xvfb.stdout.take().expect("xvfb-run stdout pipe");
        let mut xvfb_reader = BufReader::new(xvfb_stdout);
        let mut line = String::new();
        xvfb_reader
            .read_line(&mut line)
            .expect("read xvfb-run display/xauthority");
        let (disp_raw, xauth_raw) = line
            .trim()
            .split_once('|')
            .expect("xvfb-run failed to report DISPLAY|XAUTHORITY");
        let display = disp_raw.to_string();
        let xauthority = xauth_raw.to_string();
        assert!(!display.is_empty(), "xvfb-run reported empty DISPLAY");

        let mut dbus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .env("XDG_RUNTIME_DIR", &ws.runtime_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn dbus-daemon");

        let dbus_stdout = dbus.stdout.take().expect("dbus-daemon stdout pipe");
        let mut dbus_reader = BufReader::new(dbus_stdout);
        let mut dbus_address = String::new();
        dbus_reader
            .read_line(&mut dbus_address)
            .expect("read dbus-daemon address");
        let dbus_address = dbus_address.trim().to_string();
        assert!(
            !dbus_address.is_empty(),
            "dbus-daemon failed to report session bus address"
        );

        let gui_log_path = ws.runtime_dir.join("gui_headless.log");
        let log_file = fs::File::create(&gui_log_path).expect("create gui log");
        let log_err = log_file.try_clone().expect("clone gui log");

        let mut gui_cmd = Command::new(gui_bin());
        gui_cmd
            .args(gui_args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .process_group(0);
        ws.apply_isolated_env(&mut gui_cmd);
        gui_cmd
            .env("DISPLAY", &display)
            .env("DBUS_SESSION_BUS_ADDRESS", &dbus_address)
            .env("XDG_SESSION_TYPE", "x11");
        if !xauthority.is_empty() {
            gui_cmd.env("XAUTHORITY", &xauthority);
        }

        let gui = gui_cmd.spawn().expect("spawn clipboard-history-gui");

        let inst = Self {
            xvfb,
            dbus,
            gui: Some(gui),
            display,
            xauthority,
            dbus_address,
            gui_log_path,
            ws_home: ws.home.clone(),
            ws_config_home: ws.config_home.clone(),
            ws_data_home: ws.data_home.clone(),
            ws_cache_home: ws.cache_home.clone(),
            ws_runtime_dir: ws.runtime_dir.clone(),
        };

        assert!(
            inst.wait_for_dbus_owner(Duration::from_secs(8)),
            "GUI did not register com.antigravity.ClipboardHistory on D-Bus.\nLog:\n{}",
            inst.read_gui_logs()
        );
        inst
    }

    pub fn read_gui_logs(&self) -> String {
        fs::read_to_string(&self.gui_log_path).unwrap_or_default()
    }

    fn apply_session_env(&self, cmd: &mut Command) {
        cmd.env("HOME", &self.ws_home)
            .env("XDG_CONFIG_HOME", &self.ws_config_home)
            .env("XDG_DATA_HOME", &self.ws_data_home)
            .env("XDG_CACHE_HOME", &self.ws_cache_home)
            .env("XDG_RUNTIME_DIR", &self.ws_runtime_dir)
            .env("DISPLAY", &self.display)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.dbus_address)
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("WAYLAND_DISPLAY")
            .env("GSK_RENDERER", "cairo")
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("GSETTINGS_BACKEND", "memory")
            .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
            .env_remove("SWAYSOCK");
        if !self.xauthority.is_empty() {
            cmd.env("XAUTHORITY", &self.xauthority);
        }
    }

    pub fn wait_for_dbus_owner(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let mut cmd = Command::new("dbus-send");
            cmd.args([
                "--session",
                "--print-reply",
                "--dest=org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus.NameHasOwner",
                "string:com.antigravity.ClipboardHistory",
            ]);
            self.apply_session_env(&mut cmd);
            if let Ok(out) = cmd.output() {
                let s = String::from_utf8_lossy(&out.stdout);
                if s.contains("boolean true") {
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    pub fn invoke_gui(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(gui_bin());
        cmd.args(args);
        self.apply_session_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("invoke clipboard-history-gui")
    }

    pub fn invoke_cli_toggle(&self, extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(cli_bin());
        cmd.arg("toggle");
        self.apply_session_env(&mut cmd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("invoke clipboard-history toggle")
    }

    pub fn dbus_activate(&self) -> Output {
        let mut cmd = Command::new("gdbus");
        cmd.args([
            "call",
            "--session",
            "--dest",
            "com.antigravity.ClipboardHistory",
            "--object-path",
            "/com/antigravity/ClipboardHistory",
            "--method",
            "org.gtk.Application.Activate",
            "{}",
        ]);
        self.apply_session_env(&mut cmd);
        cmd.output().expect("gdbus call Activate")
    }

    pub fn find_visible_windows(&self) -> Vec<String> {
        let mut cmd = Command::new("xdotool");
        cmd.args(["search", "--onlyvisible", "--name", "Clipboard History"]);
        self.apply_session_env(&mut cmd);
        let Ok(out) = cmd.output() else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn wait_for_visible_window(&self, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let wins = self.find_visible_windows();
            if let Some(wid) = wins.into_iter().next() {
                if self.is_viewable(&wid) {
                    return Some(wid);
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        None
    }

    pub fn wait_for_hidden(&self, wid: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !self.is_viewable(wid) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    pub fn is_viewable(&self, wid: &str) -> bool {
        self.xwininfo(wid).contains("Map State: IsViewable")
    }

    pub fn xprop(&self, wid: &str) -> String {
        let mut cmd = Command::new("xprop");
        cmd.args(["-id", wid]);
        self.apply_session_env(&mut cmd);
        let out = cmd.output().expect("run xprop");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    pub fn xwininfo(&self, wid: &str) -> String {
        let mut cmd = Command::new("xwininfo");
        cmd.args(["-id", wid]);
        self.apply_session_env(&mut cmd);
        let out = cmd.output().expect("run xwininfo");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    pub fn xwininfo_tree(&self) -> String {
        let mut cmd = Command::new("xwininfo");
        cmd.args(["-root", "-tree"]);
        self.apply_session_env(&mut cmd);
        let out = cmd.output().expect("run xwininfo -root -tree");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    pub fn window_geometry(&self, wid: &str) -> Option<(i32, i32, i32, i32)> {
        let info = self.xwininfo(wid);
        let mut x = None;
        let mut y = None;
        let mut w = None;
        let mut h = None;
        for line in info.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("Absolute upper-left X:") {
                x = rest.trim().parse::<i32>().ok();
            } else if let Some(rest) = trimmed.strip_prefix("Absolute upper-left Y:") {
                y = rest.trim().parse::<i32>().ok();
            } else if let Some(rest) = trimmed.strip_prefix("Width:") {
                w = rest.trim().parse::<i32>().ok();
            } else if let Some(rest) = trimmed.strip_prefix("Height:") {
                h = rest.trim().parse::<i32>().ok();
            }
        }
        Some((x?, y?, w?, h?))
    }

    pub fn focus_window(&self, wid: &str) {
        let mut cmd = Command::new("xdotool");
        cmd.args(["windowfocus", "--sync", wid]);
        self.apply_session_env(&mut cmd);
        let _ = cmd.output();
    }

    pub fn move_pointer_to(&self, abs_x: i32, abs_y: i32) {
        let mut cmd = Command::new("xdotool");
        cmd.args([
            "mousemove",
            "--sync",
            &abs_x.to_string(),
            &abs_y.to_string(),
        ]);
        self.apply_session_env(&mut cmd);
        let _ = cmd.output();
    }

    pub fn click_at(&self, abs_x: i32, abs_y: i32, button: u8) {
        let mut cmd = Command::new("xdotool");
        cmd.args([
            "mousemove",
            "--sync",
            &abs_x.to_string(),
            &abs_y.to_string(),
            "click",
            &button.to_string(),
        ]);
        self.apply_session_env(&mut cmd);
        let _ = cmd.output();
    }

    pub fn key(&self, keysym: &str) {
        let mut cmd = Command::new("xdotool");
        cmd.args(["key", "--clearmodifiers", keysym]);
        self.apply_session_env(&mut cmd);
        let _ = cmd.output();
    }

    pub fn type_text(&self, text: &str) {
        let mut cmd = Command::new("xdotool");
        cmd.args(["type", "--delay", "25", "--clearmodifiers", text]);
        self.apply_session_env(&mut cmd);
        let _ = cmd.output();
    }

    pub fn read_x11_clipboard(&self) -> Option<String> {
        if !tool_exists("xclip") {
            return None;
        }
        let mut cmd = Command::new("xclip");
        cmd.args(["-o", "-selection", "clipboard"]);
        self.apply_session_env(&mut cmd);
        let out = cmd.output().ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).to_string())
        } else {
            None
        }
    }

    /// Spawns a plain GTK4 external X11 window wrapped in an RAII `ChildGroupGuard`.
    pub fn spawn_external_x11_window(&self, title: &str) -> Option<ChildGroupGuard> {
        let script = format!(
            r#"
import gi
gi.require_version('Gtk', '4.0')
from gi.repository import Gtk, Gio, GLib
app = Gtk.Application(application_id='com.example.TestExternalWindow', flags=Gio.ApplicationFlags.NON_UNIQUE)
def on_activate(a):
    w = Gtk.ApplicationWindow(application=a, title={title:?}, default_width=240, default_height=180)
    w.present()
app.connect('activate', on_activate)
GLib.timeout_add_seconds(25, lambda: app.quit())
app.run(None)
"#,
            title = title
        );
        let mut cmd = Command::new("python3");
        cmd.args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        self.apply_session_env(&mut cmd);
        cmd.spawn().ok().map(ChildGroupGuard)
    }

    pub fn wait_for_window_by_name(&self, name: &str, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(wid) = self.find_window_by_name(name) {
                if self.is_viewable(&wid) {
                    return Some(wid);
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        None
    }

    pub fn root_child_window_ids(&self) -> Vec<String> {
        self.xwininfo_tree()
            .lines()
            .filter_map(|l| {
                let trimmed = l.trim();
                if trimmed.starts_with("0x") {
                    trimmed.split_whitespace().next().map(|s| s.to_string())
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn count_visible_toplevel_popups(&self) -> usize {
        self.xwininfo_tree()
            .lines()
            .filter(|l| l.contains("has no name") || l.contains("Clipboard History"))
            .count()
    }

    pub fn find_window_by_name(&self, name: &str) -> Option<String> {
        let mut cmd = Command::new("xdotool");
        cmd.args(["search", "--onlyvisible", "--name", name]);
        self.apply_session_env(&mut cmd);
        let out = cmd.output().ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.trim().to_string())
            .find(|s| !s.is_empty())
    }
}

pub struct ChildGroupGuard(pub Child);

impl Drop for ChildGroupGuard {
    fn drop(&mut self) {
        kill_child_group(&mut self.0);
    }
}

fn kill_child_group(child: &mut Child) {
    if let Ok(None) = child.try_wait() {
        let pid = child.id();
        let _ = Command::new("kill")
            .args(["-TERM", &format!("-{}", pid)])
            .status();
        let deadline = Instant::now() + Duration::from_millis(120);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{}", pid)])
            .status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for HeadlessX11Gui {
    fn drop(&mut self) {
        if let Some(ref mut gui) = self.gui {
            kill_child_group(gui);
        }
        kill_child_group(&mut self.dbus);
        kill_child_group(&mut self.xvfb);
    }
}
