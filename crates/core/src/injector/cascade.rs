use crate::injector::copy_only::CopyOnlyInjector;
use crate::injector::traits::PasteInjector;
use crate::injector::wtype::WtypeInjector;
use crate::injector::x11_xtest::X11XTestInjector;
use crate::injector::xdotool::XdotoolInjector;
use crate::injector::ydotool::YdotoolInjector;
use crate::window_focus::WindowFocusDetector;
use tracing::info;

pub struct InjectorCascade {
    injectors: Vec<Box<dyn PasteInjector>>,
}

impl InjectorCascade {
    pub fn new() -> Self {
        let is_wayland = std::env::var("WAYLAND_DISPLAY").is_ok()
            || std::env::var("XDG_SESSION_TYPE").unwrap_or_default() == "wayland";

        let mut injectors: Vec<Box<dyn PasteInjector>> = Vec::new();

        if is_wayland {
            injectors.push(Box::new(WtypeInjector::new()));
            injectors.push(Box::new(YdotoolInjector::new()));
        } else {
            injectors.push(Box::new(XdotoolInjector::new()));
            injectors.push(Box::new(X11XTestInjector::new()));
        }

        // Always fallback to copy-only
        injectors.push(Box::new(CopyOnlyInjector::new()));

        Self { injectors }
    }

    pub fn detect_terminal_focus(&self) -> bool {
        static SHARED_DETECTOR: std::sync::OnceLock<WindowFocusDetector> =
            std::sync::OnceLock::new();
        let detector = SHARED_DETECTOR.get_or_init(WindowFocusDetector::new);
        if let Some((title, class)) = detector.get_active_window_info() {
            let is_term = WindowFocusDetector::is_terminal_window(&title, &class);
            info!(
                "Active window check: title='{}', class='{}', is_terminal={}",
                title, class, is_term
            );
            is_term
        } else {
            false
        }
    }

    pub async fn execute_paste(&self) -> (&'static str, bool) {
        let is_terminal = match tokio::time::timeout(
            std::time::Duration::from_millis(300),
            tokio::task::spawn_blocking(|| {
                static SHARED_DETECTOR: std::sync::OnceLock<WindowFocusDetector> =
                    std::sync::OnceLock::new();
                let detector = SHARED_DETECTOR.get_or_init(WindowFocusDetector::new);
                if let Some((title, class)) = detector.get_active_window_info() {
                    let is_term = WindowFocusDetector::is_terminal_window(&title, &class);
                    info!(
                        "Active window check: title='{}', class='{}', is_terminal={}",
                        title, class, is_term
                    );
                    is_term
                } else {
                    false
                }
            }),
        )
        .await
        {
            Ok(Ok(val)) => val,
            _ => false,
        };
        self.execute_paste_context(is_terminal).await
    }

    pub async fn execute_paste_context(&self, is_terminal: bool) -> (&'static str, bool) {
        for injector in &self.injectors {
            if injector.is_available() {
                info!(
                    "Attempting synthetic paste via injector: {} (is_terminal={})",
                    injector.name(),
                    is_terminal
                );
                if injector.inject_context(is_terminal).await {
                    return (injector.name(), true);
                }
            }
        }

        ("none", false)
    }
}

impl Default for InjectorCascade {
    fn default() -> Self {
        Self::new()
    }
}
