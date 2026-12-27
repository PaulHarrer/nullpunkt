//! Small UI preferences persisted in `<config>/ui.json`.
//!
//! Holds the theme mode, the language choice, sidebar width/collapse state, the "show system schemas"
//! toggle, the sidebar row-count/table-size switches, the "reopen last session"
//! switch and the last selected schema per profile in one small JSON file next
//! to `profiles.json`. Missing
//! or unreadable files fall back to defaults; writes are atomic (temp file +
//! rename) and best-effort.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use db_core::QueryLimits;

use crate::i18n::Language;
use crate::theme::ThemeMode;

pub const SIDEBAR_MIN_WIDTH: f32 = 220.0;
pub const SIDEBAR_MAX_WIDTH: f32 = 480.0;
pub const SIDEBAR_DEFAULT_WIDTH: f32 = 280.0;
pub const SQL_SPLIT_MIN: f32 = 0.2;
pub const SQL_SPLIT_MAX: f32 = 0.78;
pub const SQL_SPLIT_DEFAULT: f32 = 0.4;
const UI_FILE_NAME: &str = "ui.json";
const UI_FILE_VERSION: u32 = 1;

fn default_version() -> u32 {
    UI_FILE_VERSION
}

fn default_sidebar_width() -> f32 {
    SIDEBAR_DEFAULT_WIDTH
}

/// Non-sensitive UI preferences. Forward-compatible: unknown fields are ignored,
/// missing fields use their defaults.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UiPrefs {
    pub version: u32,
    pub theme: ThemeMode,
    pub language: Language,
    pub sidebar_width: f32,
    pub sidebar_collapsed: bool,
    pub include_system: bool,
    /// Show the catalog row estimate next to each table in the sidebar.
    pub sidebar_show_rows: bool,
    /// Show the total table size next to each table in the sidebar.
    pub sidebar_show_size: bool,
    /// Reconnect the last open connections and restore their tabs on startup.
    pub restore_session: bool,
    /// Fraction of the SQL tab height used by the editor (port of
    /// `nullpunkt.sqlSplit` stored in localStorage).
    pub sql_split: f32,
    /// Last selected schema per profile id (kept across reconnects).
    pub last_schema_by_profile: BTreeMap<String, String>,
    /// Last saved query limits (re-applied on start with `settings_set`).
    pub query_limits: Option<QueryLimits>,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            version: default_version(),
            theme: ThemeMode::System,
            language: Language::System,
            sidebar_width: default_sidebar_width(),
            sidebar_collapsed: false,
            include_system: false,
            sidebar_show_rows: true,
            sidebar_show_size: false,
            restore_session: true,
            sql_split: SQL_SPLIT_DEFAULT,
            last_schema_by_profile: BTreeMap::new(),
            query_limits: None,
        }
    }
}

pub fn clamp_sidebar_width(width: f32) -> f32 {
    if !width.is_finite() {
        return SIDEBAR_DEFAULT_WIDTH;
    }
    width.round().clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
}

pub fn clamp_sql_split(value: f32) -> f32 {
    if !value.is_finite() {
        return SQL_SPLIT_DEFAULT;
    }
    value.clamp(SQL_SPLIT_MIN, SQL_SPLIT_MAX)
}

impl UiPrefs {
    /// Path of `ui.json` inside `config_dir`.
    pub fn path(config_dir: &Path) -> std::path::PathBuf {
        config_dir.join(UI_FILE_NAME)
    }

    /// Load preferences, falling back to defaults when the file is missing or invalid.
    pub fn load(config_dir: &Path) -> Self {
        let path = Self::path(config_dir);
        match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<UiPrefs>(&text) {
                Ok(mut prefs) => {
                    prefs.version = UI_FILE_VERSION;
                    prefs.sidebar_width = clamp_sidebar_width(prefs.sidebar_width);
                    prefs.sql_split = clamp_sql_split(prefs.sql_split);
                    prefs
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        path = %path.display(),
                        "ignoring invalid ui.json; using default UI preferences"
                    );
                    UiPrefs::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => UiPrefs::default(),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    "could not read ui.json; using default UI preferences"
                );
                UiPrefs::default()
            }
        }
    }

    /// Persist preferences atomically (best-effort: errors are logged, not surfaced).
    pub fn save(&self, config_dir: &Path) {
        let path = Self::path(config_dir);
        if let Err(err) = self.save_inner(&path) {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "failed to persist ui.json"
            );
        }
    }

    fn save_inner(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        json.push('\n');
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_sidebar_toggles_default_to_rows_on_size_off() {
        let empty: UiPrefs = serde_json::from_str("{}").expect("empty prefs");
        assert!(empty.sidebar_show_rows, "rows shown by default");
        assert!(!empty.sidebar_show_size, "size hidden by default");

        let old: UiPrefs =
            serde_json::from_str(r#"{"theme":"dark"}"#).expect("old prefs without toggles");
        assert_eq!(old.theme, ThemeMode::Dark);
        assert!(old.sidebar_show_rows);
        assert!(!old.sidebar_show_size);
    }

    #[test]
    fn restore_session_defaults_on_and_round_trips() {
        let empty: UiPrefs = serde_json::from_str("{}").expect("empty prefs");
        assert!(empty.restore_session, "restore session on by default");

        let old: UiPrefs = serde_json::from_str(r#"{"theme":"dark","sidebarShowRows":false}"#)
            .expect("old prefs without restoreSession");
        assert_eq!(old.theme, ThemeMode::Dark);
        assert!(old.restore_session, "missing field defaults to true");

        let prefs = UiPrefs {
            restore_session: false,
            ..UiPrefs::default()
        };
        let json = serde_json::to_string(&prefs).expect("serialize prefs");
        assert!(json.contains("\"restoreSession\":false"), "json: {json}");
        let back: UiPrefs = serde_json::from_str(&json).expect("deserialize prefs");
        assert!(!back.restore_session);
    }

    #[test]
    fn language_is_lenient_and_round_trips() {
        let empty: UiPrefs = serde_json::from_str("{}").expect("empty prefs");
        assert_eq!(empty.language, Language::System);

        for value in [r#""fr""#, "5", "null"] {
            let json = format!(r#"{{"theme":"dark","language":{value}}}"#);
            let prefs: UiPrefs = serde_json::from_str(&json).expect("unknown language");
            assert_eq!(prefs.language, Language::System, "{value}");
            assert_eq!(prefs.theme, ThemeMode::Dark, "{value}");
        }

        let prefs = UiPrefs {
            language: Language::German,
            ..UiPrefs::default()
        };
        let json = serde_json::to_string(&prefs).expect("serialize prefs");
        assert!(json.contains("\"language\":\"de\""), "json: {json}");
        let back: UiPrefs = serde_json::from_str(&json).expect("deserialize prefs");
        assert_eq!(back.language, Language::German);
    }

    #[test]
    fn sidebar_toggles_round_trip() {
        let prefs = UiPrefs {
            sidebar_show_rows: false,
            sidebar_show_size: true,
            ..UiPrefs::default()
        };
        let json = serde_json::to_string(&prefs).expect("serialize prefs");
        assert!(json.contains("\"sidebarShowRows\":false"), "json: {json}");
        assert!(json.contains("\"sidebarShowSize\":true"), "json: {json}");
        let back: UiPrefs = serde_json::from_str(&json).expect("deserialize prefs");
        assert!(!back.sidebar_show_rows);
        assert!(back.sidebar_show_size);
        assert_eq!(back.theme, prefs.theme);
        assert_eq!(back.sidebar_width, prefs.sidebar_width);
    }
}
