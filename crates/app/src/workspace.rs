//! Last-session workspace persistence in `<config>/workspace.json`.
//!
//! The file records which connections were open, their tabs in strip order
//! (kind, table/title, SQL text), the active tab per session and the active
//! profile. Missing or unreadable files fall back to an empty workspace; writes
//! are atomic (temp file + rename) and best-effort, with the same robustness
//! as `prefs.rs`. Row counts, live stats and query results are runtime-only and
//! never persisted.
//!
//! The snapshot is written:
//! * on shutdown, before the core disconnects the sessions;
//! * debounced (at most about once per second) whenever the open tabs, active
//!   tab/session or restore queue changes, so a crash does not lose everything.
//!
//! The snapshot is saved even when `restoreSession` is off, so turning the
//! setting back on later restores the latest workspace. Restoring only runs
//! once per app run when the setting is on and the app is not in demo mode.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use db_core::{ConnectionProfile, TableRef};
use rune::Tx;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::state::AppState;
use crate::tabs::{Tab, TabKind, TabSpec};

const WORKSPACE_FILE_NAME: &str = "workspace.json";
const WORKSPACE_FILE_VERSION: u32 = 1;
/// Minimum interval between debounced workspace autosaves.
pub(crate) const WORKSPACE_SAVE_DEBOUNCE: Duration = Duration::from_millis(1000);

fn default_version() -> u32 {
    WORKSPACE_FILE_VERSION
}

/// Persisted tab kind (`"data"`, `"structure"` or `"sql"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TabKindSnapshot {
    #[default]
    Data,
    Structure,
    Sql,
}

/// One persisted tab. Live-only fields (`row_count`, `stats`, query results)
/// are intentionally absent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TabSnapshot {
    pub kind: TabKindSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_query_id: Option<Uuid>,
}

impl TabSnapshot {
    /// Snapshot `tab`, using `sql_text` (the live editor text when available)
    /// for SQL tabs. Returns `None` for non-restorable tabs (Welcome) or a
    /// table tab without a table reference.
    pub fn from_tab(tab: &Tab, sql_text: Option<&str>) -> Option<Self> {
        let kind = match tab.kind {
            TabKind::Data => TabKindSnapshot::Data,
            TabKind::Structure => TabKindSnapshot::Structure,
            TabKind::Sql => TabKindSnapshot::Sql,
            TabKind::Welcome => return None,
        };
        let (schema, table) = match kind {
            TabKindSnapshot::Sql => (None, None),
            _ => {
                let table = tab.table.as_ref()?;
                (Some(table.schema.clone()), Some(table.name.clone()))
            }
        };
        let sql = if kind == TabKindSnapshot::Sql {
            Some(
                sql_text
                    .map(str::to_string)
                    .or_else(|| tab.sql.clone())
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        Some(Self {
            kind,
            schema,
            table,
            title: tab.title.clone(),
            sql,
            saved_query_id: tab.saved_query,
        })
    }

    /// Convert to a restorable tab spec. Table tabs without both schema and
    /// table names are skipped (return `None`).
    pub fn to_spec(&self) -> Option<TabSpec> {
        match self.kind {
            TabKindSnapshot::Data | TabKindSnapshot::Structure => {
                let schema = self.schema.as_deref()?.trim();
                let name = self.table.as_deref()?.trim();
                if schema.is_empty() || name.is_empty() {
                    return None;
                }
                let table = TableRef {
                    schema: schema.to_string(),
                    name: name.to_string(),
                };
                let kind = if self.kind == TabKindSnapshot::Data {
                    TabKind::Data
                } else {
                    TabKind::Structure
                };
                let title = if self.title.trim().is_empty() {
                    format!("{}.{}", table.schema, table.name)
                } else {
                    self.title.clone()
                };
                Some(TabSpec {
                    kind,
                    table: Some(table),
                    title,
                    sql: None,
                    saved_query: None,
                })
            }
            TabKindSnapshot::Sql => Some(TabSpec {
                kind: TabKind::Sql,
                table: None,
                title: self.title.clone(),
                sql: Some(self.sql.clone().unwrap_or_default()),
                saved_query: self.saved_query_id,
            }),
        }
    }
}

/// One persisted connection and its tabs in strip order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub profile_id: Uuid,
    pub tabs: Vec<TabSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_index: Option<usize>,
}

impl SessionSnapshot {
    /// Restorable tab specs plus the adjusted active index (invalid tabs are
    /// skipped, so the original index may shift).
    pub fn restore_plan(&self) -> (Vec<TabSpec>, Option<usize>) {
        let mut specs = Vec::new();
        let mut active = None;
        for (index, tab) in self.tabs.iter().enumerate() {
            if let Some(spec) = tab.to_spec() {
                if self.active_index == Some(index) {
                    active = Some(specs.len());
                }
                specs.push(spec);
            }
        }
        (specs, active)
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Whether the startup restore queue should run for this launch.
///
/// Restores when `restoreSession` is enabled or when the previous run quit for
/// an update restart (`restoreOnNextStart` one-shot flag). Demo mode never
/// restores.
pub fn should_restore(restore_session: bool, update_restart: bool, demo_mode: bool) -> bool {
    !demo_mode && (restore_session || update_restart)
}

/// Complete persisted workspace: ordered sessions plus the active profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkspaceSnapshot {
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_profile_id: Option<Uuid>,
    pub sessions: Vec<SessionSnapshot>,
    /// One-shot flag set before an update restart: the next launch always
    /// restores the saved tabs, even if `restoreSession` is off, and then
    /// clears and persists it. Omitted from the JSON when `false`, so existing
    /// `workspace.json` files and older readers remain compatible.
    #[serde(default, skip_serializing_if = "is_false")]
    pub restore_on_next_start: bool,
}

impl Default for WorkspaceSnapshot {
    fn default() -> Self {
        Self {
            version: default_version(),
            active_profile_id: None,
            sessions: Vec::new(),
            restore_on_next_start: false,
        }
    }
}

impl WorkspaceSnapshot {
    /// Path of `workspace.json` inside `config_dir`.
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join(WORKSPACE_FILE_NAME)
    }

