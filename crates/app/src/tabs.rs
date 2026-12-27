//! Document tabs per session (port of `src/stores/tabStore.ts`).
//!
//! Tabs exist for the tab kinds introduced so far: `Data`, `Structure` and `Sql`.
//! `Welcome` is the fallback view shown when the active session has no open tabs
//! (or no session is active), matching the original app where the Welcome tab is
//! not part of the strip.
//!
//! Restoring/reordering and closing are keyed by tab id strings (the ids the Rune
//! `TabStrip` reports back). Each open session keeps its own list and active tab.

use std::collections::HashMap;

use db_core::TableRef;
use rune_kit::shell::TabDragState;
use uuid::Uuid;

use crate::i18n::I18N;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabKind {
    /// Fallback content view; never stored in the strip.
    Welcome,
    /// Table data view (placeholder until the data grid phase).
    Data,
    /// Table structure view (placeholder until the structure phase).
    Structure,
    /// SQL editor tab (placeholder until the editor phase).
    Sql,
}

impl TabKind {
    pub fn is_table(self) -> bool {
        matches!(self, TabKind::Data | TabKind::Structure)
    }
}

/// Live numbers reported by the active view of a tab (status bar, port of
/// `TabStats` in `src/stores/tabStore.ts`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TabStats {
    /// Rows in view (data page rows or active result rows); `None` when unknown.
    pub rows: Option<u64>,
    pub has_more: bool,
    /// Backend elapsed time of the last load/run in milliseconds.
    pub elapsed_ms: Option<f64>,
}

/// One open tab.
#[derive(Clone, Debug, PartialEq)]
pub struct Tab {
    pub id: String,
    pub kind: TabKind,
    /// Display title: `schema.table` for table tabs, `Query N` (German
    /// `Abfrage N`) for SQL tabs.
    pub title: String,
    pub table: Option<TableRef>,
    pub sql: Option<String>,
    /// Saved query this SQL tab was opened from or stored as.
    pub saved_query: Option<Uuid>,
    /// Catalog row estimate shown in the status bar before live stats arrive.
    pub row_count: Option<i64>,
    /// Live status-bar numbers; `None` until the view reports them.
    pub stats: Option<TabStats>,
}

fn table_title(table: &TableRef) -> String {
    format!("{}.{}", table.schema, table.name)
}

/// Restorable tab description (from a persisted workspace snapshot).
#[derive(Clone, Debug, PartialEq)]
pub struct TabSpec {
    pub kind: TabKind,
    pub table: Option<TableRef>,
    pub title: String,
    pub sql: Option<String>,
    pub saved_query: Option<Uuid>,
}

/// Default title prefixes of every locale. Titles persist in `workspace.json`,
/// so all of them are recognised whatever the current language is.
const QUERY_TITLE_PREFIXES: [&str; 2] = ["Query ", "Abfrage "];

/// The default title of the SQL tab `number` in `locale`.
fn default_sql_title_in(locale: usize, number: u64) -> String {
    let template = I18N.text_in(locale, tkey!("common.tab.query_title"));
    rune_i18n::render(template, &[("number", &number)])
}

/// `N` from a default SQL tab title (`Query N` / `Abfrage N`).
fn query_title_number(title: &str) -> Option<u64> {
    let title = title.trim();
    let rest = QUERY_TITLE_PREFIXES
        .iter()
        .find_map(|prefix| title.strip_prefix(prefix))?;
    if rest.is_empty() || !rest.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok()
}

/// Whether `title` has the default shape of an unnamed SQL tab, in any locale.
pub fn is_default_sql_title(title: &str) -> bool {
    query_title_number(title).is_some()
}

#[derive(Default)]
struct SessionTabs {
    tabs: Vec<Tab>,
    active: Option<String>,
}

/// Per-session tab lists, the global SQL counter and the active strip's drag state.
pub struct Tabs {
    by_session: HashMap<Uuid, SessionTabs>,
    next_id: u64,
    sql_counter: u64,
    revision: u64,
    /// Drag state for the (single visible) horizontal `TabStrip`.
    pub drag: TabDragState,
}

