//! Headless tests for Phase 6: the OpenCode-style Settings dialog, the
//! Backup/Restore dialog and the fatal startup error panel.

#![forbid(unsafe_code)]

use std::time::Duration;

use app_core::dto::{BackupEvent, BackupFormat, BackupResult, PickedFile, RestoreResult};
use app_core::error::CommandError;
use db_core::DbError;
use nullpunkt_app::backup::{BackupJobOutcome, JobKind, JobPhase, JobResult};
use nullpunkt_app::settings::SettingsSection;
use nullpunkt_app::state::{AppState, DialogId};
use nullpunkt_app::test_support;
use nullpunkt_app::theme::ThemeMode;
use rune::{Env, Key, KeyEvent, Mods, Runtime};
use uuid::Uuid;

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

fn runtime(state: AppState) -> Runtime<AppState> {
    nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0))
}

fn command(c: char) -> KeyEvent {
    KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    }
}

fn type_text(rt: &mut Runtime<AppState>, text: &str) {
    for ch in text.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(DT);
    }
}

fn all_texts(rt: &Runtime<AppState>) -> Vec<String> {
    rt.elements().into_iter().filter_map(|e| e.text).collect()
}

fn settle(rt: &mut Runtime<AppState>, frames: usize) {
    for _ in 0..frames {
        rt.frame(DT);
    }
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

#[test]
fn settings_opens_from_gear_switches_sections_and_theme_applies() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("statusbar-settings");
    rt.frame(DT);

    assert!(rt.find("settings-body").is_some(), "settings dialog body");
    assert!(rt.find("settings-pane-appearance").is_some());
    for section in SettingsSection::ALL {
        assert!(
            rt.find(&format!("settings-nav-{}", section.key()))
                .is_some(),
            "missing nav {}",
            section.key()
        );
    }

    // Theme applies immediately and is persisted in ui.json.
    rt.click("settings-theme-light");
    rt.frame(DT);
    assert_eq!(rt.state.prefs.theme, ThemeMode::Light);
    let ui = std::fs::read_to_string(rt.state.config_dir.join("ui.json")).unwrap();
    assert!(ui.contains("\"theme\": \"light\""), "ui.json: {ui}");

    // Sidebar toggles default to rows on / size off, apply immediately and persist.
    assert!(rt.state.prefs.sidebar_show_rows);
    assert!(!rt.state.prefs.sidebar_show_size);
    assert!(rt.find("settings-appearance-sidebar-card").is_some());
    assert!(rt.find("settings-sidebar-rows").is_some());
    assert!(rt.find("settings-sidebar-size").is_some());
    // The sidebar card starts below the fold of the pane.
    rt.wheel(640.0, 450.0, -600.0);
    settle(&mut rt, 30);
    rt.click("settings-sidebar-size");
    rt.frame(DT);
    assert!(rt.state.prefs.sidebar_show_size);
    assert!(rt.state.prefs.sidebar_show_rows);
    rt.click("settings-sidebar-rows");
    rt.frame(DT);
    assert!(!rt.state.prefs.sidebar_show_rows);
    let ui = std::fs::read_to_string(rt.state.config_dir.join("ui.json")).unwrap();
    assert!(ui.contains("\"sidebarShowRows\": false"), "ui.json: {ui}");
    assert!(ui.contains("\"sidebarShowSize\": true"), "ui.json: {ui}");

    // Switch to Query & limits.
    rt.click("settings-nav-query");
    rt.frame(DT);
    assert!(rt.find("settings-pane-query").is_some());
    assert!(rt.find("settings-max-rows").is_some());
    assert!(rt.find("settings-max-cell-chars").is_some());
    assert!(rt.find("settings-timeout").is_some());

    // Switch to Data grid and toggle both live preferences.
    rt.click("settings-nav-grid");
    rt.frame(DT);
    assert!(rt.find("settings-pane-grid").is_some());
    let before = rt.state.grid_prefs.prefs();
    rt.click("settings-color-booleans");
    rt.frame(DT);
    assert_eq!(
        rt.state.grid_prefs.prefs().color_booleans,
        !before.color_booleans
    );
    rt.click("settings-boolean-toggles");
    rt.frame(DT);
    assert_eq!(
        rt.state.grid_prefs.prefs().boolean_toggles,
        !before.boolean_toggles
    );
    assert!(before.grid_lines, "grid lines default on");
    rt.click("settings-grid-lines");
    rt.frame(DT);
    assert!(!rt.state.grid_prefs.prefs().grid_lines);
    let grid = std::fs::read_to_string(rt.state.config_dir.join("grid-prefs.json")).unwrap();
    assert!(
        grid.contains("\"gridLines\": false"),
        "grid-prefs.json: {grid}"
    );
    assert!(rt.state.config_dir.join("grid-prefs.json").exists());

    // Switch to Backup tools.
    rt.click("settings-nav-backup-tools");
    rt.frame(DT);
    assert!(rt.find("settings-pane-backup-tools").is_some());
    assert!(rt.find("settings-tools-dir").is_some());
    assert!(rt.find("settings-tool-pg_dump").is_some());
    assert!(rt.find("settings-tools-choose").is_some());
}

