//! Combined entry point. One executable, two roles:
//!   StretchLock --daemon  -> service process (timer, lock overlay, IPC server)
//!   StretchLock           -> tray UI process; starts the daemon if absent
//! Two processes keep tray crashes isolated from the service while shipping
//! a single file.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
fn main() {
    let mut args = std::env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
        Some("--daemon") => {
            args.next();
            let code = stretchlock_daemon::run(args);
            std::process::exit(code);
        }
        Some("--help") | Some("-h") => {
            println!("StretchLock {}", env!("CARGO_PKG_VERSION"));
            println!("Usage: StretchLock [--daemon] [--log-level DEBUG|INFO|WARNING|ERROR|OFF]");
            println!("       StretchLock            start the tray UI (spawns --daemon if needed)");
            println!("       StretchLock --daemon   start the service process");
            std::process::exit(0);
        }
        _ => {
            let mut log_level: Option<String> = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--log-level" => {
                        let Some(val) = args.next() else {
                            eprintln!("--log-level requires a value");
                            std::process::exit(2);
                        };
                        log_level = Some(val);
                    }
                    other => {
                        eprintln!("Unknown argument: {other}");
                        eprintln!("Run StretchLock --help for usage.");
                        std::process::exit(2);
                    }
                }
            }
            let code = stretchlock_tray::run_with_log_level(log_level);
            std::process::exit(code);
        }
    }
}
