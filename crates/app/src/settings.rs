//! Settings dialog state, form validation and async actions.
//!
//! Ports the behavior of `SettingsDialog.tsx`, `McpSettings.tsx`,
//! `BackupToolsSettings.tsx`, `settingsStore.ts`, `themeStore.ts` (theme
//! selection) and `lib/limits.ts` validation over the native Rune UI. The
//! backend query limits live in memory and are re-applied on start from
//! `ui.json` (`settings_get` / `settings_set`).

use crate::i18n::{self, EN, I18N, Language, localize_error};
use std::sync::Arc;
use std::time::Duration;

#[cfg(debug_assertions)]
use app_core::debug_seed::{
    SEED_DEFAULT_SCHEMA, SEED_MAX_ROWS, SeedOptions, SeedResult, supports_seed,
    validate_seed_options, validate_seed_options_for_kind,
};
use app_core::dto::{BackupToolsStatus, McpClientSetup, McpStatus};
use app_core::error::CommandError;
use app_core::mcp::AppDispatch;
use app_core::service;
use db_core::QueryLimits;
use rune::{TextEdit, Tx, WakeKey};
#[cfg(debug_assertions)]
use rune_kit::SelectState;
use uuid::Uuid;

use crate::bridge;
use crate::limits::{DEFAULT_LIMITS, HARD_MAX_ROWS, MAX_CELL_CHARS_LIMIT};
use crate::manager::DisplayError;
use crate::state::{AppState, DialogId};
use crate::theme::ThemeMode;

pub const MAX_SESSION_TIMEOUT_MS: u64 = 86_400_000;
/// Client selected by default in the Settings → MCP setup selector.
pub const DEFAULT_MCP_SETUP_CLIENT: &str = "claude-code";
/// JavaScript's `Number.MAX_SAFE_INTEGER` (the web dialog's whole-number cap).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Client setup entries shown in Settings → MCP. Statuses that only carry the
/// legacy `config_snippet` fall back to a single Claude Desktop entry.
pub fn resolve_mcp_setups(status: &McpStatus) -> Vec<McpClientSetup> {
    if !status.client_setups.is_empty() {
        return status.client_setups.clone();
    }
    if status.config_snippet.is_empty() {
        return Vec::new();
    }
    vec![McpClientSetup {
        id: "claude-desktop".to_string(),
        name: "Claude Desktop".to_string(),
        hint: "Add this Nullpunkt server entry to claude_desktop_config.json, then restart Claude Desktop.".to_string(),
        snippet: status.config_snippet.clone(),
    }]
}

/// The catalog key of a client's setup hint (`app_core::mcp::client_setups`).
fn mcp_hint_key(client_id: &str) -> Option<rune_i18n::Key> {
    Some(match client_id {
        "claude-code" => tkey!("settings.mcp.hint.claude_code"),
        "codex" => tkey!("settings.mcp.hint.codex"),
        "grok-build" => tkey!("settings.mcp.hint.grok_build"),
        "opencode" => tkey!("settings.mcp.hint.opencode"),
        "claude-desktop" => tkey!("settings.mcp.hint.claude_desktop"),
        _ => return None,
    })
}

/// The setup hint of an MCP client in the current language.
pub fn mcp_client_hint(setup: &McpClientSetup) -> String {
    mcp_client_hint_in(I18N.locale(), setup)
}

/// [`mcp_client_hint`] in `locale`; English and unknown clients keep the
/// original text.
pub fn mcp_client_hint_in(locale: usize, setup: &McpClientSetup) -> String {
    let Some(key) = mcp_hint_key(&setup.id).filter(|_| locale != EN) else {
        return setup.hint.clone();
    };
    // The shorter hint of the `config_snippet` fallback in
    // `resolve_mcp_setups`.
    let short = tkey!("settings.mcp.hint.claude_desktop_short");
    let key = if setup.hint == I18N.text_in(EN, short) {
        short
    } else {
        key
    };
    I18N.text_in(locale, key).to_owned()
}

/// Default `orders` row count for the debug seed form.
#[cfg(debug_assertions)]
pub const DEBUG_SEED_DEFAULT_ROWS: u32 = 1_000;
/// Row-count preset buttons in the debug seed form: `(label, rows)`.
#[cfg(debug_assertions)]
pub const DEBUG_SEED_PRESETS: [(&str, u32); 4] = [
    ("1k", 1_000),
    ("10k", 10_000),
    ("100k", 100_000),
    ("1M", 1_000_000),
];

