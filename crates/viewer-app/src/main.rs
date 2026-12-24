#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Write;

/// Best-effort crash log next to any other temp files; failures here are
/// ignored so the failure path itself never panics.
fn crash_log_path() -> std::path::PathBuf {
    std::env::temp_dir().join("stanish-view-crash.log")
}

/// Reports a startup failure or panic: stderr, a best-effort crash log, and
/// an rfd error dialog. Every side effect is best-effort; this path must not
/// panic.
fn report_failure(context: &str, message: &str) {
    eprintln!("stanish-view: {context}: {message}");
    let text = format!("stanish-view {context}: {message}\n");
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crash_log_path())
        .and_then(|mut file| file.write_all(text.as_bytes()));
    let _ = rfd::MessageDialog::new()
        .set_title("StAnish View")
        .set_description(message)
        .set_level(rfd::MessageLevel::Error)
        .show();
}

fn main() {
    std::panic::set_hook(Box::new(|panic_info| {
        let payload = panic_info.payload();
        let payload_text = if let Some(text) = payload.downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = payload.downcast_ref::<String>() {
            text.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let location = panic_info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        report_failure("panic", &format!("{payload_text} at {location}"));
    }));
    if let Err(error) = viewer_app::app::run() {
        report_failure("startup failure", &error.to_string());
        std::process::exit(1);
    }
}