#[test]
fn settings_mcp_client_selector_switches_snippet_and_copy() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("statusbar-settings");
    rt.frame(DT);
    rt.click("settings-nav-mcp");
    rt.frame(DT);

    assert!(rt.find("settings-mcp-client-select").is_some());
    for client in [
        "claude-code",
        "codex",
        "grok-build",
        "opencode",
        "claude-desktop",
    ] {
        assert!(
            rt.find(&format!("settings-mcp-client-{client}")).is_some(),
            "missing client {client}"
        );
    }

    // Claude Code is selected by default and its command is shown and copied.
    assert_eq!(rt.state.settings.mcp_setup_client, "claude-code");
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("claude mcp add nullpunkt --")),
        "Claude Code snippet shown"
    );
    rt.update(|_, tx| tx.scroll_into_view("settings-mcp-copy"));
    rt.frame(DT);
    rt.click("settings-mcp-copy");
    rt.frame(DT);
    let snippet = rt.take_copy_request().expect("snippet copied");
    assert!(snippet.contains("claude mcp add nullpunkt --"));
    assert!(snippet.contains("--mcp"));
    assert!(rt.state.settings.mcp_snippet_copied);

    // Switching clients resets "Copied" and shows/copies the new snippet.
    rt.update(|_, tx| tx.scroll_into_view("settings-mcp-client-codex"));
    rt.frame(DT);
    rt.click("settings-mcp-client-codex");
    rt.frame(DT);
    assert_eq!(rt.state.settings.mcp_setup_client, "codex");
    assert!(!rt.state.settings.mcp_snippet_copied);
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("codex mcp add nullpunkt --")),
        "Codex command shown"
    );
    assert!(
        texts
            .iter()
            .any(|text| text.contains("[mcp_servers.nullpunkt]")),
        "Codex TOML block shown"
    );
    rt.update(|_, tx| tx.scroll_into_view("settings-mcp-copy"));
    rt.frame(DT);
    rt.click("settings-mcp-copy");
    rt.frame(DT);
    let snippet = rt.take_copy_request().expect("codex snippet copied");
    assert!(snippet.contains("codex mcp add nullpunkt --"));
    assert!(snippet.contains("[mcp_servers.nullpunkt]"));

    rt.update(|_, tx| tx.scroll_into_view("settings-mcp-client-opencode"));
    rt.frame(DT);
    rt.click("settings-mcp-client-opencode");
    rt.frame(DT);
    assert_eq!(rt.state.settings.mcp_setup_client, "opencode");
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("https://opencode.ai/config.json")),
        "OpenCode JSON shown"
    );
}

#[test]
fn settings_mcp_enable_asks_for_confirmation_and_escape_closes_top_most() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("statusbar-settings");
    rt.frame(DT);
    rt.click("settings-nav-mcp");
    rt.frame(DT);
    assert!(rt.find("settings-pane-mcp").is_some());
    assert!(rt.find("settings-mcp-enabled").is_some());

    // Enabling first shows the confirmation dialog.
    rt.click("settings-mcp-enabled");
    rt.frame(DT);
    assert!(
        rt.state.dialogs.contains(DialogId::McpEnableConfirm),
        "confirmation dialog opened"
    );
    assert!(rt.find("mcp-enable-body").is_some());
    assert!(rt.find("mcp-enable-cancel").is_some());
    assert!(rt.find("mcp-enable-confirm").is_some());

    // Escape closes only the top-most confirmation dialog.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::McpEnableConfirm));
    assert!(rt.state.dialogs.contains(DialogId::Settings));
    assert!(rt.find("settings-body").is_some());
    assert!(rt.find("mcp-enable-body").is_none());

    // Palette opens above settings; Escape closes only the palette.
    rt.key(command('k'));
    rt.frame(DT);
    assert!(rt.find("palette-body").is_some());
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(rt.find("palette-body").is_none());
    assert!(rt.state.dialogs.contains(DialogId::Settings));
    assert!(rt.find("settings-body").is_some());

    // Escape closes settings now.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(!rt.state.dialogs.is_open());
    assert!(rt.find("settings-body").is_none());
}