static NEXT_SETTINGS_WAKE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_wake() -> WakeKey {
    WakeKey::new(NEXT_SETTINGS_WAKE.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// Left navigation sections of the settings dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsSection {
    #[default]
    Appearance,
    QueryLimits,
    Grid,
    Mcp,
    BackupTools,
    #[cfg(debug_assertions)]
    Debug,
}

impl SettingsSection {
    #[cfg(debug_assertions)]
    pub const ALL: [SettingsSection; 6] = [
        SettingsSection::Appearance,
        SettingsSection::QueryLimits,
        SettingsSection::Grid,
        SettingsSection::Mcp,
        SettingsSection::BackupTools,
        SettingsSection::Debug,
    ];

    #[cfg(not(debug_assertions))]
    pub const ALL: [SettingsSection; 5] = [
        SettingsSection::Appearance,
        SettingsSection::QueryLimits,
        SettingsSection::Grid,
        SettingsSection::Mcp,
        SettingsSection::BackupTools,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SettingsSection::Appearance => t!("settings.section.appearance"),
            SettingsSection::QueryLimits => t!("settings.section.query"),
            SettingsSection::Grid => t!("settings.section.grid"),
            SettingsSection::Mcp => "MCP",
            SettingsSection::BackupTools => t!("settings.section.backup_tools"),
            #[cfg(debug_assertions)]
            SettingsSection::Debug => t!("settings.section.debug"),
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "appearance",
            SettingsSection::QueryLimits => "query",
            SettingsSection::Grid => "grid",
            SettingsSection::Mcp => "mcp",
            SettingsSection::BackupTools => "backup-tools",
            #[cfg(debug_assertions)]
            SettingsSection::Debug => "debug",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolsBusy {
    Pick,
    Reset,
}

impl ToolsBusy {
    pub fn label(self) -> &'static str {
        match self {
            ToolsBusy::Pick => "pick",
            ToolsBusy::Reset => "reset",
        }
    }
}

/// Outcome of one `settings_set` + optional `session_set_statement_timeout`
/// save round-trip. Limits may be saved while the timeout update fails; the
/// dialog surfaces the timeout error and does not mark the form as saved.
pub struct SettingsSaveOutcome {
    pub limits: QueryLimits,
    pub session_id: Option<Uuid>,
    pub timeout_ms: Option<u64>,
    pub timeout_result: Result<(), CommandError>,
}

/// Settings dialog state.
pub struct SettingsState {
    pub section: SettingsSection,
    pub limits_loading: bool,
    pub limits: QueryLimits,
    pub max_rows: TextEdit,
    pub max_cell_chars: TextEdit,
    pub timeout_ms: TextEdit,
    /// Session the timeout field was initialized for.
    pub timeout_session: Option<Uuid>,
    pub saving: bool,
    pub saved: bool,
    pub form_error: Option<String>,
    pub backend_error: Option<DisplayError>,

    // MCP section
    pub mcp_busy: bool,
    pub mcp_error: Option<DisplayError>,
    pub mcp_activity_loading: bool,
    /// `McpClientSetup.id` currently selected in the setup client selector.
    pub mcp_setup_client: String,
    pub mcp_snippet_copied: bool,
    pub mcp_snippet_copied_until: Option<f64>,
    pub mcp_snippet_wake: WakeKey,

    // Backup tools section
    pub tools_status: Option<BackupToolsStatus>,
    pub tools_loading: bool,
    pub tools_busy: Option<ToolsBusy>,
    pub tools_error: Option<DisplayError>,

    // Debug section (debug builds only)
    #[cfg(debug_assertions)]
    pub debug_profile_id: Option<Uuid>,
    #[cfg(debug_assertions)]
    pub debug_profile_select: SelectState,
    #[cfg(debug_assertions)]
    pub debug_schema: TextEdit,
    #[cfg(debug_assertions)]
    pub debug_rows: TextEdit,
    #[cfg(debug_assertions)]
    pub debug_drop: bool,
    #[cfg(debug_assertions)]
    pub debug_seeding: bool,
    #[cfg(debug_assertions)]
    pub debug_pending: Option<SeedOptions>,
    #[cfg(debug_assertions)]
    pub debug_form_error: Option<String>,
    #[cfg(debug_assertions)]
    pub debug_error: Option<DisplayError>,
    #[cfg(debug_assertions)]
    pub debug_result: Option<SeedResult>,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            section: SettingsSection::default(),
            limits_loading: false,
            limits: DEFAULT_LIMITS,
            max_rows: text_edit(&DEFAULT_LIMITS.max_rows.to_string()),
            max_cell_chars: text_edit(&DEFAULT_LIMITS.max_cell_chars.to_string()),
            timeout_ms: text_edit("30000"),
            timeout_session: None,
            saving: false,
            saved: false,
            form_error: None,
            backend_error: None,
            mcp_busy: false,
            mcp_error: None,
            mcp_activity_loading: false,
            mcp_setup_client: DEFAULT_MCP_SETUP_CLIENT.to_string(),
            mcp_snippet_copied: false,
            mcp_snippet_copied_until: None,
            mcp_snippet_wake: next_wake(),
            tools_status: None,
            tools_loading: false,
            tools_busy: None,
            tools_error: None,
            #[cfg(debug_assertions)]
            debug_profile_id: None,
            #[cfg(debug_assertions)]
            debug_profile_select: SelectState::default(),
            #[cfg(debug_assertions)]
            debug_schema: text_edit(SEED_DEFAULT_SCHEMA),
            #[cfg(debug_assertions)]
            debug_rows: text_edit(&DEBUG_SEED_DEFAULT_ROWS.to_string()),
            #[cfg(debug_assertions)]
            debug_drop: false,
            #[cfg(debug_assertions)]
            debug_seeding: false,
            #[cfg(debug_assertions)]
            debug_pending: None,
            #[cfg(debug_assertions)]
            debug_form_error: None,
            #[cfg(debug_assertions)]
            debug_error: None,
            #[cfg(debug_assertions)]
            debug_result: None,
        }
    }
}