impl Default for Tabs {
    fn default() -> Self {
        Self {
            by_session: HashMap::new(),
            next_id: 0,
            sql_counter: 0,
            revision: 0,
            drag: TabDragState::new(),
        }
    }
}

impl Tabs {
    pub fn tabs(&self, session: Uuid) -> &[Tab] {
        self.by_session
            .get(&session)
            .map(|entry| entry.tabs.as_slice())
            .unwrap_or(&[])
    }

    /// Revision bumped whenever the tab list or any tab's SQL/title changes
    /// (used to debounce the MCP tab mirror, like `tabStore` subscriptions).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Every tab across all sessions with its owning session id.
    pub fn all_tabs(&self) -> Vec<(Uuid, &Tab)> {
        let mut out = Vec::new();
        for (session, entry) in &self.by_session {
            for tab in &entry.tabs {
                out.push((*session, tab));
            }
        }
        out
    }

    /// Session that owns `tab_id`, if any.
    pub fn session_of_tab(&self, tab_id: &str) -> Option<Uuid> {
        self.by_session.iter().find_map(|(session, entry)| {
            entry
                .tabs
                .iter()
                .any(|tab| tab.id == tab_id)
                .then_some(*session)
        })
    }

    /// Update the stored SQL text of a tab (bumps the revision when changed).
    pub fn set_sql(&mut self, session: Uuid, tab_id: &str, sql: &str) -> bool {
        let Some(entry) = self.by_session.get_mut(&session) else {
            return false;
        };
        let Some(tab) = entry.tabs.iter_mut().find(|tab| tab.id == tab_id) else {
            return false;
        };
        if tab.sql.as_deref() == Some(sql) {
            return false;
        }
        tab.sql = Some(sql.to_string());
        self.bump();
        true
    }

    /// Translate the default titles of unnamed SQL tabs into `locale`, keeping
    /// their numbers (bumps the revision when changed). Custom names and tabs of
    /// saved queries stay.
    pub fn retitle_defaults(&mut self, locale: usize) -> bool {
        let mut changed = false;
        for tab in self
            .by_session
            .values_mut()
            .flat_map(|entry| entry.tabs.iter_mut())
            .filter(|tab| tab.kind == TabKind::Sql && tab.saved_query.is_none())
        {
            if let Some(number) = query_title_number(&tab.title) {
                let title = default_sql_title_in(locale, number);
                if tab.title != title {
                    tab.title = title;
                    changed = true;
                }
            }
        }
        if changed {
            self.bump();
        }
        changed
    }

    /// Rename a SQL tab (bumps the revision when changed). A `Query N` title
    /// raises the SQL counter so later default names stay unique.
    pub fn set_title(&mut self, session: Uuid, tab_id: &str, title: &str) -> bool {
        let Some(entry) = self.by_session.get_mut(&session) else {
            return false;
        };
        let Some(tab) = entry
            .tabs
            .iter_mut()
            .find(|tab| tab.id == tab_id && tab.kind == TabKind::Sql)
        else {
            return false;
        };
        if tab.title == title {
            return false;
        }
        tab.title = title.to_string();
        self.raise_sql_counter(title);
        self.bump();
        true
    }

    /// Link a SQL tab to a saved query, or unlink it with `None` (bumps the
    /// revision when changed).
    pub fn set_saved_query(&mut self, session: Uuid, tab_id: &str, id: Option<Uuid>) -> bool {
        let Some(entry) = self.by_session.get_mut(&session) else {
            return false;
        };
        let Some(tab) = entry
            .tabs
            .iter_mut()
            .find(|tab| tab.id == tab_id && tab.kind == TabKind::Sql)
        else {
            return false;
        };
        if tab.saved_query == id {
            return false;
        }
        tab.saved_query = id;
        self.bump();
        true
    }

    /// Rename every tab linked to the saved query `id`, across all sessions.
    pub fn retitle_linked(&mut self, id: Uuid, title: &str) -> bool {
        let mut changed = false;
        for tab in self
            .by_session
            .values_mut()
            .flat_map(|entry| entry.tabs.iter_mut())
        {
            if tab.saved_query == Some(id) && tab.title != title {
                tab.title = title.to_string();
                changed = true;
            }
        }
        if changed {
            self.raise_sql_counter(title);
            self.bump();
        }
        changed
    }

