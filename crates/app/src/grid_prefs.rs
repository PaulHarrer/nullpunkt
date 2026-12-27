//! Data-grid display preferences (port of `src/lib/gridPrefs.ts`) and per-table
//! column widths/order persisted in `<config>/grid-prefs.json`.
//!
//! Parsing is defensive: malformed JSON or missing/non-boolean fields fall
//! back to the defaults. Writes are atomic (temp file + rename) and
//! best-effort like `ui.json`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const GRID_PREFS_STORAGE_KEY: &str = "nullpunkt.gridPrefs";
const GRID_PREFS_FILE_NAME: &str = "grid-prefs.json";
const GRID_PREFS_FILE_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridPrefs {
    /// Color true values green and false values red.
    pub color_booleans: bool,
    /// Render recognized boolean cells as small toggle switches.
    pub boolean_toggles: bool,
    /// Fetch the next page automatically when scrolled to the end of the grid.
    pub auto_paginate: bool,
    /// Draw lines between the rows and columns of the grid.
    pub grid_lines: bool,
}

pub const DEFAULT_GRID_PREFS: GridPrefs = GridPrefs {
    color_booleans: false,
    boolean_toggles: true,
    auto_paginate: true,
    grid_lines: true,
};

/// Parse a stored JSON grid-preferences object, falling back to defaults.
pub fn parse_grid_prefs(raw: Option<&str>) -> GridPrefs {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return DEFAULT_GRID_PREFS;
    };
    let Ok(serde_json::Value::Object(record)) = serde_json::from_str::<serde_json::Value>(raw)
    else {
        return DEFAULT_GRID_PREFS;
    };
    let bool_field = |name: &str, fallback: bool| match record.get(name) {
        Some(serde_json::Value::Bool(value)) => *value,
        _ => fallback,
    };
    GridPrefs {
        color_booleans: bool_field("colorBooleans", DEFAULT_GRID_PREFS.color_booleans),
        boolean_toggles: bool_field("booleanToggles", DEFAULT_GRID_PREFS.boolean_toggles),
        auto_paginate: bool_field("autoPaginate", DEFAULT_GRID_PREFS.auto_paginate),
        grid_lines: bool_field("gridLines", DEFAULT_GRID_PREFS.grid_lines),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TableGridPrefs {
    /// Explicit user-resized column widths by column name.
    pub widths: BTreeMap<String, f32>,
    /// User-dragged column order by column name (empty: declared order).
    pub order: Vec<String>,
}

impl TableGridPrefs {
    pub fn is_empty(&self) -> bool {
        self.widths.is_empty() && self.order.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PersistedGridPrefs {
    version: u32,
    color_booleans: bool,
    boolean_toggles: bool,
    auto_paginate: bool,
    grid_lines: bool,
    tables: BTreeMap<String, TableGridPrefs>,
}

impl Default for PersistedGridPrefs {
    fn default() -> Self {
        Self {
            version: GRID_PREFS_FILE_VERSION,
            color_booleans: DEFAULT_GRID_PREFS.color_booleans,
            boolean_toggles: DEFAULT_GRID_PREFS.boolean_toggles,
            auto_paginate: DEFAULT_GRID_PREFS.auto_paginate,
            grid_lines: DEFAULT_GRID_PREFS.grid_lines,
            tables: BTreeMap::new(),
        }
    }
}

/// Persisted grid preferences and per-table column geometry.
pub struct GridPrefsStore {
    pub config_dir: PathBuf,
    prefs: GridPrefs,
    tables: BTreeMap<String, TableGridPrefs>,
}

impl GridPrefsStore {
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join(GRID_PREFS_FILE_NAME)
    }

    /// Load preferences, falling back to defaults when the file is missing or malformed.
    pub fn load(config_dir: &Path) -> Self {
        let path = Self::path(config_dir);
        let mut store = Self {
            config_dir: config_dir.to_path_buf(),
            prefs: DEFAULT_GRID_PREFS,
            tables: BTreeMap::new(),
        };
        let Ok(text) = fs::read_to_string(&path) else {
            return store;
        };
        match serde_json::from_str::<PersistedGridPrefs>(&text) {
            Ok(mut parsed) => {
                parsed.version = GRID_PREFS_FILE_VERSION;
                // Sanitize widths and drop non-finite values.
                for table in parsed.tables.values_mut() {
                    table.widths.retain(|_, width| width.is_finite());
                }
                store.prefs = GridPrefs {
                    color_booleans: parsed.color_booleans,
                    boolean_toggles: parsed.boolean_toggles,
                    auto_paginate: parsed.auto_paginate,
                    grid_lines: parsed.grid_lines,
                };
                store.tables = parsed.tables;
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    "ignoring invalid grid-prefs.json; using default grid preferences"
                );
            }
        }
        store
    }

    pub fn prefs(&self) -> GridPrefs {
        self.prefs
    }

    pub fn table(&self, key: &str) -> Option<&TableGridPrefs> {
        self.tables.get(key)
    }

    pub fn set_color_booleans(&mut self, value: bool) {
        self.prefs.color_booleans = value;
    }

    pub fn set_boolean_toggles(&mut self, value: bool) {
        self.prefs.boolean_toggles = value;
    }

    pub fn set_auto_paginate(&mut self, value: bool) {
        self.prefs.auto_paginate = value;
    }

    pub fn set_grid_lines(&mut self, value: bool) {
        self.prefs.grid_lines = value;
    }

    pub fn set_width(&mut self, key: &str, column_name: &str, width: f32) {
        if !width.is_finite() {
            return;
        }
        self.tables
            .entry(key.to_string())
            .or_default()
            .widths
            .insert(column_name.to_string(), width);
    }

    pub fn clear_width(&mut self, key: &str, column_name: &str) {
        if let Some(table) = self.tables.get_mut(key) {
            table.widths.remove(column_name);
            if table.is_empty() {
                self.tables.remove(key);
            }
        }
    }

    pub fn set_order(&mut self, key: &str, order: Vec<String>) {
        let entry = self.tables.entry(key.to_string()).or_default();
        entry.order = order;
        if entry.is_empty() {
            self.tables.remove(key);
        }
    }

    /// Persist preferences atomically (best-effort: errors are logged, not surfaced).
    pub fn save(&self) {
        let path = Self::path(&self.config_dir);
        let persisted = PersistedGridPrefs {
            version: GRID_PREFS_FILE_VERSION,
            color_booleans: self.prefs.color_booleans,
            boolean_toggles: self.prefs.boolean_toggles,
            auto_paginate: self.prefs.auto_paginate,
            grid_lines: self.prefs.grid_lines,
            tables: self.tables.clone(),
        };
        if let Err(err) = save_inner(&path, &persisted) {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "failed to persist grid-prefs.json"
            );
        }
    }
}