fn text_edit(value: &str) -> TextEdit {
    let mut edit = TextEdit::default();
    edit.replace_text(value);
    edit
}

/// Parse a whole non-negative number (port of `parseWholeNumber`).
pub fn parse_whole_number(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let value = trimmed.parse::<u64>().ok()?;
    (value <= MAX_SAFE_INTEGER).then_some(value)
}

/// Validate the query limits form fields, returning the backend request or
/// the exact inline error message shown by the web dialog.
pub fn validate_limits(
    max_rows: &str,
    max_cell_chars: &str,
    has_session: bool,
    timeout_ms: &str,
) -> Result<(QueryLimits, Option<u64>), String> {
    let rows_value = parse_whole_number(max_rows);
    if rows_value.is_none_or(|value| value < 1 || value > HARD_MAX_ROWS as u64) {
        return Err(tf!(
            "settings.error.max_rows",
            max = crate::tokens::format_integer(HARD_MAX_ROWS as i64)
        ));
    }
    let chars_value = parse_whole_number(max_cell_chars);
    if chars_value.is_none_or(|value| value < 1 || value > MAX_CELL_CHARS_LIMIT as u64) {
        return Err(tf!(
            "settings.error.max_cell_chars",
            max = crate::tokens::format_integer(MAX_CELL_CHARS_LIMIT as i64)
        ));
    }
    let mut timeout_value = None;
    if has_session {
        let Some(value) = parse_whole_number(timeout_ms) else {
            return Err(t!("settings.error.timeout_number").into());
        };
        if value > MAX_SESSION_TIMEOUT_MS {
            return Err(tf!(
                "settings.error.timeout_max",
                max = crate::tokens::format_integer(MAX_SESSION_TIMEOUT_MS as i64)
            ));
        }
        timeout_value = Some(value);
    }
    Ok((
        QueryLimits {
            max_rows: rows_value.unwrap_or(DEFAULT_LIMITS.max_rows as u64) as usize,
            max_cell_chars: chars_value.unwrap_or(DEFAULT_LIMITS.max_cell_chars as u64) as usize,
        },
        timeout_value,
    ))
}

/// Validate the debug seed form fields, returning the backend request or the
/// inline error message for the form.
#[cfg(debug_assertions)]
pub fn validate_seed_form(schema: &str, rows: &str, drop: bool) -> Result<SeedOptions, String> {
    let max_rows = crate::tokens::format_integer(SEED_MAX_ROWS as i64);
    let Some(parsed_rows) = parse_whole_number(rows) else {
        return Err(tf!("settings.error.seed_rows", max = max_rows));
    };
    let rows_u32 =
        u32::try_from(parsed_rows).map_err(|_| tf!("settings.error.seed_rows", max = max_rows))?;
    let options = SeedOptions {
        schema: schema.trim().to_string(),
        rows: rows_u32,
        drop,
    };
    validate_seed_options(&options).map_err(|err| localize_error(&err.to_string()).into_owned())?;
    Ok(options)
}

impl AppState {
    // -----------------------------------------------------------------------
    // Dialog lifecycle
    // -----------------------------------------------------------------------

    pub fn open_settings(&mut self, section: Option<SettingsSection>) {
        if let Some(section) = section {
            self.settings.section = section;
        }
        self.dialogs.open(DialogId::Settings);
        if self.mcp_ui.status.is_none() {
            self.mcp_ui.status = Some(self.mcp.status());
        }
        self.sync_settings_timeout_field(true);
        self.refresh_settings_limits();
        self.load_backup_tools();
        #[cfg(debug_assertions)]
        self.sync_debug_seed_profile();
    }

    pub fn close_settings(&mut self) {
        self.dialogs.close(DialogId::Settings);
        self.dialogs.close(DialogId::McpEnableConfirm);
        #[cfg(debug_assertions)]
        {
            self.dialogs.close(DialogId::DebugSeedConfirm);
            self.settings.debug_pending = None;
        }
    }

    pub fn set_settings_section(&mut self, section: SettingsSection) {
        self.settings.section = section;
        if section == SettingsSection::BackupTools && self.settings.tools_status.is_none() {
            self.load_backup_tools();
        }
        #[cfg(debug_assertions)]
        if section == SettingsSection::Debug {
            self.sync_debug_seed_profile();
        }
    }

    /// Refresh the query-limits fields from the backend (`settings_get`).
    pub fn refresh_settings_limits(&mut self) {
        self.settings.limits_loading = true;
        self.settings.backend_error = None;
        let core = Arc::clone(&self.core);
        bridge::run_latest(&self.settings_get_task, core, move |core| async move {
            service::settings_get(&core).await
        });
    }