    fn raise_sql_counter(&mut self, title: &str) {
        if let Some(number) = query_title_number(title) {
            self.sql_counter = self.sql_counter.max(number);
        }
    }

    /// Update the live status-bar stats of a tab.
    pub fn set_stats(&mut self, session: Uuid, tab_id: &str, stats: Option<TabStats>) -> bool {
        let Some(entry) = self.by_session.get_mut(&session) else {
            return false;
        };
        let Some(tab) = entry.tabs.iter_mut().find(|tab| tab.id == tab_id) else {
            return false;
        };
        if tab.stats == stats {
            return false;
        }
        tab.stats = stats;
        true
    }

    pub fn active_id(&self, session: Uuid) -> Option<&str> {
        self.by_session
            .get(&session)
            .and_then(|entry| entry.active.as_deref())
    }

    pub fn active_tab(&self, session: Uuid) -> Option<&Tab> {
        let entry = self.by_session.get(&session)?;
        let id = entry.active.as_deref()?;
        entry.tabs.iter().find(|tab| tab.id == id)
    }

    /// Open (or focus) a Data/Structure tab for `table`. Returns the tab id.
    pub fn open_table_tab(
        &mut self,
        session: Uuid,
        kind: TabKind,
        table: TableRef,
        estimated_rows: Option<i64>,
    ) -> String {
        let entry = self.by_session.entry(session).or_default();
        if let Some(existing) = entry.tabs.iter().find(|tab| {
            tab.kind == kind
                && tab
                    .table
                    .as_ref()
                    .is_some_and(|t| t.schema == table.schema && t.name == table.name)
        }) {
            let id = existing.id.clone();
            entry.active = Some(id.clone());
            return id;
        }
        self.next_id += 1;
        let id = format!("tab-{}", self.next_id);
        let tab = Tab {
            id: id.clone(),
            kind,
            title: table_title(&table),
            table: Some(table),
            sql: None,
            saved_query: None,
            row_count: if kind == TabKind::Data {
                estimated_rows
            } else {
                None
            },
            stats: None,
        };
        let entry = self.by_session.entry(session).or_default();
        entry.tabs.push(tab);
        entry.active = Some(id.clone());
        self.bump();
        id
    }

    /// Open a new SQL tab. Returns the tab id.
    pub fn new_sql_tab(
        &mut self,
        session: Uuid,
        sql: Option<String>,
        title: Option<String>,
        activate: bool,
    ) -> String {
        self.sql_counter = self.sql_counter.saturating_add(1);
        let title = title.unwrap_or_else(|| default_sql_title_in(I18N.locale(), self.sql_counter));
        self.raise_sql_counter(&title);
        self.next_id += 1;
        let id = format!("tab-{}", self.next_id);
        let tab = Tab {
            id: id.clone(),
            kind: TabKind::Sql,
            title,
            table: None,
            sql: Some(sql.unwrap_or_default()),
            saved_query: None,
            row_count: None,
            stats: None,
        };
        let entry = self.by_session.entry(session).or_default();
        entry.tabs.push(tab);
        if activate {
            entry.active = Some(id.clone());
        }
        self.bump();
        id
    }

    pub fn close_tab(&mut self, session: Uuid, tab_id: &str) {
        let Some(entry) = self.by_session.get_mut(&session) else {
            return;
        };
        let Some(index) = entry.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        entry.tabs.remove(index);
        if entry.active.as_deref() == Some(tab_id) {
            let next = index.min(entry.tabs.len().saturating_sub(1));
            entry.active = entry.tabs.get(next).map(|tab| tab.id.clone());
        }
        if entry.tabs.is_empty() {
            entry.active = None;
        }
        self.bump();
    }

    pub fn close_active(&mut self, session: Uuid) {
        if let Some(id) = self.active_id(session).map(str::to_owned) {
            self.close_tab(session, &id);
        }
    }

