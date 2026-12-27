//! Named SQL queries persisted in `<config>/queries.json`.
//!
//! ```json
//! { "version": 1, "queries": [ { "id", "name", "sql", "kind" } ] }
//! ```
//!
//! * Writes are atomic (temp file + sync + rename). Memory changes only after
//!   the file was written.
//! * Every mutation re-reads the file first, so entries written by another app
//!   instance are kept. If the file cannot be read or parsed, nothing is written.
//! * A missing file is an empty list.
//! * A corrupt file found while loading is moved aside to
//!   `queries.json.corrupt-<millis>`.

use std::fmt::Display;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::DbKind;
use rune::TextEdit;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::i18n::{EN, I18N};
use crate::manager::DisplayError;
use crate::state::{AppState, DialogId};
use crate::tabs::{Tab, TabKind, is_default_sql_title};

const QUERIES_FILE_NAME: &str = "queries.json";
const QUERIES_FILE_VERSION: u32 = 1;
/// Longest accepted query name, in characters.
pub const MAX_QUERY_NAME_CHARS: usize = 80;

/// One saved query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedQuery {
    pub id: Uuid,
    pub name: String,
    pub sql: String,
    pub kind: DbKind,
}

#[derive(Serialize, Deserialize)]
struct QueriesFile {
    version: u32,
    queries: Vec<SavedQuery>,
}

/// Clean up a user-entered query name: control characters become spaces and
/// surrounding whitespace is removed.
pub fn normalize_name(raw: &str) -> Result<String, String> {
    let spaced: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let name = spaced.trim();
    if name.is_empty() {
        return Err(t!("sql.saved.name_empty").into());
    }
    if name.chars().count() > MAX_QUERY_NAME_CHARS {
        return Err(tf!("sql.saved.name_too_long", max = MAX_QUERY_NAME_CHARS));
    }
    Ok(name.to_string())
}

enum ReadError {
    Io(std::io::Error),
    /// Invalid JSON or an unsupported version.
    Corrupt,
}

/// Read the queries at `path`; a missing file is an empty list.
fn read_queries(path: &Path) -> Result<Vec<SavedQuery>, ReadError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(ReadError::Io(err)),
    };
    match serde_json::from_slice::<QueriesFile>(&bytes) {
        Ok(file) if file.version == QUERIES_FILE_VERSION => Ok(file.queries),
        Ok(_) | Err(_) => Err(ReadError::Corrupt),
    }
}

/// Move a corrupt file aside and return the backup path.
fn backup_corrupt(path: &Path) -> std::io::Result<PathBuf> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let backup = path.with_file_name(format!("{QUERIES_FILE_NAME}.corrupt-{millis}"));
    fs::rename(path, &backup)?;
    Ok(backup)
}