    fn sync_settings_timeout_field(&mut self, force: bool) {
        let active = self.conn.active();
        let session_id = active.map(|session| session.session_id);
        if !force && self.settings.timeout_session == session_id {
            return;
        }
        self.settings.timeout_session = session_id;
        let value = match active {
            Some(session) => self
                .conn
                .session_timeouts
                .get(&session.session_id)
                .copied()
                .or_else(|| {
                    self.conn
                        .profile(session.profile_id)
                        .map(|profile| profile.statement_timeout_ms)
                })
                .unwrap_or(30_000),
            None => 30_000,
        };
        self.settings.timeout_ms.replace_text(value.to_string());
    }

    // -----------------------------------------------------------------------
    // Appearance and grid toggles
    // -----------------------------------------------------------------------

    pub fn settings_set_theme(&mut self, mode: ThemeMode, tx: &mut Tx) {
        self.set_theme(mode, tx);
    }

    /// Save the language choice and apply it at once.
    pub fn settings_set_language(&mut self, language: Language, tx: &mut Tx) {
        if self.prefs.language == language {
            return;
        }
        self.prefs.language = language;
        self.persist_prefs();
        i18n::apply_language(language);
        self.tabs.retitle_defaults(I18N.locale());
        tx.instant();
    }

    pub fn settings_set_color_booleans(&mut self, value: bool, tx: &mut Tx) {
        self.data_set_color_booleans(value);
        tx.instant();
    }

    pub fn settings_set_sidebar_show_rows(&mut self, value: bool, tx: &mut Tx) {
        if self.prefs.sidebar_show_rows == value {
            return;
        }
        self.prefs.sidebar_show_rows = value;
        self.persist_prefs();
        tx.instant();
    }

    pub fn settings_set_sidebar_show_size(&mut self, value: bool, tx: &mut Tx) {
        if self.prefs.sidebar_show_size == value {
            return;
        }
        self.prefs.sidebar_show_size = value;
        self.persist_prefs();
        tx.instant();
    }

    pub fn settings_set_restore_session(&mut self, value: bool, tx: &mut Tx) {
        if self.prefs.restore_session == value {
            return;
        }
        self.prefs.restore_session = value;
        if !value {
            self.cancel_restore_pending();
        }
        self.persist_prefs();
        tx.instant();
    }

    pub fn settings_set_boolean_toggles(&mut self, value: bool, tx: &mut Tx) {
        self.data_set_boolean_toggles(value);
        tx.instant();
    }

    pub fn settings_set_auto_paginate(&mut self, value: bool, tx: &mut Tx) {
        self.data_set_auto_paginate(value);
        tx.instant();
    }

    pub fn settings_set_grid_lines(&mut self, value: bool, tx: &mut Tx) {
        self.data_set_grid_lines(value);
        tx.instant();
    }

    pub fn settings_reset_limits_fields(&mut self) {
        self.settings
            .max_rows
            .replace_text(DEFAULT_LIMITS.max_rows.to_string());
        self.settings
            .max_cell_chars
            .replace_text(DEFAULT_LIMITS.max_cell_chars.to_string());
        self.settings.form_error = None;
        self.settings.saved = false;
    }

    pub fn settings_clear_form_status(&mut self) {
        self.settings.saved = false;
        self.settings.form_error = None;
    }

    /// Validate and save query limits plus the active session's statement
    /// timeout.
    pub fn settings_save(&mut self) {
        if self.settings.saving || self.settings.limits_loading {
            return;
        }
        self.settings.saved = false;
        self.settings.backend_error = None;
        let session = self.conn.active().cloned();
        let timeout_value = self
            .conn
            .active_session
            .map(|_| self.settings.timeout_ms.text.clone());
        let (limits, timeout_ms) = match validate_limits(
            &self.settings.max_rows.text,
            &self.settings.max_cell_chars.text,
            session.is_some(),
            timeout_value.as_deref().unwrap_or(""),
        ) {
            Ok(values) => values,
            Err(message) => {
                self.settings.form_error = Some(message);
                return;
            }
        };
        self.settings.form_error = None;
        self.settings.saving = true;
        let core = Arc::clone(&self.core);
        let session_id = session.map(|session| session.session_id);
        bridge::run_latest(
            &self.settings_save_task,
            (core, session_id, timeout_ms),
            move |(core, session_id, timeout_ms)| async move {
                let limits = service::settings_set(&core, limits).await;
                let mut timeout_result = Ok(());
                if let Some(session_id) = session_id
                    && let Some(ms) = timeout_ms
                {
                    timeout_result =
                        service::session_set_statement_timeout(&core, session_id, ms).await;
                }
                SettingsSaveOutcome {
                    limits,
                    session_id,
                    timeout_ms,
                    timeout_result,
                }
            },
        );
    }

    // -----------------------------------------------------------------------
    // MCP settings
    // -----------------------------------------------------------------------