    pub fn set_active(&mut self, session: Uuid, tab_id: &str) {
        let Some(entry) = self.by_session.get_mut(&session) else {
            return;
        };
        if entry.tabs.iter().any(|tab| tab.id == tab_id) {
            entry.active = Some(tab_id.to_owned());
        }
    }

    /// Cycle the active tab by `delta` (+1 next, -1 previous), wrapping.
    pub fn cycle(&mut self, session: Uuid, delta: i32) {
        let Some(entry) = self.by_session.get_mut(&session) else {
            return;
        };
        if entry.tabs.len() < 2 {
            return;
        }
        let len = entry.tabs.len() as i32;
        let current = entry
            .active
            .as_deref()
            .and_then(|active| entry.tabs.iter().position(|tab| tab.id == active))
            .map(|index| index as i32)
            .unwrap_or(0);
        let next = (current + delta).rem_euclid(len) as usize;
        entry.active = Some(entry.tabs[next].id.clone());
    }

    /// Move the tab at `from` to `to` (drag reorder in the strip).
    pub fn reorder(&mut self, session: Uuid, from: usize, to: usize) {
        let Some(entry) = self.by_session.get_mut(&session) else {
            return;
        };
        if from >= entry.tabs.len() || to >= entry.tabs.len() || from == to {
            return;
        }
        let tab = entry.tabs.remove(from);
        entry.tabs.insert(to, tab);
        self.bump();
    }

    /// Drop every tab of a closed/disconnected session (and its SQL counter share).
    pub fn close_session_tabs(&mut self, session: Uuid) {
        if self.by_session.remove(&session).is_some() {
            self.bump();
        }
    }

    /// Recreate persisted tabs for `session` in order with fresh `tab-N` ids.
    /// `active_index` refers to `specs`; an out-of-range/missing index falls
    /// back to the last restored tab. Raises the SQL counter to at least the
    /// highest `Query N` number among the restored SQL titles so new SQL tabs
    /// keep unique default names. Returns `true` when any tab was restored.
    pub fn restore_session_tabs(
        &mut self,
        session: Uuid,
        specs: Vec<TabSpec>,
        active_index: Option<usize>,
    ) -> bool {
        let restored_counter = specs
            .iter()
            .filter(|spec| spec.kind == TabKind::Sql)
            .filter_map(|spec| query_title_number(&spec.title))
            .max();
        if let Some(counter) = restored_counter {
            self.sql_counter = self.sql_counter.max(counter);
        }

        let mut restored = Vec::new();
        let mut ids_by_spec: Vec<Option<String>> = Vec::with_capacity(specs.len());
        for spec in specs {
            match spec.kind {
                TabKind::Welcome => {
                    ids_by_spec.push(None);
                }
                TabKind::Data | TabKind::Structure => {
                    let Some(table) = spec.table else {
                        ids_by_spec.push(None);
                        continue;
                    };
                    let title = if spec.title.trim().is_empty() {
                        table_title(&table)
                    } else {
                        spec.title
                    };
                    self.next_id += 1;
                    let id = format!("tab-{}", self.next_id);
                    restored.push(Tab {
                        id: id.clone(),
                        kind: spec.kind,
                        title,
                        table: Some(table),
                        sql: None,
                        saved_query: None,
                        row_count: None,
                        stats: None,
                    });
                    ids_by_spec.push(Some(id));
                }
                TabKind::Sql => {
                    let title = if spec.title.trim().is_empty() {
                        self.sql_counter = self.sql_counter.saturating_add(1);
                        default_sql_title_in(I18N.locale(), self.sql_counter)
                    } else {
                        spec.title
                    };
                    self.next_id += 1;
                    let id = format!("tab-{}", self.next_id);
                    restored.push(Tab {
                        id: id.clone(),
                        kind: TabKind::Sql,
                        title,
                        table: None,
                        sql: Some(spec.sql.unwrap_or_default()),
                        saved_query: spec.saved_query,
                        row_count: None,
                        stats: None,
                    });
                    ids_by_spec.push(Some(id));
                }
            }
        }
        if restored.is_empty() {
            return false;
        }
        let active_id = active_index
            .and_then(|index| ids_by_spec.get(index).cloned().flatten())
            .or_else(|| restored.last().map(|tab| tab.id.clone()));
        let entry = self.by_session.entry(session).or_default();
        entry.tabs.extend(restored);
        entry.active = active_id;
        self.bump();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str) -> TableRef {
        TableRef {
            schema: "public".into(),
            name: name.into(),
        }
    }