#[test]
fn settings_query_limits_save_persists_and_marks_saved() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("statusbar-settings");
    rt.frame(DT);
    rt.click("settings-nav-query");
    rt.frame(DT);
    // Wait for settings_get to populate the fields.
    for _ in 0..40 {
        if !rt.state.settings.limits_loading {
            break;
        }
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    settle(&mut rt, 2);
    assert!(!rt.state.settings.limits_loading);
    assert_eq!(rt.state.settings.max_rows.text, "500");

    // The demo fixture has no live core session; clear the UI-only session so
    // the save path only persists the query limits (the session-timeout
    // service call is covered by app_core's service tests).
    rt.update(|s, _| {
        s.conn.active_session = None;
        s.conn.sessions.clear();
    });
    rt.frame(DT);

    rt.click("settings-save");
    for _ in 0..60 {
        rt.frame(DT);
        if rt.state.settings.saved {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    rt.frame(DT);
    assert!(rt.state.settings.saved, "saved indicator state");
    assert!(rt.find("settings-saved").is_some());
    assert_eq!(
        rt.state.prefs.query_limits,
        Some(db_core::QueryLimits {
            max_rows: 500,
            max_cell_chars: 10_000,
        })
    );
    let ui = std::fs::read_to_string(rt.state.config_dir.join("ui.json")).unwrap();
    assert!(ui.contains("maxRows"), "ui.json limits: {ui}");
}

// ---------------------------------------------------------------------------
// Backup & restore
// ---------------------------------------------------------------------------

fn make_demo_read_write(state: &mut AppState) {
    let profile_id = test_support::demo_profile_id();
    if let Some(profile) = state
        .conn
        .profiles
        .iter_mut()
        .find(|profile| profile.id == profile_id)
    {
        profile.read_only = false;
    }
    let session_id = test_support::demo_session_id();
    if let Some(session) = state
        .conn
        .sessions
        .iter_mut()
        .find(|session| session.session_id == session_id)
    {
        session.access_mode = db_core::AccessMode::ReadWrite;
        session.server_info.access_mode = db_core::AccessMode::ReadWrite;
    }
}

#[test]
fn backup_dialog_opens_from_palette_with_all_options_and_tabs() {
    let mut state = test_support::demo_state();
    make_demo_read_write(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);

    rt.key(command('k'));
    rt.frame(DT);
    type_text(&mut rt, "backup database");
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::Backup));
    assert!(rt.find("backup-body").is_some());
    assert!(rt.find("backup-panel-backup").is_some());
    assert!(rt.find("backup-format-custom").is_some());
    assert!(rt.find("backup-format-plain").is_some());
    assert!(rt.find("backup-content-all").is_some());
    assert!(rt.find("backup-content-schemaOnly").is_some());
    assert!(rt.find("backup-content-dataOnly").is_some());
    assert!(rt.find("backup-schema-0").is_some());
    assert!(rt.find("backup-schema-1").is_some());
    assert!(rt.find("backup-no-owner").is_some());
    assert!(rt.find("backup-no-privileges").is_some());
    // demo_mode seeds deterministic PostgreSQL tools.
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|t| t.contains("pg_dump 17.2")));
    assert!(rt.find("backup-create").is_some());

    // Plain SQL exposes gzip compression + levels; custom exposes all levels.
    rt.click("backup-format-plain");
    rt.frame(DT);
    assert_eq!(rt.state.backup.format, BackupFormat::Plain);
    assert!(rt.find("backup-plain-gzip").is_some());
    assert_eq!(rt.state.backup.compression(), None);
    rt.click("backup-plain-gzip");
    rt.frame(DT);
    assert_eq!(rt.state.backup.compression(), Some(6));

    // Toggle schema + content options.
    rt.click("backup-schema-1");
    rt.frame(DT);
    assert_eq!(
        rt.state.backup.selected_schemas,
        vec!["analytics".to_string()]
    );
    rt.click("backup-content-dataOnly");
    rt.frame(DT);
    assert_eq!(
        rt.state.backup.content,
        app_core::dto::BackupContent::DataOnly
    );
    rt.update(|_, tx| tx.scroll_into_view("backup-no-owner"));
    rt.frame(DT);
    rt.click("backup-no-owner");
    rt.frame(DT);
    let options = rt.state.backup_current_options();
    assert_eq!(options.format, BackupFormat::Plain);
    assert_eq!(options.schemas, vec!["analytics".to_string()]);
    assert_eq!(options.compression, Some(6));
    assert!(options.no_owner);
    assert!(!options.no_privileges);

    // Restore tab shows restore options (read-write session).
    rt.click("backup-tab-restore");
    rt.frame(DT);
    assert!(rt.find("backup-panel-restore").is_some());
    assert!(rt.find("backup-pick-restore-file").is_some());
    assert!(rt.find("backup-pick-restore-dir").is_some());
    assert!(rt.find("backup-restore-clean").is_some());
    assert!(rt.find("backup-restore-no-owner").is_some());
    assert!(rt.find("backup-restore-single-transaction").is_some());
    assert!(rt.find("backup-restore-stop-on-error").is_some());
    assert!(rt.state.backup.stop_on_error);
}

