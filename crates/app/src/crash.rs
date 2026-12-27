//! Panic diagnostics for the native Rune UI (port of the visible
//! `AppErrorBoundary` / `FatalError` surface in `src/App.tsx`).
//!
//! Rune catches panics in the window's view, poll, handlers and update
//! callbacks when `App::recover_panics_with` / `App::on_panic` are enabled, and
//! shows the fatal error panel until the user presses Reload. Every panic is
//! also logged through `tracing` and appended to `<config_dir>/crash.log` so a
//! crash note survives even if the window or event loop goes away.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rune::{PanicReport, Tx};

use crate::state::AppState;

/// Path of the crash note file inside the config directory.
pub fn crash_log_path(config_dir: &Path) -> PathBuf {
    config_dir.join("crash.log")
}

/// Append one timestamped crash entry to `<config_dir>/crash.log` (best effort).
pub fn append_crash_note(config_dir: &Path, note: &str) {
    if std::fs::create_dir_all(config_dir).is_err() {
        return;
    }
    let path = crash_log_path(config_dir);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    let _ = writeln!(file, "[{stamp}] {note}");
}

fn payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic>".to_string()
    }
}

/// Install the process panic hook: log every panic through `tracing` and write
/// a crash note to `<config_dir>/crash.log`.
///
/// Rune's own `capture_panic_location` hook chains to whatever hook is already
/// installed, so installing this first keeps the log/note on every panic path.
pub fn install_panic_hook(config_dir: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = payload_message(info.payload());
        let location = info.location().map(|location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        });
        match &location {
            Some(location) => tracing::error!(
                message = %message,
                location = %location,
                "application panic"
            ),
            None => tracing::error!(message = %message, "application panic"),
        }
        let note = match &location {
            Some(location) => format!("panic: {message} at {location}"),
            None => format!("panic: {message}"),
        };
        append_crash_note(&config_dir, &note);
        default_hook(info);
    }));
}

/// `App::on_panic` callback: log the structured `PanicReport` and write a crash
/// note. The window renders the fatal error panel with a Reload action.
pub fn on_panic(s: &mut AppState, report: &PanicReport, _tx: &mut Tx) {
    tracing::error!(
        phase = %report.phase(),
        message = report.message(),
        location = report.location().unwrap_or("-"),
        context = report.context().unwrap_or("-"),
        count = report.count(),
        repeat = report.is_repeat(),
        "UI panic recovered; showing fatal error panel"
    );
    append_crash_note(
        &s.config_dir,
        &format!("[ui:{}] {}", report.phase(), report.details()),
    );
}