    /// The enable switch asks for confirmation before starting the endpoint.
    pub fn mcp_toggle_requested(&mut self) {
        if self.settings.mcp_busy {
            return;
        }
        if self.mcp_ui.enabled() {
            self.mcp_set_enabled(false);
        } else {
            self.dialogs.open(DialogId::McpEnableConfirm);
        }
    }

    pub fn mcp_confirm_enable_cancelled(&mut self) {
        self.dialogs.close(DialogId::McpEnableConfirm);
    }

    pub fn mcp_confirm_enable_accepted(&mut self) {
        self.dialogs.close(DialogId::McpEnableConfirm);
        self.mcp_set_enabled(true);
    }

    pub fn mcp_set_enabled(&mut self, enabled: bool) {
        if self.settings.mcp_busy {
            return;
        }
        self.settings.mcp_busy = true;
        self.settings.mcp_error = None;
        let core = Arc::clone(&self.core);
        let mcp = self.mcp.clone();
        bridge::run_latest(&self.mcp_action_task, enabled, move |enabled| async move {
            let dispatch = AppDispatch::new(core, mcp.clone());
            mcp.set_enabled(dispatch, enabled)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        });
    }

    pub fn mcp_set_profile_exposed(&mut self, profile_id: Uuid, exposed: bool) {
        if self.settings.mcp_busy {
            return;
        }
        self.settings.mcp_busy = true;
        self.settings.mcp_error = None;
        let mcp = self.mcp.clone();
        bridge::run_latest(
            &self.mcp_action_task,
            (profile_id, exposed),
            move |(profile_id, exposed)| async move {
                mcp.set_profile_exposed(profile_id, exposed)
                    .await
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            },
        );
    }

    pub fn mcp_disconnect_clients(&mut self) {
        if self.settings.mcp_busy {
            return;
        }
        self.settings.mcp_busy = true;
        self.settings.mcp_error = None;
        let mcp = self.mcp.clone();
        bridge::run_latest(&self.mcp_action_task, (), move |()| async move {
            mcp.disconnect_clients()
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        });
    }

    pub fn mcp_refresh_activity(&mut self) {
        if self.settings.mcp_activity_loading {
            return;
        }
        self.settings.mcp_activity_loading = true;
        self.settings.mcp_error = None;
        let mcp = self.mcp.clone();
        bridge::run_latest_sync(&self.mcp_activity_task, mcp, |mcp| mcp.activity());
    }

    /// Switch the setup snippet to another MCP client and clear any "Copied"
    /// notice.
    pub fn mcp_select_setup_client(&mut self, id: &str, tx: &mut Tx) {
        if self.settings.mcp_setup_client == id {
            return;
        }
        self.settings.mcp_setup_client = id.to_string();
        self.settings.mcp_snippet_copied = false;
        self.settings.mcp_snippet_copied_until = None;
        tx.instant();
    }

    /// Setup entry for the selected client, falling back to the first entry.
    pub fn selected_mcp_setup(&self) -> Option<McpClientSetup> {
        let status = self.mcp_ui.status.as_ref()?;
        let setups = resolve_mcp_setups(status);
        setups
            .iter()
            .find(|setup| setup.id == self.settings.mcp_setup_client)
            .or_else(|| setups.first())
            .cloned()
    }

    pub fn mcp_copy_config_snippet(&mut self, tx: &mut Tx) {
        let snippet = self
            .selected_mcp_setup()
            .map(|setup| setup.snippet)
            .filter(|snippet| !snippet.is_empty())
            .or_else(|| {
                let snippet = self.mcp.status().config_snippet;
                (!snippet.is_empty()).then_some(snippet)
            });
        let Some(snippet) = snippet else {
            return;
        };
        tx.copy(snippet);
        self.settings.mcp_snippet_copied = true;
        self.settings.mcp_snippet_copied_until = Some(tx.clock() + 1.5);
        tx.wake_after_key(self.settings.mcp_snippet_wake, Duration::from_millis(1500));
        tx.instant();
    }

    // -----------------------------------------------------------------------
    // Backup tools settings
    // -----------------------------------------------------------------------

    pub fn load_backup_tools(&mut self) {
        if self.settings.tools_loading {
            return;
        }
        if self.demo_mode {
            if self.settings.tools_status.is_none() {
                self.settings.tools_status = Some(crate::test_support::demo_tools_status());
            }
            self.settings.tools_loading = false;
            return;
        }
        self.settings.tools_loading = true;
        self.settings.tools_error = None;
        let core = Arc::clone(&self.core);
        bridge::run_latest(
            &self.settings_tools_load_task,
            core,
            move |core| async move { app_core::backup::tools_status(&core).await },
        );
    }

