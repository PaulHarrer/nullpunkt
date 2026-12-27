#![forbid(unsafe_code)]
//! Nullpunkt's native desktop UI on Rune.
//!
//! * [`i18n`] — message catalog, `t!` / `tf!` / `tn!` and the language choice.
//! * [`bridge`] — runs `app_core::service` futures off the UI thread on Tokio and
//!   delivers their results through Rune `Latest` slots.
//! * [`state`] — the owned UI state, async result application (`poll`) and the
//!   global key handling.
//! * [`theme`] / [`prefs`] / [`tokens`] — OpenCode kit theme mode, `ui.json`
//!   preferences and derived layout tokens.
//! * [`tabs`] / [`explorer`] / [`palette`] — pure state models for tabs,
//!   schema explorer filtering and the command palette.
//! * [`saved_queries`] — named SQL queries persisted in `queries.json`.
//! * [`ui`] — the Rune view: custom titlebar, sidebar, inset panel, status bar
//!   and dialogs.
//! * [`updates`] — Windows in-app self-update backend (`rune-update`) and the
//!   UI-facing update status.
//! * [`test_support`] — deterministic demo state for headless snapshots/tests.
//!
//! `settings` and `backup` hold the Settings and Backup/Restore dialog state
//! machines.

// First, so its macros are in scope in every module below.
#[macro_use]
pub mod i18n;

pub mod backup;
pub mod bridge;
pub mod crash;
pub mod data;
pub mod explorer;
pub mod grid;
pub mod grid_prefs;
pub mod limits;
pub mod manager;
pub mod mcp;
pub mod palette;
pub mod prefs;
pub mod result_grid;
pub mod saved_queries;
pub mod settings;
pub mod sql;
pub mod sql_tab;
pub mod state;
pub mod tabs;
pub mod test_support;
pub mod theme;
pub mod tokens;
pub mod ui;
pub mod updates;
pub mod workspace;

pub use state::AppState;
pub use ui::view;

use std::path::PathBuf;
use std::sync::Arc;

use rune::{App, AppSpec, Titlebar, Waker};

fn setup_waker(s: &mut AppState, waker: Waker) {
    s.set_waker(waker);
}

/// Rune app specification shared by the windowed app, headless tests and scenes.
fn app_spec() -> AppSpec<AppState> {
    AppSpec {
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: Some(setup_waker),
        poll: Some(state::poll),
        scenes: &[
            ("demo", test_support::seed_demo),
            ("demo-data", test_support::seed_demo_data),
            ("demo-data-dark", test_support::seed_demo_data_dark),
            ("demo-data-light", test_support::seed_demo_data_light),
            (
                "demo-data-inspector-dark",
                test_support::seed_demo_data_inspector_dark,
            ),
            (
                "demo-data-inspector-light",
                test_support::seed_demo_data_inspector_light,
            ),
            (
                "demo-structure-dark",
                test_support::seed_demo_structure_dark,
            ),
            (
                "demo-structure-light",
                test_support::seed_demo_structure_light,
            ),
            ("phase5-sql-dark", test_support::seed_demo_sql_dark),
            ("phase5-sql-light", test_support::seed_demo_sql_light),
            (
                "saved-queries-dark",
                test_support::seed_demo_saved_queries_dark,
            ),
            (
                "saved-queries-light",
                test_support::seed_demo_saved_queries_light,
            ),
            ("query-name-dark", test_support::seed_demo_query_name_dark),
            ("query-name-light", test_support::seed_demo_query_name_light),
            (
                "update-ready-dark",
                test_support::seed_demo_update_ready_dark,
            ),
            (
                "update-ready-light",
                test_support::seed_demo_update_ready_light,
            ),
            ("phase5-danger-dark", test_support::seed_demo_danger_dark),
            ("phase5-danger-light", test_support::seed_demo_danger_light),
            ("phase5-mcp-dark", test_support::seed_demo_mcp_dark),
            ("phase5-mcp-light", test_support::seed_demo_mcp_light),
            (
                "phase6-settings-appearance-dark",
                test_support::seed_demo_settings_appearance_dark,
            ),
            (
                "phase6-settings-appearance-light",
                test_support::seed_demo_settings_appearance_light,
            ),
            (
                "phase6-settings-query-dark",
                test_support::seed_demo_settings_query_dark,
            ),
            (
                "phase6-settings-query-light",
                test_support::seed_demo_settings_query_light,
            ),
            (
                "phase6-settings-grid-dark",
                test_support::seed_demo_settings_grid_dark,
            ),
            (
                "phase6-settings-grid-light",
                test_support::seed_demo_settings_grid_light,
            ),
            (
                "phase6-settings-mcp-dark",
                test_support::seed_demo_settings_mcp_dark,
            ),
            (
                "phase6-settings-mcp-light",
                test_support::seed_demo_settings_mcp_light,
            ),
            (
                "phase6-settings-backup-tools-dark",
                test_support::seed_demo_settings_backup_tools_dark,
            ),
            (
                "phase6-settings-backup-tools-light",
                test_support::seed_demo_settings_backup_tools_light,
            ),
            (
                "phase6-backup-progress-dark",
                test_support::seed_demo_backup_progress_dark,
            ),
            (
                "phase6-backup-progress-light",
                test_support::seed_demo_backup_progress_light,
            ),
            (
                "phase6b-sidebar-dark",
                test_support::seed_demo_phase6b_sidebar_dark,
            ),
            (
                "phase6b-sidebar-light",
                test_support::seed_demo_phase6b_sidebar_light,
            ),
            (
                "phase6b-settings-nav-dark",
                test_support::seed_demo_phase6b_settings_nav_dark,
            ),
            (
                "phase6b-settings-nav-light",
                test_support::seed_demo_phase6b_settings_nav_light,
            ),
            (
                "phase6b-backup-tabs-dark",
                test_support::seed_demo_phase6b_backup_tabs_dark,
            ),
            (
                "phase6b-backup-tabs-light",
                test_support::seed_demo_phase6b_backup_tabs_light,
            ),
            #[cfg(debug_assertions)]
            (
                "debug-settings-seed-dark",
                test_support::seed_demo_settings_debug_dark,
            ),
            #[cfg(debug_assertions)]
            (
                "debug-settings-seed-light",
                test_support::seed_demo_settings_debug_light,
            ),
            (
                "palette-search-dark",
                test_support::seed_demo_palette_search_dark,
            ),
            (
                "palette-search-light",
                test_support::seed_demo_palette_search_light,
            ),
        ],
        min_size: Some((900.0, 560.0)),
        ..AppSpec::without_init("Nullpunkt", (1280.0, 820.0), view)
    }
}

