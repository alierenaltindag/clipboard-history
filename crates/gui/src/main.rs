mod app;
mod diagnostics_dialog;
mod diff_dialog;
mod focus_dismiss;
mod injector;
mod list_row;
mod pairing_dialog;
mod search;
mod settings_dialog;
mod snippet_dialog;
mod style;
mod transforms_dialog;
mod window;

use clap::Parser;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "clipboard-history-gui",
    author,
    version,
    about = "Linux Universal Clipboard History Manager GUI Popup"
)]
struct Cli {
    #[arg(short, long, help = "Toggle the visibility of the popup window")]
    toggle: bool,

    #[arg(short, long, help = "Open preferences settings dialog")]
    settings: bool,

    #[arg(long, help = "Start application silently in background")]
    hidden: bool,

    #[arg(short = 'b', long, help = "Start application silently in background")]
    background: bool,
}

fn main() {
    clipboard_history_core::security::apply_process_memory_shield();

    let _ = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    // Constrained Tokio runtime to avoid spawning 16-32 threads on every --toggle launch
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(1024 * 1024)
        .enable_all()
        .build()
        .expect("Failed to initialize Tokio runtime");

    // Enter runtime on main thread so that all async calls within GLib event loop have an active reactor
    let _guard = rt.enter();

    // Keep the runtime alive indefinitely
    Box::leak(Box::new(rt));

    #[cfg(feature = "gtk")]
    {
        let _ = libadwaita::init();
        libadwaita::StyleManager::default().set_color_scheme(libadwaita::ColorScheme::ForceDark);
        info!("Launching native GTK4/Libadwaita Clipboard History popup");
        let app = app::ClipboardApp::new();
        std::process::exit(app.run());
    }

    #[cfg(not(feature = "gtk"))]
    {
        info!("Running clipboard-history-gui in standalone injector cascade mode");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let cascade = InjectorCascade::new();
            let (name, success) = cascade.execute_paste().await;
            info!(
                "Paste injector probe completed: name={}, success={}",
                name, success
            );
        });
    }
}
