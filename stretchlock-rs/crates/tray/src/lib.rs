//! Tray library entry, shared by the combined `StretchLock` binary.

#[cfg(windows)]
pub mod app;
#[cfg(windows)]
pub mod autostart;
pub mod icon;
pub mod ipc;
// Pure serde/validation logic; compiled on every target so its tests run
// outside Windows too. The UI layers that consume it are windows-only.
pub mod settings;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod ui;

/// Run the tray UI until the user quits (never stops the daemon).
pub fn run() -> i32 {
    run_with_log_level(None)
}

/// Run the tray UI with an optional CLI `--log-level` override.
#[cfg(windows)]
pub fn run_with_log_level(log_level: Option<String>) -> i32 {
    use stretchlock_core::logging;
    let store = stretchlock_core::ConfigStore::default();
    let mut config = store.load();
    if let Some(level) = log_level {
        config.log_level = level;
        config.validate();
    }
    logging::init(&config.log_level, Some(&store.dir));
    log::info!("tray starting");
    app::run(config);
    0
}

#[cfg(not(windows))]
pub fn run_with_log_level(_log_level: Option<String>) -> i32 {
    eprintln!("StretchLock tray only runs on Windows");
    1
}