/// Add the shell hooks shared by every build of the app.
fn finish_app(app: App<AppState>) -> App<AppState> {
    let handle = app.handle();
    app.titlebar(Titlebar::new(tokens::TITLEBAR_HEIGHT))
        // Always open maximized; restoring returns to the AppSpec size (1280x820).
        .maximized(true)
        .cpu_first(rune::CpuFirst::Auto)
        .prewarm_effects(rune::PrewarmEffects::ALL)
        .on_key_capture(state::on_key_capture)
        .on_focus(state::on_window_focus)
        .recover_panics_with(ui::panic_view)
        .capture_panic_location(true)
        .on_panic(crash::on_panic)
        .on_ready(move |_window| {
            spawn_launch_report();
            let update_handle = handle.clone();
            handle.update(move |s: &mut AppState, tx: &mut rune::Tx| {
                s.attach_updater(update_handle);
                s.begin_startup(tx);
            });
        })
        .on_quit_request_with_reason(state::on_quit_request_with_reason)
        .on_close(|s: &mut AppState, _tx: &mut rune::Tx| s.shutdown_now())
        .on_quit(|s: &mut AppState, _tx: &mut rune::Tx| s.shutdown_now())
}

/// Build the Rune app around an arbitrary state initializer (used by tests and
/// headless runs that inject deterministic demo state).
pub fn build_app_with(init: impl FnOnce() -> AppState + 'static) -> App<AppState> {
    finish_app(App::new(app_spec()).init(init))
}

/// Build the Rune app around an already-constructed core and MCP state.
pub fn build_app(
    core: Arc<app_core::state::AppState>,
    mcp: app_core::mcp::McpState,
    config_dir: PathBuf,
) -> App<AppState> {
    build_app_with(move || AppState::new(core, mcp, config_dir))
}

/// Optional cold-start diagnostics: set `NULLPUNKT_LAUNCH_TRACE` to `1` (stderr)
/// or to a file path; shortly after the first frame the process writes Rune's
/// launch marks (microseconds since process start), metrics and notes.
fn spawn_launch_report() {
    let Some(target) = std::env::var_os("NULLPUNKT_LAUNCH_TRACE") else {
        return;
    };
    if target == "0" {
        return;
    }
    let Some(boot) = BOOT
        .get()
        .map(|(main_at, age)| (*main_at, *age))
        .or_else(|| rune::process_age().map(|age| (rune::time::now(), age)))
    else {
        return;
    };
    let main_at = boot.0;
    let age = boot.1;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut out = String::new();
        for (name, at) in rune::marks::marks() {
            let us = (age + at.saturating_duration_since(main_at)).as_micros();
            out.push_str(&format!("launch-mark {name} {us}\n"));
        }
        for (name, total) in rune::marks::metrics() {
            out.push_str(&format!("launch-metric {name} {total}\n"));
        }
        for (name, value) in rune::marks::notes() {
            out.push_str(&format!("launch-note {name} {value}\n"));
        }
        if target == "1" || target == "true" {
            eprintln!("{out}");
        } else if let Err(err) = std::fs::write(&target, out) {
            eprintln!("nullpunkt: could not write launch trace: {err}");
        }
    });
}