    pub fn backup_tools_pick_dir(&mut self, tx: &mut Tx) {
        if self.settings.tools_busy.is_some() {
            return;
        }
        let options = rune::FileDialogOptions {
            title: t!("settings.tools.dialog_title").into(),
            confirm_label: Some(t!("settings.tools.dialog_confirm").into()),
            ..Default::default()
        };
        tx.open_folder(options, |s: &mut AppState, result, _tx| match result {
            Ok(Some(path)) => {
                s.settings.tools_busy = Some(ToolsBusy::Pick);
                s.settings.tools_error = None;
                let core = Arc::clone(&s.core);
                bridge::run_latest(
                    &s.settings_tools_action_task,
                    (core, path),
                    move |(core, path)| async move {
                        app_core::backup::set_tools_dir(&core, path).await
                    },
                );
            }
            Ok(None) => {}
            Err(err) => {
                s.settings.tools_error = Some(DisplayError::from_message(tf!(
                    "settings.tools.dialog_failed",
                    cause = err
                )));
            }
        });
    }

    pub fn backup_tools_reset_dir(&mut self) {
        if self.settings.tools_busy.is_some() {
            return;
        }
        self.settings.tools_busy = Some(ToolsBusy::Reset);
        self.settings.tools_error = None;
        let core = Arc::clone(&self.core);
        bridge::run_latest(
            &self.settings_tools_action_task,
            core,
            move |core| async move { app_core::backup::reset_tools_dir(&core).await },
        );
    }

    // -----------------------------------------------------------------------
    // Debug tools (debug builds only)
    // -----------------------------------------------------------------------

    /// Default the debug seed connection to the active session's profile.
    #[cfg(debug_assertions)]
    fn sync_debug_seed_profile(&mut self) {
        let selection_valid = self
            .settings
            .debug_profile_id
            .is_some_and(|id| self.conn.profiles.iter().any(|profile| profile.id == id));
        if selection_valid {
            return;
        }
        let active_profile = self.conn.active().map(|session| session.profile_id);
        self.settings.debug_profile_id =
            active_profile.filter(|id| self.conn.profiles.iter().any(|profile| profile.id == *id));
    }

    #[cfg(debug_assertions)]
    pub fn debug_seed_select_profile(&mut self, id: &str) {
        self.settings.debug_profile_id = Uuid::parse_str(id).ok();
        self.settings.debug_form_error = None;
        self.settings.debug_error = None;
    }

    #[cfg(debug_assertions)]
    pub fn debug_seed_set_preset(&mut self, rows: u32) {
        self.settings.debug_rows.replace_text(rows.to_string());
        self.settings.debug_form_error = None;
    }

    #[cfg(debug_assertions)]
    pub fn debug_seed_toggle_drop(&mut self) {
        self.settings.debug_drop = !self.settings.debug_drop;
        self.settings.debug_form_error = None;
    }

    #[cfg(debug_assertions)]
    pub fn debug_seed_clear_status(&mut self) {
        self.settings.debug_form_error = None;
        self.settings.debug_error = None;
    }

    /// Validate the form and open the write confirmation dialog.
    #[cfg(debug_assertions)]
    pub fn debug_seed_request(&mut self) {
        if self.settings.debug_seeding {
            return;
        }
        self.settings.debug_form_error = None;
        self.settings.debug_error = None;
        let Some(profile_id) = self.settings.debug_profile_id else {
            self.settings.debug_form_error = Some(t!("settings.error.choose_connection").into());
            return;
        };
        let Some(profile) = self.conn.profile(profile_id) else {
            self.settings.debug_form_error = Some(t!("settings.error.choose_connection").into());
            return;
        };
        if profile.read_only {
            self.settings.debug_form_error = Some(t!("settings.debug.read_only_blocked").into());
            return;
        }
        if !supports_seed(profile.kind) {
            self.settings.debug_form_error = Some(tf!(
                "settings.debug.unsupported_kind",
                kind = profile.kind.label()
            ));
            return;
        }
        let options = match validate_seed_form(
            &self.settings.debug_schema.text,
            &self.settings.debug_rows.text,
            self.settings.debug_drop,
        ) {
            Ok(options) => options,
            Err(message) => {
                self.settings.debug_form_error = Some(message);
                return;
            }
        };
        if let Err(err) = validate_seed_options_for_kind(profile.kind, &options) {
            self.settings.debug_form_error = Some(localize_error(&err.to_string()).into_owned());
            return;
        }
        self.settings.debug_pending = Some(options);
        self.dialogs.open(DialogId::DebugSeedConfirm);
    }

    #[cfg(debug_assertions)]
    pub fn debug_seed_confirm_cancelled(&mut self) {
        self.dialogs.close(DialogId::DebugSeedConfirm);
        self.settings.debug_pending = None;
    }

    #[cfg(debug_assertions)]
    pub fn debug_seed_confirm_accepted(&mut self) {
        self.dialogs.close(DialogId::DebugSeedConfirm);
        let Some(options) = self.settings.debug_pending.take() else {
            return;
        };
        if self.settings.debug_seeding {
            return;
        }
        let Some(profile_id) = self.settings.debug_profile_id else {
            return;
        };
        self.settings.debug_form_error = None;
        self.settings.debug_error = None;
        self.settings.debug_result = None;
        if self.demo_mode {
            self.settings.debug_result = Some(crate::test_support::demo_seed_result(&options));
            return;
        }
        self.settings.debug_seeding = true;
        let core = Arc::clone(&self.core);
        bridge::run_latest(
            &self.debug_seed_task,
            (core, profile_id, options),
            move |(core, profile_id, options)| async move {
                let result = app_core::debug_seed::seed_test_data(&core, profile_id, options).await;
                (profile_id, result)
            },
        );
    }