#[test]
fn backup_restore_blocks_read_only_connections() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.update(|s, _| s.open_backup_dialog(nullpunkt_app::backup::BackupDialogTab::Restore));
    rt.frame(DT);
    assert!(rt.find("backup-panel-restore").is_some());
    assert!(rt.find("backup-restore-readonly").is_some());
    assert!(rt.find("backup-pick-restore-file").is_none());
    let disabled = rt.state.backup_read_only_blocked();
    assert!(disabled);
}

#[test]
fn backup_dialog_shows_progress_events_and_cancel_requests_job_cancellation() {
    let mut state = test_support::demo_state();
    make_demo_read_write(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.update(|s, _| s.open_backup_dialog(nullpunkt_app::backup::BackupDialogTab::Restore));
    rt.frame(DT);

    let picked = PickedFile {
        token: Uuid::from_u128(0x77),
        file_name: "backup.dump".into(),
        format: BackupFormat::Custom,
        size_bytes: Some(2_345_678),
        compressed: false,
    };
    let job_id = Uuid::from_u128(0x4242);
    let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
    rt.state
        .core
        .backup
        .register_job(job_id, cancel_tx)
        .unwrap();
    rt.update(|s, _| {
        s.backup.phase = JobPhase::Running {
            kind: JobKind::Restore,
            picked: picked.clone(),
        };
    });
    rt.state.backup_bridge.push(BackupEvent::Started { job_id });
    rt.state.backup_bridge.push(BackupEvent::Log {
        line: "pg_restore: connecting to database".into(),
    });
    rt.state.backup_bridge.push(BackupEvent::Log {
        line: "pg_restore: creating TABLE public.orders".into(),
    });
    rt.frame(DT);
    settle(&mut rt, 2);

    assert_eq!(rt.state.backup.job_id, Some(job_id));
    assert_eq!(rt.state.backup.logs.len(), 2);
    assert!(rt.find("backup-running").is_some());
    assert!(rt.find("backup-log").is_some());
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|t| t.contains("Restoring backup.dump")));
    assert!(
        texts
            .iter()
            .any(|t| t == "pg_restore: connecting to database")
    );
    assert!(texts.iter().any(|t| t.contains("Log (2 lines")));
    // The dialog cannot be closed by Escape while a job runs.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::Backup));

    // Cancel kills the job through app_core; the running view stays until the
    // cancelled result arrives.
    rt.click("backup-cancel");
    rt.frame(DT);
    assert!(rt.find("backup-cancel").is_some());
    let cancelled = cancel_rx.try_recv();
    assert!(matches!(cancelled, Ok(())));
    assert!(rt.state.backup.cancel_error.is_none());

    // Cancellation result is reported neutrally (no error view).
    rt.update(|s, _| {
        s.backup_apply_job_outcome(BackupJobOutcome {
            kind: JobKind::Restore,
            picked: picked.clone(),
            session_id: Some(test_support::demo_session_id()),
            result: Err(CommandError::from(DbError::Cancelled)),
        });
    });
    rt.frame(DT);
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|t| t == "Restore cancelled."));
    assert!(!texts.iter().any(|t| t == "Restore failed"));
    assert!(rt.find("backup-cancelled").is_some());
    // Close is available again after the job ends.
    rt.click("backup-close");
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::Backup));
}

