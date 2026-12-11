use crate::injector::traits::PasteInjector;
use async_trait::async_trait;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::{debug, warn};

pub struct YdotoolInjector;

impl YdotoolInjector {
    pub fn new() -> Self {
        Self
    }
    fn has_live_ydotoold_socket_at(path: &std::path::Path) -> bool {
        path.exists() && std::os::unix::net::UnixStream::connect(path).is_ok()
    }

    fn has_live_ydotoold_socket() -> bool {
        if let Ok(custom) = std::env::var("YDOTOOL_SOCKET") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return Self::has_live_ydotoold_socket_at(std::path::Path::new(trimmed));
            }
        }

        let mut candidates = Vec::new();
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = runtime_dir.trim();
            if !trimmed.is_empty() {
                candidates.push(std::path::PathBuf::from(trimmed).join(".ydotool_socket"));
            }
        }
        #[cfg(unix)]
        {
            let uid = unsafe { libc::getuid() };
            candidates.push(std::path::PathBuf::from(format!(
                "/run/user/{}/.ydotool_socket",
                uid
            )));
        }
        candidates.push(std::path::PathBuf::from("/tmp/.ydotool_socket"));

        candidates
            .into_iter()
            .any(|p| Self::has_live_ydotoold_socket_at(&p))
    }
}

impl Default for YdotoolInjector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PasteInjector for YdotoolInjector {
    fn name(&self) -> &'static str {
        "ydotool"
    }

    fn is_available(&self) -> bool {
        which::which("ydotool").is_ok() && Self::has_live_ydotoold_socket()
    }

    async fn inject(&self) -> bool {
        self.inject_context(false).await
    }

    async fn inject_context(&self, is_terminal: bool) -> bool {
        debug!("Injecting paste via ydotool (is_terminal={})", is_terminal);
        // Keycode 29 = KEY_LEFTCTRL, 42 = KEY_LEFTSHIFT, 47 = KEY_V
        let args: &[&str] = if is_terminal {
            &["key", "29:1", "42:1", "47:1", "47:0", "42:0", "29:0"]
        } else {
            &["key", "29:1", "47:1", "47:0", "29:0"]
        };
        let mut cmd = Command::new("ydotool");
        cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);

        match tokio::time::timeout(Duration::from_secs(2), cmd.status()).await {
            Ok(Ok(status)) => status.success(),
            Ok(Err(e)) => {
                debug!("ydotool execution failed: {}", e);
                false
            }
            Err(_) => {
                warn!("ydotool timed out after 2s");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn test_ydotoold_socket_liveness_check() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dead_sock = dir.path().join("nonexistent.ydotool_socket");
        assert!(!YdotoolInjector::has_live_ydotoold_socket_at(&dead_sock));

        let regular_file = dir.path().join("stale.ydotool_socket");
        std::fs::write(&regular_file, b"").expect("write stale file");
        assert!(!YdotoolInjector::has_live_ydotoold_socket_at(
            &regular_file
        ));

        let live_sock = dir.path().join("live.ydotool_socket");
        let _listener =
            std::os::unix::net::UnixListener::bind(&live_sock).expect("bind unix socket");
        assert!(YdotoolInjector::has_live_ydotoold_socket_at(&live_sock));
    }
}