static BOOT: std::sync::OnceLock<(rune::time::Instant, std::time::Duration)> =
    std::sync::OnceLock::new();

/// Snapshot the process age at the very start of `main` so launch marks are
/// reported relative to process start.
pub fn record_boot() {
    BOOT.get_or_init(|| (rune::time::now(), rune::process_age().unwrap_or_default()));
}

/// Build a minimal app state that renders the fatal error panel when startup
/// (config directory / profile store / MCP settings) fails.
fn fatal_state(message: String) -> AppState {
    let fallback_dir = std::env::temp_dir().join(format!("nullpunkt-fatal-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&fallback_dir);
    let core =
        app_core::state::AppState::new(&fallback_dir, Arc::new(db_core::MemorySecretStore::new()))
            .map(Arc::new)
            .unwrap_or_else(|err| {
                eprintln!("Nullpunkt could not initialize a fallback state: {err}");
                std::process::exit(1);
            });
    let mcp = app_core::mcp::McpState::new(&fallback_dir).unwrap_or_else(|err| {
        eprintln!("Nullpunkt could not initialize fallback MCP state: {err}");
        std::process::exit(1);
    });
    let mut state = AppState::new(core, mcp, fallback_dir);
    state.fatal_error = Some(i18n::localize_error(&message).into_owned());
    state
}

/// Ensure the config directory exists and is writable before loading state.
fn check_config_dir(config_dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(config_dir).map_err(|err| {
        format!(
            "config directory {} could not be created: {err}",
            config_dir.display()
        )
    })?;
    let probe = config_dir.join(format!("nullpunkt-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"ok").map_err(|err| {
        format!(
            "config directory {} is not writable: {err}",
            config_dir.display()
        )
    })?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Window and taskbar icon. macOS keeps the bundle icon.
fn set_window_icon() {
    // Icon resource id from `assets/nullpunkt.rc`.
    #[cfg(target_os = "windows")]
    rune::set_app_icon_resource(1);
    #[cfg(target_os = "linux")]
    if let Err(err) = rune::set_app_icon(include_bytes!("../assets/128x128@2x.png").as_slice()) {
        eprintln!("failed to set the window icon: {err}");
    }
}

/// Resolve the config directory and run the app. Startup failures render a
/// visible fatal error panel instead of exiting without UI.
///
/// Non-visual startup (config directory probe, profile store, MCP settings) runs
/// on Rune's prewarm worker overlapping the native event-loop build. Profiles,
/// query limits and the MCP endpoint start in `on_ready`, after frame 1.
pub fn run() {
    let config_dir = app_core::config_dir().unwrap_or_else(|| PathBuf::from("."));
    // Before anything produces text; `AppState` reads the small file again. Not
    // part of `app_spec` / `build_app_with`: tests stay English on any machine.
    i18n::init(prefs::UiPrefs::load(&config_dir).language);
    record_boot();
    crash::install_panic_hook(config_dir.clone());
    set_window_icon();

    let prewarm_dir = config_dir.clone();
    let prewarm =
        move || -> Result<(Arc<app_core::state::AppState>, app_core::mcp::McpState), String> {
            check_config_dir(&prewarm_dir)?;
            let core = app_core::state::AppState::new(
                &prewarm_dir,
                Arc::new(db_core::KeyringStore::new()),
            )
            .map_err(|err| format!("failed to load application state: {err}"))?;
            let mcp = app_core::mcp::McpState::new(&prewarm_dir)
                .map_err(|err| format!("failed to load MCP settings: {err}"))?;
            Ok((Arc::new(core), mcp))
        };
    let finish = move |startup: Result<
        (Arc<app_core::state::AppState>, app_core::mcp::McpState),
        String,
    >| {
        match startup {
            Ok((core, mcp)) => AppState::new(core, mcp, config_dir),
            Err(message) => {
                eprintln!("Nullpunkt failed to start: {message}");
                fatal_state(message)
            }
        }
    };
    finish_app(App::new(app_spec()).init_send(prewarm, finish)).run();
}