#[test]
fn backup_restore_confirms_before_running_and_shows_success() {
    let mut state = test_support::demo_state();
    make_demo_read_write(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.update(|s, _| s.open_backup_dialog(nullpunkt_app::backup::BackupDialogTab::Restore));
    rt.frame(DT);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("backup.dump");
    std::fs::write(&path, b"PGDMP\x01\x02rest").unwrap();
    let mut picked = app_core::backup::register_restore(&rt.state.core, path).unwrap();
    picked.size_bytes = Some(2_345_678);
    assert_eq!(picked.file_name, "backup.dump");
    rt.update(|s, _| {
        s.backup.restore_picked = Some(picked.clone());
        s.backup.clean = true;
    });
    rt.frame(DT);
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|t| t == "backup.dump"));
    assert!(texts.iter().any(|t| t.contains("Custom (.dump)")));
    assert!(texts.iter().any(|t| t.contains("2.2 MB")));

    // Requesting restore opens the danger confirmation without starting.
    rt.click("backup-restore-submit");
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::BackupRestoreConfirm));
    assert!(rt.find("backup-restore-confirm-body").is_some());
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Data in database nullpunkt on localhost may be overwritten."))
    );
    assert!(rt.state.backup.phase.idle());

    // Cancel closes the confirmation, restore stays idle.
    rt.click("backup-restore-confirm-cancel");
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::BackupRestoreConfirm));
    assert!(rt.state.backup.phase.idle());

    // Confirming starts the restore (the real job runs asynchronously; with
    // no pg_restore on PATH it fails fast, which is still a non-idle phase).
    rt.click("backup-restore-submit");
    rt.frame(DT);
    rt.click("backup-restore-confirm-ok");
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::BackupRestoreConfirm));
    assert!(!rt.state.backup.phase.idle());
    for _ in 0..100 {
        rt.frame(DT);
        if !rt.state.backup.phase.running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    // Drive the success view deterministically.
    rt.update(|s, _| {
        s.backup_apply_job_outcome(BackupJobOutcome {
            kind: JobKind::Restore,
            picked: picked.clone(),
            session_id: Some(test_support::demo_session_id()),
            result: Ok(JobResult::Restore(RestoreResult {
                path: r"C:\Users\demo\Documents\backup.dump".into(),
                duration_ms: 240,
                warnings: vec!["minor warning".into()],
            })),
        });
    });
    rt.frame(DT);
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|t| t == "Restore complete"));
    assert!(texts.iter().any(|t| t == "1 warning"));
    assert!(texts.iter().any(|t| t == "minor warning"));

    // Backup success formatting (bytes, duration, warnings).
    rt.update(|s, _| {
        s.backup.phase = JobPhase::Success {
            kind: JobKind::Backup,
            picked: PickedFile {
                token: Uuid::nil(),
                file_name: "appdb_20260101_1200.dump".into(),
                format: BackupFormat::Custom,
                size_bytes: None,
                compressed: false,
            },
            result: JobResult::Backup(BackupResult {
                path: r"C:\Users\demo\Documents\appdb_20260101_1200.dump".into(),
                bytes: 2_345_678,
                duration_ms: 1500,
                warnings: vec!["minor warning".into()],
            }),
        };
    });
    rt.frame(DT);
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|t| t == "Backup complete"));
    assert!(texts.iter().any(|t| t == "2.2 MB"));
    assert!(texts.iter().any(|t| t == "1500 ms"));
    assert!(texts.iter().any(|t| t == "1 warning"));
}

#[test]
fn backup_restore_detects_plain_sql_and_disables_clean_and_no_owner() {
    let mut state = test_support::demo_state();
    make_demo_read_write(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.update(|s, _| s.open_backup_dialog(nullpunkt_app::backup::BackupDialogTab::Restore));
    rt.frame(DT);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql");
    std::fs::write(&path, b"-- sql dump\nSELECT 1;\n").unwrap();
    let mut picked = app_core::backup::register_restore(&rt.state.core, path).unwrap();
    picked.size_bytes = Some(1024);
    rt.update(|s, _| {
        s.backup.restore_picked = Some(picked);
    });
    rt.frame(DT);
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|t| t == "dump.sql"));
    assert!(texts.iter().any(|t| t == "Plain SQL (.sql)"));
    assert!(texts.iter().any(|t| t == "1 KB"));
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Clean and No owner apply to custom, tar and directory backups"))
    );
    // Restore is enabled with psql present in the deterministic tool status.
    assert!(rt.find("backup-restore-submit").is_some());
    assert!(rt.state.backup.tools_status.is_some());
    assert!(rt.state.backup.stop_on_error);
}

// ---------------------------------------------------------------------------
// Fatal startup panel
// ---------------------------------------------------------------------------

#[test]
fn fatal_startup_error_renders_panel() {
    let mut state = test_support::demo_state();
    state.fatal_error =
        Some("config directory C:\\nowhere is not writable: access denied".to_string());
    let mut rt = runtime(state);
    rt.frame(0.0);
    assert!(rt.find("fatal-error").is_some());
    assert!(rt.find("fatal-error-title").is_some());
    assert!(rt.find("fatal-error-message").is_some());
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|t| t == "Nullpunkt failed to start"));
    assert!(
        texts
            .iter()
            .any(|t| t.contains("is not writable: access denied"))
    );
    assert!(rt.find("shell").is_none());
}
