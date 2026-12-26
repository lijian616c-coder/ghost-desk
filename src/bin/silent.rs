#![windows_subsystem = "windows"]

use std::path::PathBuf;

use ghost_desk::arrange_once;
use ghost_desk::config::Config;
use ghost_desk::watcher::run_watch_daemon;

/// Zero-console-window silent executable:
/// - Default: runs full daemon (anti-sort lock guard + new-files zone + taskbar folder dedup +
///   desktop sticky note + FPS/GPU/CPU monitor HUD + global hotkeys).
/// - With `--once`: silently arranges & locks the desktop once and exits immediately.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let once = args.iter().any(|a| a == "--once");

    let config_path = args
        .windows(2)
        .find(|w| w[0] == "--config" || w[0] == "-c")
        .map(|w| PathBuf::from(&w[1]))
        .unwrap_or_else(Config::default_path);

    if once {
        let _ = arrange_once(&config_path, false, false);
    } else {
        let _ = run_watch_daemon(config_path, false);
    }
}