fn write_queries(path: &Path, queries: &[SavedQuery]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file = QueriesFile {
        version: QUERIES_FILE_VERSION,
        queries: queries.to_vec(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    let tmp = path.with_extension("json.tmp");
    let result = fs::File::create(&tmp)
        .and_then(|mut out| {
            out.write_all(&bytes)?;
            out.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn ensure_unique(queries: &[SavedQuery], name: &str, own: Option<Uuid>) -> Result<(), String> {
    let wanted = name.to_lowercase();
    if queries
        .iter()
        .any(|query| Some(query.id) != own && query.name.to_lowercase() == wanted)
    {
        return Err(tf!("sql.saved.name_taken", name = name));
    }
    Ok(())
}

/// JSON-file-backed list of saved queries, in insertion order.
pub struct SavedQueryStore {
    path: PathBuf,
    queries: Vec<SavedQuery>,
    load_error: Option<String>,
}

impl SavedQueryStore {
    /// Load `queries.json` from `config_dir`. Problems are reported through
    /// [`Self::load_error`].
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(QUERIES_FILE_NAME);
        // The catalog key and its values: the log stays English.
        let mut failure = None;
        let queries = match read_queries(&path) {
            Ok(queries) => queries,
            Err(ReadError::Io(err)) => {
                failure = Some((
                    tkey!("sql.saved.read_failed"),
                    vec![
                        ("path", path.display().to_string()),
                        ("error", err.to_string()),
                    ],
                ));
                Vec::new()
            }
            Err(ReadError::Corrupt) => {
                failure = Some(match backup_corrupt(&path) {
                    Ok(backup) => (
                        tkey!("sql.saved.corrupt_moved"),
                        vec![("path", backup.display().to_string())],
                    ),
                    Err(err) => (
                        tkey!("sql.saved.corrupt_not_moved"),
                        vec![
                            ("path", path.display().to_string()),
                            ("error", err.to_string()),
                        ],
                    ),
                });
                Vec::new()
            }
        };
        let load_error = failure.map(|(key, values)| {
            let args: Vec<(&str, &dyn Display)> = values
                .iter()
                .map(|(name, value)| (*name, value as &dyn Display))
                .collect();
            tracing::warn!("{}", rune_i18n::render(I18N.text_in(EN, key), &args));
            rune_i18n::render(I18N.text(key), &args)
        });
        Self {
            path,
            queries,
            load_error,
        }
    }

    pub fn list(&self) -> &[SavedQuery] {
        &self.queries
    }

    pub fn get(&self, id: Uuid) -> Option<&SavedQuery> {
        self.queries.iter().find(|query| query.id == id)
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Whether an entry other than `own` already uses `name`, on disk or in
    /// memory.
    fn name_taken(&self, name: &str, own: Option<Uuid>) -> bool {
        ensure_unique(&self.queries, name, own).is_err()
            || self
                .reread()
                .is_ok_and(|queries| ensure_unique(&queries, name, own).is_err())
    }

    /// Current file contents, used as the base of every mutation.
    fn reread(&self) -> Result<Vec<SavedQuery>, String> {
        read_queries(&self.path).map_err(|err| match err {
            ReadError::Io(err) => tf!(
                "sql.saved.read_failed",
                path = self.path.display(),
                error = err,
            ),
            ReadError::Corrupt => tf!("sql.saved.corrupt_unchanged", path = self.path.display()),
        })
    }

    /// Write `next` to disk and only then adopt it.
    fn commit(&mut self, next: Vec<SavedQuery>) -> Result<(), String> {
        write_queries(&self.path, &next).map_err(|err| {
            tf!(
                "sql.saved.write_failed",
                path = self.path.display(),
                error = err,
            )
        })?;
        self.queries = next;
        Ok(())
    }

    /// Add a new query and return its id.
    pub fn create(&mut self, name: &str, sql: &str, kind: DbKind) -> Result<Uuid, String> {
        let name = normalize_name(name)?;
        let mut next = self.reread()?;
        ensure_unique(&next, &name, None)?;
        let id = Uuid::new_v4();
        next.push(SavedQuery {
            id,
            name,
            sql: sql.to_string(),
            kind,
        });
        self.commit(next)?;
        Ok(id)
    }

    /// Overwrite the SQL of a saved query. `Ok(false)` means the entry no
    /// longer exists.
    pub fn update_sql(&mut self, id: Uuid, sql: &str, kind: DbKind) -> Result<bool, String> {
        let mut next = self.reread()?;
        let Some(query) = next.iter_mut().find(|query| query.id == id) else {
            self.queries = next;
            return Ok(false);
        };
        query.sql = sql.to_string();
        query.kind = kind;
        self.commit(next)?;
        Ok(true)
    }

    pub fn rename(&mut self, id: Uuid, name: &str) -> Result<(), String> {
        let name = normalize_name(name)?;
        let mut next = self.reread()?;
        ensure_unique(&next, &name, Some(id))?;
        let Some(query) = next.iter_mut().find(|query| query.id == id) else {
            return Err(t!("sql.saved.gone").into());
        };
        query.name = name;
        self.commit(next)
    }

    /// Remove a query; removing a missing entry succeeds.
    pub fn delete(&mut self, id: Uuid) -> Result<(), String> {
        let mut next = self.reread()?;
        next.retain(|query| query.id != id);
        self.commit(next)
    }
}

/// What the name dialog is naming.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameTarget {
    /// Rename the SQL tab with this id, and its saved query if it has one.
    RenameTab(String),
    /// Save the SQL tab with this id as a new query.
    SaveTab(String),
    /// Rename a saved query and every tab linked to it.
    RenameSaved(Uuid),
}

/// State of the query dialogs (name, list and delete confirmation).
#[derive(Default)]
pub struct QueryUiState {
    pub name_target: Option<NameTarget>,
    pub name_edit: TextEdit,
    pub name_error: Option<String>,
    /// Saved query awaiting delete confirmation.
    pub delete: Option<Uuid>,
    /// Failure shown at the top of the saved queries list.
    pub list_error: Option<String>,
}

impl AppState {
    /// The saved query `tab` is linked to; `None` if the entry is gone.
    pub fn linked_query(&self, tab: &Tab) -> Option<&SavedQuery> {
        self.saved_queries.get(tab.saved_query?)
    }

    fn find_sql_tab(&self, tab_id: &str) -> Option<(Uuid, &Tab)> {
        let session = self.tabs.session_of_tab(tab_id)?;
        let tab = self
            .tabs
            .tabs(session)
            .iter()
            .find(|tab| tab.id == tab_id && tab.kind == TabKind::Sql)?;
        Some((session, tab))
    }

    /// Current SQL of a tab: the editor text, else the stored text.
    pub(crate) fn query_text<'a>(&'a self, tab: &'a Tab) -> &'a str {
        self.sql_tabs.get(&tab.id).map_or_else(
            || tab.sql.as_deref().unwrap_or_default(),
            |state| state.edit.text.as_str(),
        )
    }

    fn open_query_name(&mut self, target: NameTarget, prefill: &str, error: Option<String>) {
        let prefill: String = prefill.chars().take(MAX_QUERY_NAME_CHARS).collect();
        self.query_ui.name_edit.replace_text(prefill);
        self.query_ui.name_error = error;
        self.query_ui.name_target = Some(target);
        self.dialogs.open(DialogId::QueryName);
    }

    /// Open the rename dialog for a SQL tab; other tabs are ignored.
    pub fn open_rename_tab(&mut self, tab_id: &str) {
        let Some((_, tab)) = self.find_sql_tab(tab_id) else {
            return;
        };
        let title = tab.title.clone();
        self.tab_menu = None;
        self.open_query_name(NameTarget::RenameTab(tab_id.to_string()), &title, None);
    }

    fn set_save_error(&mut self, tab_id: &str, error: Option<String>) {
        if let Some(state) = self.sql_tabs.get_mut(tab_id) {
            state.save_error = error.map(DisplayError::from_message);
        }
    }

    /// Save the SQL of a tab: update its saved query, create one under its
    /// custom title, or ask for a name. Blank SQL is not saved.
    pub fn save_query(&mut self, tab_id: &str) {
        let Some((session, tab)) = self.find_sql_tab(tab_id) else {
            return;
        };
        let Some(kind) = self.conn.session(session).map(|info| info.kind) else {
            return;
        };
        let sql = self.query_text(tab).to_string();
        if sql.trim().is_empty() {
            return;
        }
        let title = tab.title.clone();
        if let Some(id) = self.linked_query(tab).map(|query| query.id) {
            match self.saved_queries.update_sql(id, &sql, kind) {
                Ok(true) => return self.set_save_error(tab_id, None),
                // Deleted by another instance: create a new entry below.
                Ok(false) => {}
                Err(error) => return self.set_save_error(tab_id, Some(error)),
            }
        }
        let target = NameTarget::SaveTab(tab_id.to_string());
        if is_default_sql_title(&title) {
            return self.open_query_name(target, &title, None);
        }
        let name = match normalize_name(&title) {
            Ok(name) => name,
            Err(error) => return self.open_query_name(target, &title, Some(error)),
        };
        match self.saved_queries.create(&name, &sql, kind) {
            Ok(id) => self.link_tab(session, tab_id, id, &name),
            Err(error) if self.saved_queries.name_taken(&name, None) => {
                self.open_query_name(target, &name, Some(error));
            }
            Err(error) => self.set_save_error(tab_id, Some(error)),
        }
    }

    fn link_tab(&mut self, session: Uuid, tab_id: &str, id: Uuid, name: &str) {
        self.tabs.set_saved_query(session, tab_id, Some(id));
        self.tabs.set_title(session, tab_id, name);
        self.set_save_error(tab_id, None);
    }

    /// Apply the name dialog. On failure it stays open and shows the error.
    pub fn submit_query_name(&mut self) {
        let Some(target) = self.query_ui.name_target.clone() else {
            return;
        };
        let raw = &self.query_ui.name_edit.text;
        let blank = raw.chars().all(|ch| ch.is_control() || ch.is_whitespace());
        if blank && matches!(target, NameTarget::RenameTab(_)) {
            return self.close_query_name();
        }
        let result = normalize_name(raw).and_then(|name| match &target {
            NameTarget::RenameTab(tab_id) => self.apply_tab_name(tab_id, &name),
            NameTarget::SaveTab(tab_id) => self.apply_save_as(tab_id, &name),
            NameTarget::RenameSaved(id) => self.apply_saved_name(*id, &name),
        });
        match result {
            Ok(()) => self.close_query_name(),
            Err(error) => self.query_ui.name_error = Some(error),
        }
    }

    fn apply_saved_name(&mut self, id: Uuid, name: &str) -> Result<(), String> {
        self.saved_queries.rename(id, name)?;
        self.tabs.retitle_linked(id, name);
        self.query_ui.list_error = None;
        Ok(())
    }

    fn apply_tab_name(&mut self, tab_id: &str, name: &str) -> Result<(), String> {
        let Some((session, tab)) = self.find_sql_tab(tab_id) else {
            return Ok(());
        };
        match self.linked_query(tab).map(|query| query.id) {
            Some(id) => self.apply_saved_name(id, name),
            None => {
                self.tabs.set_title(session, tab_id, name);
                Ok(())
            }
        }
    }

    fn apply_save_as(&mut self, tab_id: &str, name: &str) -> Result<(), String> {
        let Some((session, tab)) = self.find_sql_tab(tab_id) else {
            return Ok(());
        };
        let Some(kind) = self.conn.session(session).map(|info| info.kind) else {
            return Ok(());
        };
        let sql = self.query_text(tab).to_string();
        if sql.trim().is_empty() {
            return Err(t!("sql.saved.no_sql").into());
        }
        let id = self.saved_queries.create(name, &sql, kind)?;
        self.link_tab(session, tab_id, id, name);
        Ok(())
    }

    /// Close the name dialog and give the focus back to the SQL editor.
    pub fn close_query_name(&mut self) {
        self.dialogs.close(DialogId::QueryName);
        self.query_ui.name_target = None;
        self.query_ui.name_error = None;
        self.refocus_sql_editor();
    }

    /// Focus the active SQL editor once no dialog is open any more.
    fn refocus_sql_editor(&mut self) {
        if let Some(tab_id) = self.active_tab_id().map(str::to_owned)
            && let Some(state) = self.sql_tabs.get_mut(&tab_id)
        {
            state.focus_pending = true;
        }
    }

    /// Open the saved queries list.
    pub fn open_saved_queries(&mut self) {
        self.dialogs.close(DialogId::ConfirmDeleteQuery);
        self.query_ui.delete = None;
        self.query_ui.list_error = None;
        self.dialogs.open(DialogId::SavedQueries);
    }

    /// Close the saved queries list and its delete confirmation.
    pub fn close_saved_queries(&mut self) {
        self.dialogs.close(DialogId::ConfirmDeleteQuery);
        self.dialogs.close(DialogId::SavedQueries);
        self.query_ui.delete = None;
        self.query_ui.list_error = None;
        self.refocus_sql_editor();
    }

    /// Show a saved query in the active session: focus the tab already linked
    /// to it, else open a new one. Never runs the query. `false` without an
    /// active session or when the entry is gone.
    pub fn open_saved_query(&mut self, id: Uuid) -> bool {
        let Some(session) = self.conn.active_session else {
            return false;
        };
        let Some(query) = self.saved_queries.get(id).cloned() else {
            return false;
        };
        let linked = self
            .tabs
            .tabs(session)
            .iter()
            .find(|tab| tab.saved_query == Some(id))
            .map(|tab| tab.id.clone());
        match linked {
            Some(tab_id) => self.select_tab(&tab_id),
            None => {
                let tab_id =
                    self.tabs
                        .new_sql_tab(session, Some(query.sql), Some(query.name), true);
                self.tabs.set_saved_query(session, &tab_id, Some(id));
            }
        }
        self.ensure_tab_states();
        self.close_saved_queries();
        true
    }

    /// Open the rename dialog for a saved query.
    pub fn open_rename_saved(&mut self, id: Uuid) {
        let Some(name) = self.saved_queries.get(id).map(|query| query.name.clone()) else {
            return;
        };
        self.open_query_name(NameTarget::RenameSaved(id), &name, None);
    }

    /// Ask for confirmation before deleting a saved query.
    pub fn request_delete_saved(&mut self, id: Uuid) {
        if self.saved_queries.get(id).is_none() {
            return;
        }
        self.query_ui.delete = Some(id);
        self.dialogs.open(DialogId::ConfirmDeleteQuery);
    }

    /// Delete the confirmed query. Open tabs keep their text.
    pub fn confirm_delete_saved(&mut self) {
        let id = self.query_ui.delete;
        self.cancel_delete_saved();
        if let Some(id) = id {
            self.query_ui.list_error = self.saved_queries.delete(id).err();
        }
    }

    pub fn cancel_delete_saved(&mut self) {
        self.dialogs.close(DialogId::ConfirmDeleteQuery);
        self.query_ui.delete = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn names_are_normalized() {
        assert_eq!(normalize_name("  a\tb\n "), Ok("a b".into()));
        assert_eq!(normalize_name(" \n "), Err("Enter a name.".into()));
        assert!(normalize_name(&"ä".repeat(MAX_QUERY_NAME_CHARS)).is_ok());
        assert!(normalize_name(&"a".repeat(MAX_QUERY_NAME_CHARS + 1)).is_err());
    }

    #[test]
    fn crud_survives_reload_without_tmp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = SavedQueryStore::load(dir.path());
        assert!(store.list().is_empty());
        assert!(store.load_error().is_none());

        let a = store
            .create(" Alpha ", "SELECT 1", DbKind::Postgres)
            .unwrap();
        let b = store.create("Beta", "SELECT 2", DbKind::MySql).unwrap();
        assert_eq!(store.update_sql(a, "SELECT 3", DbKind::Sqlite), Ok(true));
        store.rename(b, "Gamma").unwrap();

        let reloaded = SavedQueryStore::load(dir.path());
        assert_eq!(reloaded.list(), store.list());
        assert_eq!(reloaded.get(a).unwrap().name, "Alpha");
        assert_eq!(reloaded.get(a).unwrap().sql, "SELECT 3");
        assert_eq!(reloaded.get(a).unwrap().kind, DbKind::Sqlite);
        assert_eq!(reloaded.get(b).unwrap().name, "Gamma");

        store.delete(a).unwrap();
        assert_eq!(store.update_sql(a, "SELECT 4", DbKind::Postgres), Ok(false));
        assert!(store.rename(a, "Delta").is_err());
        assert_eq!(SavedQueryStore::load(dir.path()).list().len(), 1);
        assert_eq!(file_names(dir.path()), vec![QUERIES_FILE_NAME]);
    }

    #[test]
    fn names_collide_case_insensitively() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = SavedQueryStore::load(dir.path());
        let a = store.create("Übersicht", "", DbKind::Postgres).unwrap();
        let b = store.create("Other", "", DbKind::Postgres).unwrap();
        assert!(store.create("üBERSICHT", "", DbKind::Postgres).is_err());
        assert!(store.rename(b, "übersicht").is_err());
        store.rename(a, "ÜBERSICHT").expect("own name, new casing");
        assert_eq!(store.list().len(), 2);
    }

    #[test]
    fn mutations_keep_entries_written_by_another_instance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut first = SavedQueryStore::load(dir.path());
        let mut second = SavedQueryStore::load(dir.path());
        first.create("One", "", DbKind::Postgres).unwrap();
        second.create("Two", "", DbKind::Postgres).unwrap();
        assert_eq!(SavedQueryStore::load(dir.path()).list().len(), 2);
    }

    #[test]
    fn corrupt_file_is_preserved_as_backup() {
        for content in ["{ not json", r#"{"version":99,"queries":[]}"#] {
            let dir = tempfile::tempdir().expect("tempdir");
            fs::write(dir.path().join(QUERIES_FILE_NAME), content).unwrap();
            let store = SavedQueryStore::load(dir.path());
            assert!(store.list().is_empty());
            let names = file_names(dir.path());
            assert_eq!(names.len(), 1);
            assert!(names[0].starts_with("queries.json.corrupt-"), "{names:?}");
            assert!(store.load_error().unwrap().contains(&names[0]));
            let backup = dir.path().join(&names[0]);
            assert_eq!(fs::read_to_string(backup).unwrap(), content);
        }
    }

    #[test]
    fn file_corrupted_after_load_is_left_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = SavedQueryStore::load(dir.path());
        let a = store.create("One", "SELECT 1", DbKind::Postgres).unwrap();
        let before = store.list().to_vec();
        let path = dir.path().join(QUERIES_FILE_NAME);
        fs::write(&path, b"{ broken").unwrap();

        assert!(store.create("Two", "", DbKind::Postgres).is_err());
        assert!(store.update_sql(a, "", DbKind::Postgres).is_err());
        assert!(store.rename(a, "Three").is_err());
        assert!(store.delete(a).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{ broken");
        assert_eq!(store.list(), before);
        assert_eq!(file_names(dir.path()), vec![QUERIES_FILE_NAME]);
    }

    #[test]
    fn failed_write_leaves_memory_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = SavedQueryStore::load(dir.path());
        let a = store.create("One", "SELECT 1", DbKind::Postgres).unwrap();
        let before = store.list().to_vec();
        // A directory in place of the temp file makes every write fail.
        fs::create_dir(dir.path().join("queries.json.tmp")).unwrap();

        assert!(store.create("Two", "", DbKind::Postgres).is_err());
        assert!(store.update_sql(a, "", DbKind::Postgres).is_err());
        assert!(store.rename(a, "Three").is_err());
        assert!(store.delete(a).is_err());
        assert_eq!(store.list(), before);
        assert_eq!(SavedQueryStore::load(dir.path()).list(), before);
    }
}