    /// Load the workspace snapshot, falling back to an empty workspace when the
    /// file is missing or invalid.
    pub fn load(config_dir: &Path) -> Self {
        let path = Self::path(config_dir);
        match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<WorkspaceSnapshot>(&text) {
                Ok(mut snapshot) => {
                    snapshot.version = WORKSPACE_FILE_VERSION;
                    snapshot
                        .sessions
                        .retain(|session| session.profile_id != Uuid::nil());
                    snapshot
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        path = %path.display(),
                        "ignoring invalid workspace.json; not restoring last session"
                    );
                    WorkspaceSnapshot::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => WorkspaceSnapshot::default(),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    "could not read workspace.json; not restoring last session"
                );
                WorkspaceSnapshot::default()
            }
        }
    }

    /// Persist the snapshot atomically (best-effort: errors are logged, not
    /// surfaced).
    pub fn save(&self, config_dir: &Path) {
        let path = Self::path(config_dir);
        if let Err(err) = self.save_inner(&path) {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "failed to persist workspace.json"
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

/// Runtime state for the once-per-run restore of `workspace.json`.
#[derive(Default)]
pub struct WorkspaceRestore {
    /// Snapshot entries whose profiles still exist in the saved profile list.
    /// Kept while the queue is unfinished so pending/failed entries are not
    /// dropped by intermediate autosaves.
    preserved: Vec<SessionSnapshot>,
    /// Sessions still waiting to be reconnected, in snapshot order.
    pending: Vec<SessionSnapshot>,
    /// Session whose restore connect is currently in flight.
    connecting: Option<SessionSnapshot>,
    /// Snapshot `activeProfileId` to focus once the queue finishes.
    target_profile: Option<Uuid>,
    started: bool,
    finished: bool,
    revision: u64,
}

impl WorkspaceRestore {
    pub fn from_snapshot(snapshot: WorkspaceSnapshot) -> Self {
        let preserved = snapshot.sessions;
        let finished = preserved.is_empty();
        Self {
            preserved,
            pending: Vec::new(),
            connecting: None,
            target_profile: snapshot.active_profile_id,
            started: false,
            finished,
            revision: 0,
        }
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn started(&self) -> bool {
        self.started
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    pub fn is_active(&self) -> bool {
        self.started && !self.finished
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn target_profile(&self) -> Option<Uuid> {
        self.target_profile
    }

    pub fn connecting_profile(&self) -> Option<Uuid> {
        self.connecting.as_ref().map(|entry| entry.profile_id)
    }

    pub fn peek_pending(&self) -> Option<&SessionSnapshot> {
        self.pending.first()
    }

    /// Start the restore queue once profiles are loaded. Deleted profiles are
    /// skipped; duplicate profile entries keep the first one. A disabled
    /// restore drops the pending/failed entries (the snapshot keeps saving
    /// live sessions only).
    pub fn start(&mut self, profiles: &[ConnectionProfile], enabled: bool) {
        if self.started {
            return;
        }
        self.started = true;
        self.bump();
        if !enabled {
            self.pending.clear();
            self.preserved.clear();
            self.connecting = None;
            self.finished = true;
            return;
        }
        let existing: HashSet<Uuid> = profiles.iter().map(|profile| profile.id).collect();
        let mut seen = HashSet::new();
        let filtered: Vec<SessionSnapshot> = self
            .preserved
            .iter()
            .filter(|session| existing.contains(&session.profile_id))
            .filter(|session| seen.insert(session.profile_id))
            .cloned()
            .collect();
        self.preserved = filtered.clone();
        self.pending = filtered;
        if self.pending.is_empty() {
            self.preserved.clear();
            self.finished = true;
        }
    }

    /// Remove the next pending entry to issue its restore connect.
    pub fn start_connecting(&mut self) -> Option<SessionSnapshot> {
        if self.connecting.is_some() || self.pending.is_empty() {
            return None;
        }
        let entry = self.pending.remove(0);
        self.connecting = Some(entry.clone());
        self.bump();
        Some(entry)
    }

    pub fn pop_pending(&mut self) -> Option<SessionSnapshot> {
        if self.pending.is_empty() {
            return None;
        }
        let entry = self.pending.remove(0);
        self.bump();
        Some(entry)
    }

    pub fn take_connecting(&mut self) -> Option<SessionSnapshot> {
        let entry = self.connecting.take()?;
        self.bump();
        Some(entry)
    }

    /// Put an in-flight restore entry back at the front of the queue (a manual
    /// connect superseded its `Latest` connect result).
    pub fn requeue_connecting(&mut self) {
        if let Some(entry) = self.connecting.take() {
            self.pending.insert(0, entry);
            self.bump();
        }
    }

    /// Stop restoring remaining queued sessions (setting turned off mid-run).
    pub fn cancel_pending(&mut self) {
        let had_work = !self.pending.is_empty() || !self.preserved.is_empty() || !self.finished;
        self.pending.clear();
        self.preserved.clear();
        self.finished = true;
        if had_work {
            self.bump();
        }
    }

    /// Drop one profile's pending/preserved snapshot entry (explicit disconnect
    /// or deleted profile).
    pub fn forget_profile(&mut self, profile_id: Uuid) {
        let before_pending = self.pending.len();
        let before_preserved = self.preserved.len();
        self.pending.retain(|entry| entry.profile_id != profile_id);
        self.preserved
            .retain(|entry| entry.profile_id != profile_id);
        let was_connecting = self
            .connecting
            .as_ref()
            .is_some_and(|entry| entry.profile_id == profile_id);
        if was_connecting {
            self.connecting = None;
        }
        if before_pending != self.pending.len()
            || before_preserved != self.preserved.len()
            || was_connecting
        {
            self.bump();
        }
    }

    pub fn preserved_sessions(&self) -> &[SessionSnapshot] {
        &self.preserved
    }

    /// Mark the queue finished; failed/unconnected entries are no longer
    /// preserved in later snapshots.
    pub fn finish(&mut self) {
        self.pending.clear();
        self.connecting = None;
        self.preserved.clear();
        self.finished = true;
        self.bump();
    }
}

/// Lightweight signature used to detect workspace changes for debounced
/// autosaves without rebuilding the snapshot on every poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkspaceSignature {
    revision: u64,
    sessions: Vec<Uuid>,
    active_profile: Option<Uuid>,
    active_tab: Option<String>,
    restore_revision: u64,
    restore_finished: bool,
}

impl AppState {
    /// Build the workspace snapshot from live sessions and their tabs. While
    /// the restore queue is unfinished, snapshot entries for profiles that are
    /// still pending or failed are preserved (in original order) so autosaves
    /// do not drop them; restored/live sessions replace their entries.
    pub fn workspace_snapshot(&self) -> WorkspaceSnapshot {
        let live = self.live_session_snapshots();
        let mut snapshot = WorkspaceSnapshot {
            active_profile_id: self.conn.active().map(|session| session.profile_id),
            restore_on_next_start: self.restore_on_next_start,
            ..WorkspaceSnapshot::default()
        };
        if self.restore.finished() {
            snapshot.sessions = live;
            return snapshot;
        }
        let mut used_live = vec![false; live.len()];
        for preserved in self.restore.preserved_sessions() {
            if let Some(index) = live
                .iter()
                .position(|entry| entry.profile_id == preserved.profile_id)
            {
                if !used_live[index] {
                    snapshot.sessions.push(live[index].clone());
                    used_live[index] = true;
                }
            } else {
                snapshot.sessions.push(preserved.clone());
            }
        }
        for (index, entry) in live.iter().enumerate() {
            if !used_live[index] {
                snapshot.sessions.push(entry.clone());
            }
        }
        if snapshot.active_profile_id.is_none() {
            snapshot.active_profile_id = self.restore.target_profile();
        }
        snapshot
    }

    /// Write `workspace.json` now (best-effort).
    pub fn save_workspace_snapshot(&self) {
        self.workspace_snapshot().save(&self.config_dir);
    }

    fn live_session_snapshots(&self) -> Vec<SessionSnapshot> {
        self.conn
            .sessions
            .iter()
            .map(|session| {
                let tabs = self.tabs.tabs(session.session_id);
                let active_id = self.tabs.active_id(session.session_id);
                let mut active_index = None;
                let mut tab_snapshots = Vec::with_capacity(tabs.len());
                for tab in tabs {
                    if active_id == Some(tab.id.as_str()) {
                        active_index = Some(tab_snapshots.len());
                    }
                    let sql_text = if tab.kind == TabKind::Sql {
                        self.sql_tabs
                            .get(&tab.id)
                            .map(|state| state.edit.text.as_str())
                            .or(tab.sql.as_deref())
                    } else {
                        None
                    };
                    if let Some(snapshot) = TabSnapshot::from_tab(tab, sql_text) {
                        tab_snapshots.push(snapshot);
                    }
                }
                SessionSnapshot {
                    profile_id: session.profile_id,
                    tabs: tab_snapshots,
                    active_index,
                }
            })
            .collect()
    }

    fn workspace_signature(&self) -> WorkspaceSignature {
        WorkspaceSignature {
            revision: self.tabs.revision(),
            sessions: self
                .conn
                .sessions
                .iter()
                .map(|session| session.profile_id)
                .collect(),
            active_profile: self.conn.active().map(|session| session.profile_id),
            active_tab: self.active_tab_id().map(str::to_string),
            restore_revision: self.restore.revision(),
            restore_finished: self.restore.finished(),
        }
    }

    /// Advance the one-time restore queue and the debounced workspace save.
    pub(crate) fn poll_workspace(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;

        if !self.restore.started()
            && self.conn.profiles_loaded
            && self.conn.profiles_error.is_none()
        {
            let enabled = should_restore(
                self.prefs.restore_session,
                self.update_restore,
                self.demo_mode,
            );
            self.restore.start(&self.conn.profiles, enabled);
            // One-shot update-restart flag: clear and persist it now that the
            // restore decision has been made (same restore path as normal).
            if self.restore_on_next_start {
                self.restore_on_next_start = false;
                self.save_workspace_snapshot();
            }
            if self.workspace_saved_sig.is_none() {
                self.workspace_saved_sig = Some(self.workspace_signature());
            }
        }
        if !self.restore.started() {
            return changed;
        }
        if !self.prefs.restore_session && !self.update_restore && self.restore.is_active() {
            self.restore.cancel_pending();
            changed = true;
        }
        changed |= self.poll_restore_queue();

        let signature = self.workspace_signature();
        if self.workspace_saved_sig.is_none() {
            self.workspace_saved_sig = Some(signature);
            return changed;
        }
        if self.workspace_saved_sig.as_ref() != Some(&signature)
            && self.workspace_save_due.is_none()
        {
            self.workspace_save_due = Some(now + WORKSPACE_SAVE_DEBOUNCE.as_secs_f64());
            tx.wake_after_key(self.workspace_save_wake, WORKSPACE_SAVE_DEBOUNCE);
            changed = true;
        }
        if let Some(due) = self.workspace_save_due
            && now >= due
        {
            self.workspace_save_due = None;
            if self.workspace_saved_sig.as_ref() != Some(&signature) {
                self.save_workspace_snapshot();
            }
            self.workspace_saved_sig = Some(signature);
        }
        changed
    }

    fn poll_restore_queue(&mut self) -> bool {
        if !self.restore.is_active() {
            return false;
        }
        let mut changed = false;
        loop {
            if self.restore.connecting_profile().is_some() {
                break;
            }
            // A manual connect is in flight: pause the queue until it lands.
            if self.conn.connecting_profile.is_some() {
                break;
            }
            let Some(entry) = self.restore.peek_pending().cloned() else {
                self.restore.finish();
                changed = true;
                if let Some(profile_id) = self.restore.target_profile()
                    && let Some(session_id) = self
                        .conn
                        .session_for_profile(profile_id)
                        .map(|session| session.session_id)
                {
                    self.activate_session(session_id);
                }
                break;
            };
            if let Some(session_id) = self
                .conn
                .session_for_profile(entry.profile_id)
                .map(|session| session.session_id)
            {
                // The user connected this profile manually while restoring;
                // restore its saved tabs unless the session already has tabs.
                self.restore.pop_pending();
                if self.tabs.tabs(session_id).is_empty() {
                    self.apply_restore_tabs(session_id, &entry);
                }
                changed = true;
                continue;
            }
            self.restore.start_connecting();
            self.connect_profile(entry.profile_id);
            changed = true;
            break;
        }
        changed
    }

    /// Bookkeeping when a connect result lands: returns the snapshot entry when
    /// the result belongs to the restore queue. If a manual connect superseded
    /// the restore connect (`Latest` is latest-wins), the queued entry is put
    /// back at the front so it is retried afterwards.
    pub(crate) fn begin_restore_connect_result(
        &mut self,
        profile_id: Uuid,
    ) -> Option<SessionSnapshot> {
        let connecting = self.restore.connecting_profile();
        if connecting == Some(profile_id) {
            self.restore.take_connecting()
        } else {
            if connecting.is_some() {
                self.restore.requeue_connecting();
            }
            None
        }
    }

    /// Recreate the saved tabs in a restored session and create their view
    /// states when it is the active session.
    pub(crate) fn apply_restore_tabs(&mut self, session_id: Uuid, entry: &SessionSnapshot) {
        let (mut specs, active_index) = entry.restore_plan();
        // A saved query may have been renamed since the snapshot was written.
        for spec in &mut specs {
            if let Some(query) = spec.saved_query.and_then(|id| self.saved_queries.get(id)) {
                spec.title = query.name.clone();
            }
        }
        self.tabs
            .restore_session_tabs(session_id, specs, active_index);
        self.ensure_tab_states();
    }

    /// Forget a profile's pending/preserved snapshot entry (explicit disconnect
    /// or deleted profile).
    pub(crate) fn restore_forget_profile(&mut self, profile_id: Uuid) {
        self.restore.forget_profile(profile_id);
    }

    /// Cancel remaining queued restores when the setting is turned off. An
    /// update-restart restore keeps running regardless of the setting.
    pub(crate) fn cancel_restore_pending(&mut self) {
        if !self.update_restore && self.restore.is_active() {
            self.restore.cancel_pending();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tabs::Tabs;

    fn table(schema: &str, name: &str) -> TableRef {
        TableRef {
            schema: schema.into(),
            name: name.into(),
        }
    }

    #[test]
    fn workspace_snapshot_serializes_and_round_trips() {
        let profile_a = Uuid::from_u128(0x1111);
        let profile_b = Uuid::from_u128(0x2222);
        let snapshot = WorkspaceSnapshot {
            version: WORKSPACE_FILE_VERSION,
            active_profile_id: Some(profile_b),
            sessions: vec![
                SessionSnapshot {
                    profile_id: profile_a,
                    tabs: vec![
                        TabSnapshot {
                            kind: TabKindSnapshot::Data,
                            schema: Some("public".into()),
                            table: Some("orders".into()),
                            title: "public.orders".into(),
                            sql: None,
                            saved_query_id: None,
                        },
                        TabSnapshot {
                            kind: TabKindSnapshot::Structure,
                            schema: Some("public".into()),
                            table: Some("orders".into()),
                            title: "public.orders".into(),
                            sql: None,
                            saved_query_id: None,
                        },
                        TabSnapshot {
                            kind: TabKindSnapshot::Sql,
                            schema: None,
                            table: None,
                            title: "Query 4".into(),
                            sql: Some("SELECT 1;".into()),
                            saved_query_id: None,
                        },
                    ],
                    active_index: Some(2),
                },
                SessionSnapshot {
                    profile_id: profile_b,
                    tabs: Vec::new(),
                    active_index: None,
                },
            ],
            restore_on_next_start: false,
        };
        let json = serde_json::to_string(&snapshot).expect("serialize workspace");
        assert!(json.contains("\"activeProfileId\""), "json: {json}");
        assert!(json.contains("\"profileId\""), "json: {json}");
        assert!(json.contains("\"kind\":\"sql\""), "json: {json}");
        assert!(json.contains("\"activeIndex\":2"), "json: {json}");
        assert!(!json.contains("rowCount"), "no row counts: {json}");
        assert!(!json.contains("stats"), "no stats: {json}");
        let back: WorkspaceSnapshot = serde_json::from_str(&json).expect("deserialize workspace");
        assert_eq!(back.version, WORKSPACE_FILE_VERSION);
        assert_eq!(back.active_profile_id, Some(profile_b));
        assert_eq!(back.sessions.len(), 2);
        assert_eq!(back.sessions[0].profile_id, profile_a);
        assert_eq!(back.sessions[0].tabs.len(), 3);
        assert_eq!(back.sessions[0].tabs[0].kind, TabKindSnapshot::Data);
        assert_eq!(back.sessions[0].tabs[2].sql.as_deref(), Some("SELECT 1;"));
        assert_eq!(back.sessions[0].active_index, Some(2));
        assert!(back.sessions[1].tabs.is_empty());
    }

    #[test]
    fn missing_and_invalid_workspace_files_load_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = WorkspaceSnapshot::load(dir.path());
        assert!(missing.sessions.is_empty());
        assert_eq!(missing.version, WORKSPACE_FILE_VERSION);
        assert!(missing.active_profile_id.is_none());

        std::fs::write(WorkspaceSnapshot::path(dir.path()), "{ not json").expect("write invalid");
        let invalid = WorkspaceSnapshot::load(dir.path());
        assert!(invalid.sessions.is_empty());
        assert_eq!(invalid.version, WORKSPACE_FILE_VERSION);

        // Missing fields use serde defaults; nil profile ids are dropped.
        let profile = Uuid::from_u128(0x3333);
        std::fs::write(
            WorkspaceSnapshot::path(dir.path()),
            format!(
                r#"{{"sessions":[{{"profileId":"{profile}"}},{{"profileId":"00000000-0000-0000-0000-000000000000"}}]}}"#
            ),
        )
        .expect("write partial");
        let partial = WorkspaceSnapshot::load(dir.path());
        assert_eq!(partial.sessions.len(), 1);
        assert_eq!(partial.sessions[0].profile_id, profile);
        assert!(partial.sessions[0].tabs.is_empty());
        assert!(partial.sessions[0].active_index.is_none());
        assert_eq!(partial.version, WORKSPACE_FILE_VERSION);
    }

    #[test]
    fn workspace_file_saves_atomically_and_loads_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let profile = Uuid::from_u128(0x4444);
        let snapshot = WorkspaceSnapshot {
            active_profile_id: Some(profile),
            sessions: vec![SessionSnapshot {
                profile_id: profile,
                tabs: vec![TabSnapshot {
                    kind: TabKindSnapshot::Sql,
                    schema: None,
                    table: None,
                    title: "Query 1".into(),
                    sql: Some("SELECT 2;".into()),
                    saved_query_id: None,
                }],
                active_index: Some(0),
            }],
            ..WorkspaceSnapshot::default()
        };
        snapshot.save(dir.path());
        assert!(WorkspaceSnapshot::path(dir.path()).exists());
        assert!(!dir.path().join("workspace.json.tmp").exists());
        let loaded = WorkspaceSnapshot::load(dir.path());
        assert_eq!(loaded.active_profile_id, Some(profile));
        assert_eq!(loaded.sessions, snapshot.sessions);
    }

    #[test]
    fn saved_query_link_round_trips_and_legacy_json_loads() {
        let session = Uuid::new_v4();
        let query = Uuid::from_u128(0x6666);
        let mut tabs = Tabs::default();
        let id = tabs.new_sql_tab(session, Some("SELECT 1".into()), None, true);
        tabs.set_saved_query(session, &id, Some(query));

        let snapshot = TabSnapshot::from_tab(&tabs.tabs(session)[0], None).expect("snapshot");
        let json = serde_json::to_string(&snapshot).expect("serialize tab");
        assert!(json.contains("\"savedQueryId\""), "json: {json}");
        let back: TabSnapshot = serde_json::from_str(&json).expect("deserialize tab");
        let mut restored = Tabs::default();
        let spec = back.to_spec().expect("spec");
        assert!(restored.restore_session_tabs(session, vec![spec], Some(0)));
        assert_eq!(restored.tabs(session)[0].saved_query, Some(query));

        let legacy: TabSnapshot =
            serde_json::from_str(r#"{"kind":"sql","title":"Query 1","sql":"SELECT 1"}"#)
                .expect("legacy tab");
        assert_eq!(legacy.saved_query_id, None);
        assert_eq!(legacy.to_spec().expect("spec").saved_query, None);
        let unlinked = serde_json::to_string(&legacy).expect("serialize legacy");
        assert!(!unlinked.contains("savedQueryId"), "json: {unlinked}");
    }

    #[test]
    fn restore_plan_skips_invalid_tabs_and_adjusts_active_index() {
        let snapshot = SessionSnapshot {
            profile_id: Uuid::from_u128(0x5555),
            tabs: vec![
                TabSnapshot {
                    kind: TabKindSnapshot::Data,
                    schema: None,
                    table: None,
                    title: "broken".into(),
                    sql: None,
                    saved_query_id: None,
                },
                TabSnapshot {
                    kind: TabKindSnapshot::Data,
                    schema: Some("public".into()),
                    table: Some("users".into()),
                    title: "public.users".into(),
                    sql: None,
                    saved_query_id: None,
                },
                TabSnapshot {
                    kind: TabKindSnapshot::Sql,
                    schema: None,
                    table: None,
                    title: "Query 2".into(),
                    sql: Some("SELECT 1".into()),
                    saved_query_id: None,
                },
            ],
            active_index: Some(2),
        };
        let (specs, active) = snapshot.restore_plan();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].kind, TabKind::Data);
        assert_eq!(specs[0].table, Some(table("public", "users")));
        assert_eq!(specs[1].kind, TabKind::Sql);
        assert_eq!(active, Some(1));
    }

    #[test]
    fn snapshot_is_built_from_open_tabs_and_prefers_editor_text() {
        let mut state = crate::test_support::demo_state();
        let local = crate::test_support::demo_session_id();
        state
            .tabs
            .open_table_tab(local, TabKind::Data, table("public", "orders"), Some(42));
        let sql_id = state
            .tabs
            .new_sql_tab(local, Some("SELECT 1;".into()), None, true);
        // Simulate an editor edit whose live text differs from tab.sql: the
        // snapshot must read the latest editor text.
        let mut sql_state = crate::sql_tab::SqlTabState::new(
            sql_id.clone(),
            local,
            "SELECT 2;".into(),
            state.prefs.sql_split,
            true,
            None,
        );
        sql_state.edit.replace_text("SELECT 2;");
        state.sql_tabs.insert(sql_id.clone(), sql_state);

        let snapshot = state.workspace_snapshot();
        assert_eq!(
            snapshot.active_profile_id,
            Some(crate::test_support::demo_profile_id())
        );
        assert_eq!(snapshot.sessions.len(), 1);
        let session = &snapshot.sessions[0];
        assert_eq!(session.profile_id, crate::test_support::demo_profile_id());
        assert_eq!(session.tabs.len(), 2);
        assert_eq!(session.tabs[0].kind, TabKindSnapshot::Data);
        assert_eq!(session.tabs[0].schema.as_deref(), Some("public"));
        assert_eq!(session.tabs[0].table.as_deref(), Some("orders"));
        assert_eq!(session.tabs[1].kind, TabKindSnapshot::Sql);
        assert_eq!(session.tabs[1].sql.as_deref(), Some("SELECT 2;"));
        assert_eq!(session.active_index, Some(1));

        // Saving writes the file next to the other config files.
        state.save_workspace_snapshot();
        let loaded = WorkspaceSnapshot::load(&state.config_dir);
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.sessions[0].tabs.len(), 2);
    }

    #[test]
    fn restore_queue_skips_deleted_profiles_and_forgets_disconnects() {
        let keep = Uuid::from_u128(0xaaaa);
        let deleted = Uuid::from_u128(0xbbbb);
        let snapshot = WorkspaceSnapshot {
            active_profile_id: Some(keep),
            sessions: vec![
                SessionSnapshot {
                    profile_id: deleted,
                    tabs: Vec::new(),
                    active_index: None,
                },
                SessionSnapshot {
                    profile_id: keep,
                    tabs: Vec::new(),
                    active_index: None,
                },
            ],
            ..WorkspaceSnapshot::default()
        };
        let mut restore = WorkspaceRestore::from_snapshot(snapshot);
        let profiles = vec![ConnectionProfile {
            id: keep,
            name: "keep".into(),
            kind: db_core::DbKind::Postgres,
            host: "localhost".into(),
            port: 5432,
            database: "db".into(),
            username: "user".into(),
            ssl: db_core::SslConfig::default(),
            read_only: true,
            statement_timeout_ms: db_core::DEFAULT_STATEMENT_TIMEOUT_MS,
            connect_timeout_ms: db_core::DEFAULT_CONNECT_TIMEOUT_MS,
            tab_label: None,
            tab_color: None,
            ssh_tunnel: None,
        }];
        restore.start(&profiles, true);
        assert!(restore.is_active());
        assert_eq!(restore.preserved_sessions().len(), 1);
        assert_eq!(
            restore.peek_pending().map(|entry| entry.profile_id),
            Some(keep)
        );
        restore.forget_profile(keep);
        assert!(restore.peek_pending().is_none());
        restore.finish();
        assert!(restore.finished());
    }

    #[test]
    fn restore_on_next_start_round_trips_and_is_omitted_when_false() {
        let mut snapshot = WorkspaceSnapshot::default();
        let json = serde_json::to_string(&snapshot).expect("serialize default");
        assert!(
            !json.contains("restoreOnNextStart"),
            "false flag is omitted: {json}"
        );
        let back: WorkspaceSnapshot = serde_json::from_str(&json).expect("deserialize default");
        assert!(!back.restore_on_next_start);

        snapshot.restore_on_next_start = true;
        snapshot.sessions.push(SessionSnapshot {
            profile_id: Uuid::from_u128(0x6666),
            tabs: Vec::new(),
            active_index: None,
        });
        let json = serde_json::to_string(&snapshot).expect("serialize flagged");
        assert!(json.contains("\"restoreOnNextStart\":true"), "json: {json}");
        let back: WorkspaceSnapshot = serde_json::from_str(&json).expect("deserialize flagged");
        assert!(back.restore_on_next_start);
        assert_eq!(back.sessions, snapshot.sessions);

        // Older files without the field load with the flag off (file version stays 1).
        let legacy = format!(r#"{{"version":{},"sessions":[]}}"#, WORKSPACE_FILE_VERSION);
        let parsed: WorkspaceSnapshot = serde_json::from_str(&legacy).expect("legacy file");
        assert!(!parsed.restore_on_next_start);
        assert_eq!(parsed.version, WORKSPACE_FILE_VERSION);

        // Saved flag survives a file round trip.
        let dir = tempfile::tempdir().expect("tempdir");
        snapshot.save(dir.path());
        let loaded = WorkspaceSnapshot::load(dir.path());
        assert!(loaded.restore_on_next_start);
        assert_eq!(loaded.sessions, snapshot.sessions);
    }

    #[test]
    fn restore_decision_always_restores_after_update_restart() {
        // restoreSession on -> restore.
        assert!(should_restore(true, false, false));
        // restoreSession off, update restart flag set -> still restore.
        assert!(should_restore(false, true, false));
        // Both on -> restore.
        assert!(should_restore(true, true, false));
        // Both off -> no restore.
        assert!(!should_restore(false, false, false));
        // Demo mode never restores, even with the flag set.
        assert!(!should_restore(false, true, true));
        assert!(!should_restore(true, true, true));
    }

    #[test]
    fn restore_session_tabs_keeps_order_active_and_sql_counter() {
        let session = Uuid::new_v4();
        let mut tabs = Tabs::default();
        let specs = vec![
            TabSpec {
                kind: TabKind::Data,
                table: Some(table("public", "users")),
                title: "public.users".into(),
                sql: None,
                saved_query: None,
            },
            TabSpec {
                kind: TabKind::Sql,
                table: None,
                title: "Query 3".into(),
                sql: Some("SELECT 3;".into()),
                saved_query: None,
            },
            TabSpec {
                kind: TabKind::Structure,
                table: Some(table("public", "orders")),
                title: "public.orders".into(),
                sql: None,
                saved_query: None,
            },
            TabSpec {
                kind: TabKind::Sql,
                table: None,
                title: "Query 9".into(),
                sql: Some("SELECT 9;".into()),
                saved_query: None,
            },
        ];
        assert!(tabs.restore_session_tabs(session, specs, Some(1)));
        let restored = tabs.tabs(session);
        assert_eq!(restored.len(), 4);
        assert_eq!(
            restored
                .iter()
                .map(|tab| tab.id.as_str())
                .collect::<Vec<_>>(),
            vec!["tab-1", "tab-2", "tab-3", "tab-4"]
        );
        assert_eq!(restored[0].title, "public.users");
        assert_eq!(restored[0].kind, TabKind::Data);
        assert_eq!(restored[1].title, "Query 3");
        assert_eq!(restored[1].sql.as_deref(), Some("SELECT 3;"));
        assert_eq!(restored[2].kind, TabKind::Structure);
        assert_eq!(restored[3].sql.as_deref(), Some("SELECT 9;"));
        assert_eq!(tabs.active_id(session), Some("tab-2"));

        // New SQL tabs continue after the highest restored Query number.
        let next = tabs.new_sql_tab(session, None, None, true);
        let last = tabs.tabs(session).last().expect("new tab");
        assert_eq!(last.id, next);
        assert_eq!(last.title, "Query 10");
    }
}