    #[test]
    fn table_tabs_dedupe_and_close_to_neighbour() {
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        let a = tabs.open_table_tab(session, TabKind::Data, table("users"), Some(10));
        let b = tabs.open_table_tab(session, TabKind::Data, table("orders"), None);
        // Re-opening the same table/kind focuses the existing tab.
        let again = tabs.open_table_tab(session, TabKind::Data, table("users"), Some(10));
        assert_eq!(again, a);
        assert_eq!(tabs.active_id(session), Some(a.as_str()));
        // A structure tab for the same table is a distinct tab.
        let structure = tabs.open_table_tab(session, TabKind::Structure, table("users"), Some(10));
        assert_ne!(structure, a);
        assert_eq!(tabs.tabs(session).len(), 3);
        assert_eq!(tabs.active_id(session), Some(structure.as_str()));

        tabs.close_tab(session, &structure);
        assert_eq!(tabs.active_id(session), Some(b.as_str()));
        tabs.close_tab(session, &a);
        assert_eq!(tabs.active_id(session), Some(b.as_str()));
        tabs.close_tab(session, &b);
        assert_eq!(tabs.active_id(session), None);
        assert!(tabs.tabs(session).is_empty());
    }

    #[test]
    fn sql_tabs_count_and_cycle_wraps() {
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        let q1 = tabs.new_sql_tab(session, None, None, true);
        let q2 = tabs.new_sql_tab(session, Some("SELECT 1".into()), None, true);
        assert_eq!(tabs.tabs(session)[0].title, "Query 1");
        assert_eq!(tabs.tabs(session)[1].title, "Query 2");
        assert_eq!(tabs.active_id(session), Some(q2.as_str()));
        tabs.cycle(session, 1);
        assert_eq!(tabs.active_id(session), Some(q1.as_str()));
        tabs.cycle(session, -1);
        assert_eq!(tabs.active_id(session), Some(q2.as_str()));
    }

