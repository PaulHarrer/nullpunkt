//! MCP UI integration: pure helpers ported from
//! `src/lib/mcp.ts` + `src/stores/mcpStore.ts`, the UI event sink that wakes the
//! Rune app through its `Waker`, and the proposal/activity/status state.
//!
//! Proposals are never executed here: the UI only lets the user insert or
//! replace them in the editor, where the normal Run path and guardrails apply.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use app_core::dto::{McpActivity, McpProposal, McpStatus, McpTabSnapshot, McpUiEvent};
use app_core::mcp::McpUiSink;
use rune::{Tx, WakeKey, Waker};
use uuid::Uuid;

use crate::i18n::I18N;
use crate::tabs::{Tab, TabKind};

pub const MAX_PROPOSALS_PER_TAB: usize = 50;
pub const MAX_ACTIVITY_ENTRIES: usize = 200;
pub const MIRROR_DEBOUNCE_MS: u64 = 300;

// ---------------------------------------------------------------------------
// Pure helpers (port of src/lib/mcp.ts)
// ---------------------------------------------------------------------------

/// Snapshot every SQL tab across all sessions for `mcp_sync_tabs`.
pub fn build_tab_snapshots<'a>(
    tabs: impl IntoIterator<Item = (Uuid, &'a Tab)>,
) -> Vec<McpTabSnapshot> {
    let mut snapshots = Vec::new();
    for (session_id, tab) in tabs {
        if tab.kind != TabKind::Sql {
            continue;
        }
        snapshots.push(McpTabSnapshot {
            tab_id: tab.id.clone(),
            session_id,
            title: tab.title.clone(),
            sql: tab.sql.clone().unwrap_or_default(),
        });
    }
    snapshots
}

/// Add a proposal to a tab's list (newest first, deduplicated by id), keeping
/// at most `max` entries and dropping the oldest ones.
pub fn add_proposal(list: &[McpProposal], proposal: McpProposal, max: usize) -> Vec<McpProposal> {
    if max == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(list.len() + 1);
    out.push(proposal.clone());
    out.extend(list.iter().filter(|entry| entry.id != proposal.id).cloned());
    out.truncate(max);
    out
}

/// Entry shape used by the activity list maintenance helpers (mirrors the
/// generic `{ id, at }` constraint in `mcp.ts`).
pub trait ActivityItem: Clone {
    fn entry_id(&self) -> u64;
    fn entry_at(&self) -> u64;
}

impl ActivityItem for McpActivity {
    fn entry_id(&self) -> u64 {
        self.id
    }

    fn entry_at(&self) -> u64 {
        self.at
    }
}

/// Prepend an activity entry (newest first, deduplicated by id), capped.
pub fn prepend_activity<T: ActivityItem>(list: &[T], entry: T, max: usize) -> Vec<T> {
    if max == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(list.len() + 1);
    out.push(entry.clone());
    out.extend(
        list.iter()
            .filter(|existing| existing.entry_id() != entry.entry_id())
            .cloned(),
    );
    out.truncate(max);
    out
}

/// Sort activity entries newest first (by timestamp, then id).
pub fn sort_activity<T: ActivityItem>(list: &[T]) -> Vec<T> {
    let mut out = list.to_vec();
    out.sort_by(|a, b| {
        b.entry_at()
            .cmp(&a.entry_at())
            .then_with(|| b.entry_id().cmp(&a.entry_id()))
    });
    out
}

/// Uppercase classification label shown on proposal badges.
pub fn classification_label(classification: &str) -> &'static str {
    match classification {
        "read" => "READ",
        "write" => "WRITE",
        _ => "OTHER",
    }
}

/// Badge tone for a proposal classification: READ accent, WRITE warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClassificationTone {
    Accent,
    Warning,
    Neutral,
}

pub fn classification_tone(classification: &str) -> ClassificationTone {
    match classification {
        "read" => ClassificationTone::Accent,
        "write" => ClassificationTone::Warning,
        _ => ClassificationTone::Neutral,
    }
}