    // -----------------------------------------------------------------------
    // Poll
    // -----------------------------------------------------------------------

    pub fn poll_settings(&mut self, now: f64) -> bool {
        let mut changed = false;

        if let Some(result) = self.limits_init_task.take() {
            self.settings.limits = result;
            changed = true;
        }

        if let Some(limits) = self.settings_get_task.take() {
            self.settings.limits_loading = false;
            self.settings.limits = limits;
            self.settings
                .max_rows
                .replace_text(limits.max_rows.to_string());
            self.settings
                .max_cell_chars
                .replace_text(limits.max_cell_chars.to_string());
            changed = true;
        }

        if let Some(outcome) = self.settings_save_task.take() {
            self.settings.saving = false;
            self.settings.limits = outcome.limits;
            self.settings
                .max_rows
                .replace_text(outcome.limits.max_rows.to_string());
            self.settings
                .max_cell_chars
                .replace_text(outcome.limits.max_cell_chars.to_string());
            self.prefs.query_limits = Some(outcome.limits);
            self.persist_prefs();
            if let Some(session_id) = outcome.session_id
                && let Some(ms) = outcome.timeout_ms
            {
                match outcome.timeout_result {
                    Ok(()) => {
                        self.conn.session_timeouts.insert(session_id, ms);
                        self.settings.timeout_ms.replace_text(ms.to_string());
                        self.settings.saved = true;
                    }
                    Err(err) => {
                        self.settings.backend_error = Some(DisplayError::from_command_error(&err));
                    }
                }
            } else {
                self.settings.saved = true;
            }
            changed = true;
        }

        if let Some(result) = self.mcp_action_task.take() {
            self.settings.mcp_busy = false;
            match result {
                Ok(()) => {
                    self.settings.mcp_error = None;
                    self.mcp_ui.status = Some(self.mcp.status());
                }
                Err(err) => {
                    self.settings.mcp_error = Some(DisplayError::from_message(err));
                }
            }
            changed = true;
        }

        if let Some(activity) = self.mcp_activity_task.take() {
            self.settings.mcp_activity_loading = false;
            self.mcp_ui.activity = crate::mcp::sort_activity(&activity)
                .into_iter()
                .take(crate::mcp::MAX_ACTIVITY_ENTRIES)
                .collect();
            changed = true;
        }

        if let Some(result) = self.settings_tools_load_task.take() {
            self.settings.tools_loading = false;
            match result {
                Ok(status) => {
                    self.settings.tools_status = Some(status);
                    self.settings.tools_error = None;
                }
                Err(err) => {
                    self.settings.tools_error = Some(DisplayError::from_command_error(&err));
                }
            }
            changed = true;
        }

        if let Some(result) = self.settings_tools_action_task.take() {
            self.settings.tools_busy = None;
            match result {
                Ok(status) => {
                    self.settings.tools_status = Some(status);
                    self.settings.tools_error = None;
                }
                Err(err) => {
                    self.settings.tools_error = Some(DisplayError::from_command_error(&err));
                }
            }
            changed = true;
        }

        #[cfg(debug_assertions)]
        if let Some((profile_id, result)) = self.debug_seed_task.take() {
            self.settings.debug_seeding = false;
            match result {
                Ok(result) => {
                    self.settings.debug_error = None;
                    self.settings.debug_result = Some(result);
                    if !self.demo_mode {
                        let session_ids: Vec<Uuid> = self
                            .conn
                            .sessions
                            .iter()
                            .filter(|session| session.profile_id == profile_id)
                            .map(|session| session.session_id)
                            .collect();
                        for session_id in session_ids {
                            self.refresh_session(session_id);
                        }
                    }
                }
                Err(err) => {
                    self.settings.debug_result = None;
                    self.settings.debug_error = Some(DisplayError::from_command_error(&err));
                }
            }
            changed = true;
        }

        if let Some(until) = self.settings.mcp_snippet_copied_until
            && now >= until
        {
            self.settings.mcp_snippet_copied_until = None;
            self.settings.mcp_snippet_copied = false;
            changed = true;
        }

        // Keep the statement-timeout field in sync with the active session
        // while the dialog is open.
        if self.dialogs.contains(DialogId::Settings) {
            let active = self.conn.active_session;
            if active != self.settings.timeout_session {
                self.sync_settings_timeout_field(false);
                changed = true;
            }
        }

        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_number_parser_matches_web_rules() {
        assert_eq!(parse_whole_number("500"), Some(500));
        assert_eq!(parse_whole_number(" 42 "), Some(42));
        assert_eq!(parse_whole_number("0"), Some(0));
        assert_eq!(parse_whole_number(""), None);
        assert_eq!(parse_whole_number("-1"), None);
        assert_eq!(parse_whole_number("1.5"), None);
        assert_eq!(parse_whole_number("abc"), None);
        assert_eq!(parse_whole_number("1e3"), None);
        assert_eq!(parse_whole_number("9007199254740992"), None);
    }

    #[test]
    fn limits_validation_reports_exact_messages() {
        assert_eq!(
            validate_limits("500", "10000", false, "").unwrap(),
            (
                QueryLimits {
                    max_rows: 500,
                    max_cell_chars: 10_000
                },
                None
            )
        );
        assert_eq!(
            validate_limits("0", "10000", false, "").unwrap_err(),
            "Max rows must be a whole number between 1 and 100,000."
        );
        assert_eq!(
            validate_limits("500", "1000001", false, "").unwrap_err(),
            "Max cell chars must be a whole number between 1 and 1,000,000."
        );
        assert_eq!(
            validate_limits("500", "10000", true, "abc").unwrap_err(),
            "Statement timeout must be a whole number of milliseconds (0 disables it)."
        );
        assert_eq!(
            validate_limits("500", "10000", true, "86400001").unwrap_err(),
            "Statement timeout must be at most 86,400,000 ms (24 hours)."
        );
        assert_eq!(
            validate_limits("500", "10000", true, "0").unwrap(),
            (
                QueryLimits {
                    max_rows: 500,
                    max_cell_chars: 10_000
                },
                Some(0)
            )
        );
    }

    #[test]
    fn every_client_setup_hint_is_in_the_catalog() {
        let args = ["--mcp".to_string()];
        for setup in app_core::mcp::client_setups("nullpunkt", &args) {
            let key = mcp_hint_key(&setup.id)
                .unwrap_or_else(|| panic!("unmapped MCP client {}", setup.id));
            assert_eq!(I18N.text_in(EN, key), setup.hint, "{}", setup.id);
            assert_eq!(mcp_client_hint_in(EN, &setup), setup.hint);
            assert_eq!(
                mcp_client_hint_in(crate::i18n::DE, &setup),
                I18N.text_in(crate::i18n::DE, key)
            );
        }
    }

    #[test]
    fn unknown_and_fallback_client_hints() {
        let mut setup = McpClientSetup {
            id: "other".to_string(),
            name: "Other".to_string(),
            hint: "Original hint".to_string(),
            snippet: String::new(),
        };
        assert_eq!(mcp_client_hint_in(crate::i18n::DE, &setup), "Original hint");

        let short = tkey!("settings.mcp.hint.claude_desktop_short");
        setup.id = "claude-desktop".to_string();
        setup.hint = I18N.text_in(EN, short).to_string();
        assert_eq!(mcp_client_hint_in(EN, &setup), setup.hint);
        assert_eq!(
            mcp_client_hint_in(crate::i18n::DE, &setup),
            I18N.text_in(crate::i18n::DE, short)
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn seed_presets_and_defaults_match_the_form() {
        assert_eq!(SEED_DEFAULT_SCHEMA, "nullpunkt_test");
        assert_eq!(
            DEBUG_SEED_PRESETS
                .iter()
                .map(|(label, rows)| (*label, *rows))
                .collect::<Vec<_>>(),
            vec![
                ("1k", 1_000),
                ("10k", 10_000),
                ("100k", 100_000),
                ("1M", 1_000_000),
            ]
        );
        let state = SettingsState::default();
        assert_eq!(state.debug_schema.text, SEED_DEFAULT_SCHEMA);
        assert_eq!(state.debug_rows.text, "1000");
        assert!(!state.debug_drop);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn seed_form_validation_parses_rows_and_schema() {
        assert_eq!(
            validate_seed_form(SEED_DEFAULT_SCHEMA, "1000", false).unwrap(),
            SeedOptions {
                schema: "nullpunkt_test".into(),
                rows: 1000,
                drop: false,
            }
        );
        assert!(validate_seed_form("demo", "1", true).unwrap().drop);
        assert!(validate_seed_form("demo", "10000000", false).is_ok());

        for bad in ["", "abc", "-1", "1.5", "1e3", "9007199254740992"] {
            let err = validate_seed_form("demo", bad, false).unwrap_err();
            assert!(
                err.contains("whole number between 1 and 10,000,000"),
                "rows {bad:?}: {err}"
            );
        }
        let err = validate_seed_form("demo", "0", false).unwrap_err();
        assert!(err.contains("rows must be between 1 and 10000000"), "{err}");
        let err = validate_seed_form("demo", "10000001", false).unwrap_err();
        assert!(err.contains("rows must be between 1 and 10000000"), "{err}");
        let err = validate_seed_form("bad-name", "10", false).unwrap_err();
        assert!(err.contains("invalid schema"), "{err}");
        // Schema input is trimmed before validation.
        assert_eq!(
            validate_seed_form("  demo  ", "10", false).unwrap().schema,
            "demo"
        );
    }
}