    #[test]
    fn reorder_moves_tabs() {
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        let a = tabs.open_table_tab(session, TabKind::Data, table("a"), None);
        let _b = tabs.open_table_tab(session, TabKind::Data, table("b"), None);
        tabs.reorder(session, 0, 1);
        let ids: Vec<&str> = tabs.tabs(session).iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["tab-2", a.as_str()]);
    }

    #[test]
    fn rename_bumps_once_and_ignores_table_tabs() {
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        let data = tabs.open_table_tab(session, TabKind::Data, table("users"), None);
        let sql = tabs.new_sql_tab(session, None, None, true);
        let before = tabs.revision();

        assert!(tabs.set_title(session, &sql, "Report"));
        assert_eq!(tabs.revision(), before + 1);
        assert!(!tabs.set_title(session, &sql, "Report"));
        assert!(!tabs.set_title(session, &data, "Report"));
        assert!(!tabs.set_saved_query(session, &data, Some(Uuid::new_v4())));
        assert_eq!(tabs.revision(), before + 1);
        assert_eq!(tabs.tabs(session)[0].title, "public.users");
        assert_eq!(tabs.tabs(session)[1].title, "Report");
    }

    #[test]
    fn retitle_linked_covers_all_sessions() {
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let query = Uuid::new_v4();
        let mut tabs = Tabs::default();
        let a = tabs.new_sql_tab(first, None, None, true);
        let b = tabs.new_sql_tab(second, None, None, true);
        tabs.new_sql_tab(second, None, None, true);
        assert!(tabs.set_saved_query(first, &a, Some(query)));
        assert!(tabs.set_saved_query(second, &b, Some(query)));
        assert!(!tabs.set_saved_query(second, &b, Some(query)));
        let before = tabs.revision();

        assert!(tabs.retitle_linked(query, "Report"));
        assert_eq!(tabs.revision(), before + 1);
        assert_eq!(tabs.tabs(first)[0].title, "Report");
        assert_eq!(tabs.tabs(second)[0].title, "Report");
        assert_eq!(tabs.tabs(second)[1].title, "Query 3");
        assert!(!tabs.retitle_linked(query, "Report"));
        assert!(!tabs.retitle_linked(Uuid::new_v4(), "Other"));
        assert_eq!(tabs.revision(), before + 1);
    }

    #[test]
    fn opening_a_numbered_title_keeps_new_names_unique() {
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        tabs.new_sql_tab(session, None, Some("Query 2".into()), true);
        tabs.new_sql_tab(session, None, None, true);
        assert_eq!(tabs.tabs(session)[1].title, "Query 3");
    }

    #[test]
    fn default_titles_of_both_locales_are_recognised() {
        use crate::i18n::{DE, EN};
        assert_eq!(default_sql_title_in(EN, 3), "Query 3");
        assert_eq!(default_sql_title_in(DE, 3), "Abfrage 3");
        for title in ["Query 3", "Abfrage 3", " Abfrage 3 "] {
            assert_eq!(query_title_number(title), Some(3), "{title}");
        }
        for title in ["Abfrage", "Abfrage x", "Abfrage3", "MCP-Abfrage"] {
            assert!(!is_default_sql_title(title), "{title}");
        }
    }

    #[test]
    fn counter_continues_after_a_language_change() {
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        let restored = TabSpec {
            kind: TabKind::Sql,
            table: None,
            title: "Abfrage 4".into(),
            sql: None,
            saved_query: None,
        };
        assert!(tabs.restore_session_tabs(session, vec![restored], None));
        tabs.new_sql_tab(session, None, None, true);
        tabs.new_sql_tab(session, None, Some("Abfrage 9".into()), true);
        tabs.new_sql_tab(session, None, None, true);
        let titles: Vec<&str> = tabs
            .tabs(session)
            .iter()
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(titles, ["Abfrage 4", "Query 5", "Abfrage 9", "Query 10"]);
    }

    #[test]
    fn retitle_defaults_translates_only_unnamed_sql_tabs() {
        use crate::i18n::{DE, EN};
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        tabs.new_sql_tab(session, None, Some("Query 3".into()), true);
        tabs.new_sql_tab(session, None, Some("Report".into()), true);
        let saved = tabs.new_sql_tab(session, None, Some("Query 7".into()), true);
        assert!(tabs.set_saved_query(session, &saved, Some(Uuid::new_v4())));
        tabs.open_table_tab(session, TabKind::Data, table("Query 1"), None);
        let titles = |tabs: &Tabs| -> Vec<String> {
            tabs.tabs(session)
                .iter()
                .map(|tab| tab.title.clone())
                .collect()
        };

        let before = tabs.revision();
        assert!(!tabs.retitle_defaults(EN));
        assert_eq!(tabs.revision(), before);

        assert!(tabs.retitle_defaults(DE));
        assert_ne!(tabs.revision(), before);
        assert_eq!(
            titles(&tabs),
            ["Abfrage 3", "Report", "Query 7", "public.Query 1"]
        );

        let german = tabs.revision();
        assert!(!tabs.retitle_defaults(DE));
        assert_eq!(tabs.revision(), german);

        assert!(tabs.retitle_defaults(EN));
        assert_eq!(
            titles(&tabs),
            ["Query 3", "Report", "Query 7", "public.Query 1"]
        );
    }

    #[test]
    fn huge_query_number_does_not_overflow() {
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        let first = tabs.new_sql_tab(session, None, None, true);
        let huge = "Query 18446744073709551615";
        assert!(is_default_sql_title(huge));
        assert!(!is_default_sql_title("Report"));
        assert!(tabs.set_title(session, &first, huge));
        tabs.new_sql_tab(session, None, None, true);
        assert_eq!(tabs.tabs(session)[1].title, huge);
    }
}