/// Text to insert at byte position `pos` in `doc` when inserting a proposal.
/// Adds a blank line when the document is non-empty and the insertion point is
/// not at the start of a line (so pasted SQL never fuses with preceding text).
pub fn join_insert(doc: &str, pos: usize, text: &str) -> String {
    if doc.is_empty() {
        return text.to_string();
    }
    let clamped = pos.min(doc.len());
    if clamped == 0 {
        return text.to_string();
    }
    // Snap to a char boundary safely.
    let mut at = clamped;
    while at > 0 && !doc.is_char_boundary(at) {
        at -= 1;
    }
    if doc[..at].ends_with('\n') {
        return text.to_string();
    }
    format!("\n\n{text}")
}

/// Collapse whitespace into one line and truncate for compact previews.
pub fn one_line_preview(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = flat.chars().count();
    if char_count <= max {
        return flat;
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = flat.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn local_zoned(epoch_ms: u64) -> Option<jiff::Zoned> {
    let millis = i64::try_from(epoch_ms).ok()?;
    let timestamp = jiff::Timestamp::from_millisecond(millis).ok()?;
    Some(timestamp.to_zoned(jiff::tz::TimeZone::system()))
}

/// `HH:MM:SS` wall-clock time in the user's local timezone for activity
/// entries. Uses `jiff` (pure Rust, system tzdb; no OpenSSL).
pub fn format_time_of_day(epoch_ms: u64) -> String {
    if epoch_ms == 0 {
        return "—".to_string();
    }
    let Some(zoned) = local_zoned(epoch_ms) else {
        return "—".to_string();
    };
    jiff::fmt::strtime::format("%H:%M:%S", &zoned).unwrap_or_else(|_| "—".to_string())
}

/// Current wall-clock time in milliseconds.
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Compact relative time for proposals, falling back to a timestamp.
pub fn format_proposal_time(epoch_ms: u64, now: u64) -> String {
    format_proposal_time_in(I18N.locale(), epoch_ms, now)
}

/// [`format_proposal_time`] in `locale`.
pub fn format_proposal_time_in(locale: usize, epoch_ms: u64, now: u64) -> String {
    let ago = |one, other, count: u64| {
        let key = if count == 1 { one } else { other };
        rune_i18n::render(I18N.text_in(locale, key), &[("count", &count)])
    };
    if epoch_ms == 0 {
        return String::new();
    }
    let diff = now.saturating_sub(epoch_ms);
    if epoch_ms >= now || diff < 60_000 {
        return I18N
            .text_in(locale, tkey!("common.time.just_now"))
            .to_string();
    }
    let minutes = diff / 60_000;
    if minutes < 60 {
        return ago(
            tkey!("common.time.minutes_ago.one"),
            tkey!("common.time.minutes_ago.other"),
            minutes,
        );
    }
    let hours = minutes / 60;
    if hours < 24 {
        return ago(
            tkey!("common.time.hours_ago.one"),
            tkey!("common.time.hours_ago.other"),
            hours,
        );
    }
    match local_zoned(epoch_ms) {
        Some(zoned) => {
            let format = I18N.text_in(locale, tkey!("common.time.date_time_format"));
            jiff::fmt::strtime::format(format, &zoned).unwrap_or_else(|_| format!("{epoch_ms}"))
        }
        None => format!("{epoch_ms}"),
    }
}

// ---------------------------------------------------------------------------
// McpUiSink bridge: wakes the Rune UI through its Waker
// ---------------------------------------------------------------------------

/// Shared thread-safe queue + waker slot between the MCP backend tasks and the
/// UI thread. `McpState` emits events from Tokio/connection tasks; the sink
/// pushes them here and wakes the app, and `AppState::poll_mcp` drains them on
/// the UI thread. No polling loop is involved.
#[derive(Clone, Default)]
pub struct McpBridge {
    queue: Arc<Mutex<Vec<McpUiEvent>>>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl McpBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sink(&self) -> Arc<dyn McpUiSink> {
        Arc::new(McpSink {
            bridge: self.clone(),
        })
    }

    pub fn set_waker(&self, waker: Waker) {
        *self.waker.lock().unwrap_or_else(|err| err.into_inner()) = Some(waker);
    }

    /// Queue one event and wake the UI thread.
    pub fn push(&self, event: McpUiEvent) {
        self.queue
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(event);
        let waker = self
            .waker
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    /// Move all queued events out on the UI thread.
    pub fn drain(&self) -> Vec<McpUiEvent> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|err| err.into_inner()))
    }

    /// Drop queued events (used by deterministic demo scenes that seed UI
    /// state directly instead of replaying backend events).
    pub fn clear(&self) {
        self.queue
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
    }

    pub fn has_queued(&self) -> bool {
        !self
            .queue
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_empty()
    }
}