fn save_inner(path: &Path, persisted: &PersistedGridPrefs) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut json = serde_json::to_string_pretty(persisted)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    json.push('\n');
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_grid_prefs_defaults() {
        assert_eq!(
            DEFAULT_GRID_PREFS,
            GridPrefs {
                color_booleans: false,
                boolean_toggles: true,
                auto_paginate: true,
                grid_lines: true
            }
        );
        assert_eq!(GRID_PREFS_STORAGE_KEY, "nullpunkt.gridPrefs");
    }

    #[test]
    fn parse_grid_prefs_reads_stored_json() {
        assert_eq!(
            parse_grid_prefs(Some(
                r#"{"colorBooleans":true,"booleanToggles":false,"autoPaginate":false}"#
            )),
            GridPrefs {
                color_booleans: true,
                boolean_toggles: false,
                auto_paginate: false,
                grid_lines: true
            }
        );
        assert_eq!(
            parse_grid_prefs(Some(r#"{"colorBooleans":false,"booleanToggles":false}"#)),
            GridPrefs {
                color_booleans: false,
                boolean_toggles: false,
                auto_paginate: true,
                grid_lines: true
            }
        );
        assert_eq!(
            parse_grid_prefs(Some(r#"{"autoPaginate":false}"#)),
            GridPrefs {
                color_booleans: false,
                boolean_toggles: true,
                auto_paginate: false,
                grid_lines: true
            }
        );
    }

    #[test]
    fn parse_grid_prefs_reads_grid_lines() {
        assert!(!parse_grid_prefs(Some(r#"{"gridLines":false}"#)).grid_lines);
        assert!(parse_grid_prefs(Some(r#"{"gridLines":"no"}"#)).grid_lines);
    }

    #[test]
    fn parse_grid_prefs_falls_back_per_field() {
        assert_eq!(
            parse_grid_prefs(Some(r#"{"colorBooleans":true}"#)),
            GridPrefs {
                color_booleans: true,
                boolean_toggles: true,
                auto_paginate: true,
                grid_lines: true
            }
        );
        assert_eq!(
            parse_grid_prefs(Some(r#"{"booleanToggles":false}"#)),
            GridPrefs {
                color_booleans: false,
                boolean_toggles: false,
                auto_paginate: true,
                grid_lines: true
            }
        );
        assert_eq!(
            parse_grid_prefs(Some(
                r#"{"colorBooleans":"yes","booleanToggles":0,"autoPaginate":"no"}"#
            )),
            DEFAULT_GRID_PREFS
        );
        assert_eq!(parse_grid_prefs(Some("{}")), DEFAULT_GRID_PREFS);
    }

    #[test]
    fn parse_grid_prefs_falls_back_for_malformed_input() {
        for raw in [
            None,
            Some(""),
            Some("not json"),
            Some("[]"),
            Some("null"),
            Some("true"),
            Some("\"text\""),
            Some("42"),
        ] {
            assert_eq!(parse_grid_prefs(raw), DEFAULT_GRID_PREFS, "{raw:?}");
        }
    }

    #[test]
    fn store_round_trips_widths_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GridPrefsStore::load(dir.path());
        store.set_width("public.orders", "customer", 220.0);
        store.set_order("public.orders", vec!["customer".into(), "id".into()]);
        store.set_auto_paginate(false);
        store.set_grid_lines(false);
        store.save();
        let loaded = GridPrefsStore::load(dir.path());
        assert!(!loaded.prefs().auto_paginate);
        assert!(!loaded.prefs().grid_lines);
        let table = loaded.table("public.orders").unwrap();
        assert_eq!(table.widths.get("customer"), Some(&220.0));
        assert_eq!(table.order, vec!["customer".to_string(), "id".to_string()]);
    }

    #[test]
    fn missing_fields_in_a_stored_file_default_on() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            GridPrefsStore::path(dir.path()),
            r#"{"version":1,"colorBooleans":true,"booleanToggles":false,"tables":{}}"#,
        )
        .unwrap();
        let loaded = GridPrefsStore::load(dir.path());
        assert!(loaded.prefs().color_booleans);
        assert!(!loaded.prefs().boolean_toggles);
        assert!(loaded.prefs().auto_paginate);
        assert!(loaded.prefs().grid_lines);
    }
}