struct McpSink {
    bridge: McpBridge,
}

impl McpUiSink for McpSink {
    fn emit(&self, event: McpUiEvent) {
        self.bridge.push(event);
    }
}

// ---------------------------------------------------------------------------
// UI state
// ---------------------------------------------------------------------------

static NEXT_MCP_WAKE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_wake() -> WakeKey {
    WakeKey::new(NEXT_MCP_WAKE.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// MCP UI state: live status, proposal inbox per SQL tab,
/// unseen counts, panel collapse state and the activity log.
pub struct McpUiState {
    pub status: Option<McpStatus>,
    pub status_error: Option<String>,
    /// Newest first, capped at 200 entries.
    pub activity: Vec<McpActivity>,
    /// Proposals per tab id, newest first, capped at 50 per tab.
    pub proposals_by_tab: HashMap<String, Vec<McpProposal>>,
    pub unseen_by_tab: HashMap<String, usize>,
    pub panel_collapsed_by_tab: HashMap<String, bool>,
    /// Proposal ids whose long SQL preview is expanded.
    pub expanded_proposals: HashSet<Uuid>,
    /// Proposal id whose Copy button shows "Copied" until this clock time.
    pub copied_proposal: Option<(Uuid, f64)>,
    pub copied_wake: WakeKey,
    pub mirror_error: bool,
    pub now_ms: u64,
}

impl Default for McpUiState {
    fn default() -> Self {
        Self {
            status: None,
            status_error: None,
            activity: Vec::new(),
            proposals_by_tab: HashMap::new(),
            unseen_by_tab: HashMap::new(),
            panel_collapsed_by_tab: HashMap::new(),
            expanded_proposals: HashSet::new(),
            copied_proposal: None,
            copied_wake: next_wake(),
            mirror_error: false,
            now_ms: 0,
        }
    }
}

impl McpUiState {
    pub fn enabled(&self) -> bool {
        self.status.as_ref().is_some_and(|status| status.enabled)
    }

    pub fn proposals(&self, tab_id: &str) -> &[McpProposal] {
        self.proposals_by_tab
            .get(tab_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn unseen(&self, tab_id: &str) -> usize {
        self.unseen_by_tab.get(tab_id).copied().unwrap_or(0)
    }

    pub fn collapsed(&self, tab_id: &str) -> bool {
        self.panel_collapsed_by_tab
            .get(tab_id)
            .copied()
            .unwrap_or(false)
    }

    pub fn is_exposed(&self, profile_id: Option<Uuid>) -> bool {
        let Some(profile_id) = profile_id else {
            return false;
        };
        self.status
            .as_ref()
            .is_some_and(|status| status.exposed_profile_ids.contains(&profile_id))
    }
}

// ---------------------------------------------------------------------------
// AppState integration
// ---------------------------------------------------------------------------

impl crate::state::AppState {
    /// Subscribe the UI sink to `McpState`, capturing events emitted before the
    /// first frame and any prior activity ring-buffer entries.
    pub fn subscribe_mcp(&mut self) {
        let sink = self.mcp_bridge.sink();
        let _ = self.mcp.subscribe(sink);
        self.mcp_ui.activity = sort_activity(&self.mcp.activity())
            .into_iter()
            .take(MAX_ACTIVITY_ENTRIES)
            .collect();
    }

    pub fn attach_mcp_waker(&self, waker: Waker) {
        self.mcp_bridge.set_waker(waker);
    }

    /// Build the tab mirror snapshot for all SQL tabs across sessions.
    pub fn mcp_tab_snapshots(&self) -> Vec<McpTabSnapshot> {
        build_tab_snapshots(self.tabs.all_tabs())
    }

    /// Push every SQL tab snapshot to `McpState` immediately.
    pub fn sync_mcp_tabs_now(&self) {
        self.mcp.sync_tabs(self.mcp_tab_snapshots());
    }

    /// Debounce a tab mirror push (300 ms) while MCP is enabled.
    pub fn schedule_mcp_mirror(&mut self, now: f64, tx: &mut Tx) {
        if !self.mcp_ui.enabled() {
            return;
        }
        self.mcp_mirror_due = Some(now + MIRROR_DEBOUNCE_MS as f64 / 1000.0);
        tx.wake_after_key(
            self.mcp_mirror_wake,
            std::time::Duration::from_millis(MIRROR_DEBOUNCE_MS),
        );
    }

    /// Drop proposal/unseen/panel state for tabs that no longer exist.
    pub fn mcp_cleanup_tab_state(&mut self) -> bool {
        let live: HashSet<String> = self
            .tabs
            .all_tabs()
            .into_iter()
            .map(|(_, tab)| tab.id.clone())
            .collect();
        let mut changed = false;
        let before = self.mcp_ui.proposals_by_tab.len()
            + self.mcp_ui.unseen_by_tab.len()
            + self.mcp_ui.panel_collapsed_by_tab.len();
        self.mcp_ui
            .proposals_by_tab
            .retain(|tab_id, _| live.contains(tab_id));
        self.mcp_ui
            .unseen_by_tab
            .retain(|tab_id, _| live.contains(tab_id));
        self.mcp_ui
            .panel_collapsed_by_tab
            .retain(|tab_id, _| live.contains(tab_id));
        if before
            != self.mcp_ui.proposals_by_tab.len()
                + self.mcp_ui.unseen_by_tab.len()
                + self.mcp_ui.panel_collapsed_by_tab.len()
        {
            changed = true;
        }
        changed
    }

    fn apply_mcp_status(&mut self, status: McpStatus) -> bool {
        let was_enabled = self.mcp_ui.enabled();
        let is_enabled = status.enabled;
        self.mcp_ui.status = Some(status);
        self.mcp_ui.status_error = None;
        if !was_enabled && is_enabled {
            self.sync_mcp_tabs_now();
        } else if was_enabled && !is_enabled {
            self.mcp.sync_tabs(Vec::new());
        }
        true
    }

    fn handle_mcp_proposal(&mut self, proposal: McpProposal, _now: f64, _tx: &mut Tx) -> bool {
        let mut target_tab_id = proposal.tab_id.clone();
        let mut owner_session = target_tab_id
            .as_deref()
            .and_then(|id| self.tabs.session_of_tab(id));
        if owner_session.is_none() {
            let Some(session_id) = self
                .conn
                .sessions
                .iter()
                .find(|session| session.session_id == proposal.session_id)
                .map(|session| session.session_id)
            else {
                return false;
            };
            let title = proposal
                .title
                .clone()
                .unwrap_or_else(|| t!("common.tab.mcp_query").to_string());
            let tab_id = self.tabs.new_sql_tab(session_id, None, Some(title), false);
            target_tab_id = Some(tab_id);
            owner_session = Some(session_id);
        }
        let Some(tab_id) = target_tab_id else {
            return false;
        };
        let Some(owner_session) = owner_session else {
            return false;
        };
        let previous = self
            .mcp_ui
            .proposals_by_tab
            .get(&tab_id)
            .cloned()
            .unwrap_or_default();
        let next_list = add_proposal(&previous, proposal, MAX_PROPOSALS_PER_TAB);
        let active_session = self.conn.active_session;
        let active_tab = self.active_tab_id().map(str::to_string);
        let collapsed = self.mcp_ui.collapsed(&tab_id);
        let visible_now = active_session == Some(owner_session)
            && active_tab.as_deref() == Some(tab_id.as_str())
            && !collapsed;
        let next_unseen = if visible_now {
            0
        } else {
            self.mcp_ui.unseen(&tab_id) + 1
        };
        self.mcp_ui
            .proposals_by_tab
            .insert(tab_id.clone(), next_list);
        if next_unseen == 0 {
            self.mcp_ui.unseen_by_tab.remove(&tab_id);
        } else {
            self.mcp_ui.unseen_by_tab.insert(tab_id, next_unseen);
        }
        // Ensure the tab's SQL state exists right away so Insert works on the
        // same frame the proposal arrives.
        self.ensure_tab_states();
        true
    }

    fn apply_mcp_event(&mut self, event: McpUiEvent, _now: f64, tx: &mut Tx) -> bool {
        match event {
            McpUiEvent::Status { status } => self.apply_mcp_status(status),
            McpUiEvent::Activity { entry } => {
                self.mcp_ui.activity =
                    prepend_activity(&self.mcp_ui.activity, entry, MAX_ACTIVITY_ENTRIES);
                true
            }
            McpUiEvent::Proposal { proposal } => self.handle_mcp_proposal(proposal, _now, tx),
        }
    }

    /// Drain MCP events, advance the mirror debounce, expire copy notices and
    /// mark the visible SQL tab's proposals as seen. Called from `poll`.
    pub fn poll_mcp(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        self.mcp_ui.now_ms = now_millis();

        let revision = self.tabs.revision();
        if revision != self.mcp_seen_tab_rev {
            self.mcp_seen_tab_rev = revision;
            changed |= self.mcp_cleanup_tab_state();
            self.schedule_mcp_mirror(now, tx);
        }

        let events = self.mcp_bridge.drain();
        for event in events {
            changed |= self.apply_mcp_event(event, now, tx);
        }

        if let Some(due) = self.mcp_mirror_due {
            if !self.mcp_ui.enabled() {
                self.mcp_mirror_due = None;
            } else if now >= due {
                self.mcp_mirror_due = None;
                self.sync_mcp_tabs_now();
            }
        }

        if let Some((_, until)) = self.mcp_ui.copied_proposal
            && now >= until
        {
            self.mcp_ui.copied_proposal = None;
            changed = true;
        }

        // Mark the active SQL tab's proposals as seen when its panel is open.
        if let (Some(session), Some(tab_id)) = (
            self.conn.active_session,
            self.active_tab_id().map(str::to_string),
        ) && self
            .tabs
            .active_tab(session)
            .is_some_and(|tab| tab.kind == TabKind::Sql)
            && !self.mcp_ui.collapsed(&tab_id)
            && self.mcp_ui.unseen(&tab_id) > 0
        {
            self.mcp_ui.unseen_by_tab.remove(&tab_id);
            changed = true;
        }

        changed
    }

    pub fn mcp_toggle_panel(&mut self, tab_id: &str) {
        let next = !self.mcp_ui.collapsed(tab_id);
        self.mcp_ui
            .panel_collapsed_by_tab
            .insert(tab_id.to_string(), next);
    }

    pub fn mcp_toggle_proposal_expanded(&mut self, proposal_id: Uuid) {
        if !self.mcp_ui.expanded_proposals.remove(&proposal_id) {
            self.mcp_ui.expanded_proposals.insert(proposal_id);
        }
    }

    pub fn mcp_dismiss_proposal(&mut self, tab_id: &str, proposal_id: Uuid) {
        let Some(list) = self.mcp_ui.proposals_by_tab.get(tab_id) else {
            return;
        };
        let next: Vec<McpProposal> = list
            .iter()
            .filter(|entry| entry.id != proposal_id)
            .cloned()
            .collect();
        if next.len() == list.len() {
            return;
        }
        if next.is_empty() {
            self.mcp_ui.proposals_by_tab.remove(tab_id);
            self.mcp_ui.unseen_by_tab.remove(tab_id);
        } else {
            let unseen = self.mcp_ui.unseen(tab_id).min(next.len());
            self.mcp_ui
                .proposals_by_tab
                .insert(tab_id.to_string(), next);
            if unseen == 0 {
                self.mcp_ui.unseen_by_tab.remove(tab_id);
            } else {
                self.mcp_ui.unseen_by_tab.insert(tab_id.to_string(), unseen);
            }
        }
        self.mcp_ui.expanded_proposals.remove(&proposal_id);
        if self
            .mcp_ui
            .copied_proposal
            .is_some_and(|(id, _)| id == proposal_id)
        {
            self.mcp_ui.copied_proposal = None;
        }
    }

    pub fn mcp_clear_tab_proposals(&mut self, tab_id: &str) {
        if let Some(list) = self.mcp_ui.proposals_by_tab.remove(tab_id) {
            for proposal in list {
                self.mcp_ui.expanded_proposals.remove(&proposal.id);
            }
        }
        self.mcp_ui.unseen_by_tab.remove(tab_id);
    }

    pub fn mcp_copy_proposal(&mut self, tab_id: &str, proposal_id: Uuid, tx: &mut Tx) -> bool {
        let Some(sql) = self
            .mcp_ui
            .proposals_by_tab
            .get(tab_id)
            .and_then(|list| list.iter().find(|entry| entry.id == proposal_id))
            .map(|proposal| proposal.sql.clone())
        else {
            return false;
        };
        tx.copy(sql);
        self.mcp_ui.copied_proposal = Some((proposal_id, tx.clock() + 1.5));
        tx.wake_after_key(
            self.mcp_ui.copied_wake,
            std::time::Duration::from_millis(1500),
        );
        true
    }

    /// Insert or replace a proposal's SQL in the tab's editor (one undo step).
    pub fn mcp_apply_proposal(
        &mut self,
        tab_id: &str,
        proposal_id: Uuid,
        replace: bool,
        tx: &mut Tx,
    ) -> bool {
        let Some(sql) = self
            .mcp_ui
            .proposals_by_tab
            .get(tab_id)
            .and_then(|list| list.iter().find(|entry| entry.id == proposal_id))
            .map(|proposal| proposal.sql.clone())
        else {
            return false;
        };
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return false;
        };
        if replace {
            state.edit.replace_text(sql);
            let end = state.edit.text.len();
            state.edit.set_caret(end);
        } else {
            let doc = state.edit.text.clone();
            let (from, to) = state.edit.range();
            let insert = join_insert(&doc, from, &sql);
            state.edit.set_selection(from, to);
            state.edit.insert(&insert);
            let caret = from + insert.len();
            state.edit.set_caret(caret);
        }
        let text = state.edit.text.clone();
        let session_id = state.session_id;
        self.tabs.set_sql(session_id, tab_id, &text);
        let editor_key = format!("sql-editor-{tab_id}");
        tx.focus(editor_key, false);
        true
    }

    /// Update the active SQL tab's proposal state after changing panels/tabs.
    pub fn mcp_note_tab_activity(&mut self, now: f64, tx: &mut Tx) {
        self.schedule_mcp_mirror(now, tx);
    }
}

/// Convenience for callers that need the current wall-clock activity timestamp.
pub fn activity_now_millis() -> u64 {
    now_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tab(id: &str, kind: TabKind, title: &str, sql: Option<&str>) -> Tab {
        Tab {
            id: id.into(),
            kind,
            title: title.into(),
            table: None,
            sql: sql.map(str::to_string),
            saved_query: None,
            row_count: None,
            stats: None,
        }
    }

    fn proposal(id: &str) -> McpProposal {
        // Deterministic UUID from a short name for the cap/order tests.
        let mut bytes = [0u8; 16];
        for (index, byte) in id.as_bytes().iter().enumerate() {
            bytes[index % 16] = *byte;
        }
        McpProposal {
            id: Uuid::from_bytes(bytes),
            tab_id: Some("tab-1".into()),
            session_id: Uuid::nil(),
            open_new_tab: false,
            title: None,
            explanation: None,
            sql: "SELECT 1".into(),
            classification: "read".into(),
            dangers: Vec::new(),
            created_at: 1_700_000_000_000,
        }
    }

    #[test]
    fn build_tab_snapshots_filters_sql_tabs_across_sessions() {
        let session_1 = Uuid::from_u128(1);
        let session_2 = Uuid::from_u128(2);
        let tab_1 = make_tab("tab-1", TabKind::Sql, "Query 1", Some("SELECT 1"));
        let tab_2 = make_tab("tab-2", TabKind::Data, "public.users", None);
        let tab_3 = make_tab("tab-3", TabKind::Sql, "MCP query", None);
        let snapshots = build_tab_snapshots([
            (session_1, &tab_1),
            (session_1, &tab_2),
            (session_2, &tab_3),
        ]);
        assert_eq!(
            snapshots,
            vec![
                McpTabSnapshot {
                    tab_id: "tab-1".into(),
                    session_id: session_1,
                    title: "Query 1".into(),
                    sql: "SELECT 1".into(),
                },
                McpTabSnapshot {
                    tab_id: "tab-3".into(),
                    session_id: session_2,
                    title: "MCP query".into(),
                    sql: String::new(),
                },
            ]
        );
    }

    #[test]
    fn add_proposal_prepends_dedupes_and_caps() {
        let first = proposal("a");
        let second = proposal("b");
        let list = add_proposal(
            &add_proposal(&[], first, MAX_PROPOSALS_PER_TAB),
            second,
            MAX_PROPOSALS_PER_TAB,
        );
        let ids: Vec<Uuid> = list.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec![proposal("b").id, proposal("a").id]);

        let mut replaced = proposal("a");
        replaced.sql = "SELECT 2".into();
        let list = add_proposal(&[proposal("a")], replaced, MAX_PROPOSALS_PER_TAB);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].sql, "SELECT 2");

        let mut list: Vec<McpProposal> = Vec::new();
        for index in 0..5 {
            list = add_proposal(&list, proposal(&format!("p-{index}")), 3);
        }
        let ids: Vec<Uuid> = list.iter().map(|entry| entry.id).collect();
        assert_eq!(
            ids,
            vec![proposal("p-4").id, proposal("p-3").id, proposal("p-2").id]
        );

        let mut list: Vec<McpProposal> = Vec::new();
        for index in 0..55 {
            list = add_proposal(
                &list,
                proposal(&format!("p-{index}")),
                MAX_PROPOSALS_PER_TAB,
            );
        }
        assert_eq!(list.len(), MAX_PROPOSALS_PER_TAB);
        assert_eq!(list[0].id, proposal("p-54").id);
        assert_eq!(list[49].id, proposal("p-5").id);
        assert!(add_proposal(&[proposal("a")], proposal("b"), 0).is_empty());
    }

    #[test]
    fn classification_helpers_map_labels_and_tones() {
        assert_eq!(classification_label("read"), "READ");
        assert_eq!(classification_label("write"), "WRITE");
        assert_eq!(classification_label("other"), "OTHER");
        assert_eq!(classification_label("something-else"), "OTHER");
        assert_eq!(classification_tone("read"), ClassificationTone::Accent);
        assert_eq!(classification_tone("write"), ClassificationTone::Warning);
        assert_eq!(classification_tone("other"), ClassificationTone::Neutral);
    }

    #[test]
    fn join_insert_salts_blank_lines_only_mid_line() {
        assert_eq!(join_insert("", 0, "SELECT 1"), "SELECT 1");
        assert_eq!(join_insert("SELECT 1;", 0, "SELECT 2"), "SELECT 2");
        assert_eq!(join_insert("SELECT 1;\n", 10, "SELECT 2"), "SELECT 2");
        assert_eq!(join_insert("SELECT 1;", 9, "SELECT 2"), "\n\nSELECT 2");
        assert_eq!(
            join_insert("SELECT 1; -- note", 5, "SELECT 2"),
            "\n\nSELECT 2"
        );
        assert_eq!(join_insert("abc", 0, "x"), "x");
        assert_eq!(join_insert("abc", 99, "x"), "\n\nx");
    }

    #[derive(Clone)]
    struct Entry {
        id: u64,
        at: u64,
    }

    impl ActivityItem for Entry {
        fn entry_id(&self) -> u64 {
            self.id
        }
        fn entry_at(&self) -> u64 {
            self.at
        }
    }

    #[test]
    fn activity_helpers_prepend_dedupe_cap_and_sort() {
        let list = prepend_activity(
            &prepend_activity::<Entry>(&[], Entry { id: 1, at: 100 }, MAX_ACTIVITY_ENTRIES),
            Entry { id: 2, at: 200 },
            MAX_ACTIVITY_ENTRIES,
        );
        assert_eq!(
            list.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            vec![2, 1]
        );
        let deduped = prepend_activity(&list, Entry { id: 1, at: 150 }, MAX_ACTIVITY_ENTRIES);
        assert_eq!(
            deduped.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
        let capped = prepend_activity(&deduped, Entry { id: 3, at: 300 }, 2);
        assert_eq!(
            capped.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            vec![3, 1]
        );

        let sorted = sort_activity(&[
            Entry { id: 1, at: 100 },
            Entry { id: 3, at: 200 },
            Entry { id: 2, at: 200 },
        ]);
        assert_eq!(
            sorted.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            vec![3, 2, 1]
        );
    }

    #[test]
    fn activity_time_is_local_wall_clock_hh_mm_ss() {
        assert_eq!(format_time_of_day(0), "—");
        let text = format_time_of_day(1_700_000_000_000);
        assert_eq!(text.len(), 8, "HH:MM:SS: {text}");
        assert_eq!(text.matches(':').count(), 2);
        assert!(
            text.chars().all(|ch| ch.is_ascii_digit() || ch == ':'),
            "digits and colons only: {text}"
        );
    }

    #[test]
    fn preview_and_relative_time_helpers() {
        assert_eq!(
            one_line_preview("SELECT\n  *\nFROM t", 120),
            "SELECT * FROM t"
        );
        assert_eq!(one_line_preview("abcdefghij", 5), "abcd…");
        let now = 1_700_000_000_000u64;
        assert_eq!(format_proposal_time(now - 10_000, now), "just now");
        assert_eq!(format_proposal_time(now - 5 * 60_000, now), "5m ago");
        assert_eq!(format_proposal_time(now - 3 * 3_600_000, now), "3h ago");
        assert_eq!(format_proposal_time(0, now), "");
    }

    #[test]
    fn relative_and_absolute_times_in_german() {
        use crate::i18n::{DE, EN};
        let now = 1_700_000_000_000u64;
        let german = |age: u64| format_proposal_time_in(DE, now - age, now);
        assert_eq!(german(10_000), "gerade eben");
        assert_eq!(german(60_000), "vor 1 Min.");
        assert_eq!(german(5 * 60_000), "vor 5 Min.");
        assert_eq!(german(3 * 3_600_000), "vor 3 Std.");

        // Shapes only: the wall clock depends on the local time zone.
        let shape = |locale| -> String {
            format_proposal_time_in(locale, now - 48 * 3_600_000, now)
                .chars()
                .map(|ch| if ch.is_ascii_digit() { '0' } else { ch })
                .collect()
        };
        assert_eq!(shape(EN), "0000-00-00 00:00");
        assert_eq!(shape(DE), "00.00.0000 00:00");
    }

    #[test]
    fn sink_forwards_events_and_drains_them() {
        let bridge = McpBridge::new();
        let sink = bridge.sink();
        sink.emit(McpUiEvent::Activity {
            entry: McpActivity {
                id: 7,
                at: 42,
                tool: "list_connections".into(),
                connection_name: None,
                sql: None,
                ok: true,
                message: None,
            },
        });
        let drained = bridge.drain();
        assert_eq!(drained.len(), 1);
        assert!(bridge.drain().is_empty());
    }
}
