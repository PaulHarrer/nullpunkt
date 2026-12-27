//! Application state for the Rune shell, async result application (`poll`),
//! and the global key handling (command palette, tabs, dialogs).

use crate::i18n::localize_error;
use std::sync::Arc;

use app_core::dto::{AppInfo, BackupToolsStatus, SessionInfo};
use app_core::error::CommandError;
use app_core::mcp::{AppDispatch, McpDispatch, McpState};
use app_core::service;
use db_core::ServerInfo;
use db_core::{
    AccessMode, ConnectionProfile, QueryLimits, SchemaInfo, TabColor, TableInfo, TableRef,
};
use rune::{AppHandle, Key, KeyEvent, Latest, PointerPress, Tx, WakeKey, Waker};
use uuid::Uuid;

use crate::backup::{BackupBridge, BackupJobOutcome, BackupUiState};
use crate::bridge;
use crate::data::{DataTabState, StructureTabState};
use crate::explorer::{Explorer, table_key, table_key_of};
use crate::grid_prefs::GridPrefsStore;
use crate::manager::ManagerState;
use crate::mcp::{McpBridge, McpUiState};
use crate::palette::{self, PaletteAction, PaletteState};
use crate::prefs::{self, UiPrefs};
use crate::result_grid::CellMenu;
use crate::saved_queries::{QueryUiState, SavedQueryStore};
use crate::settings::{SettingsSaveOutcome, SettingsState};
use crate::sql_tab::SqlTabState;
use crate::tabs::{Tab, TabKind, Tabs};
use crate::theme::ThemeMode;
use crate::updates;
use crate::workspace::{WorkspaceRestore, WorkspaceSignature, WorkspaceSnapshot};

static NEXT_STATE_WAKE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Modals tracked on the dialog stack (port of `src/lib/dialogStack.ts`):
/// Escape closes only the top-most one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogId {
    Palette,
    Settings,
    McpEnableConfirm,
    #[cfg(debug_assertions)]
    DebugSeedConfirm,
    ConnectionManager,
    ConfirmDiscard,
    ConfirmWrites,
    ConfirmDelete,
    SqlDanger,
    Backup,
    BackupRestoreConfirm,
    QueryName,
    SavedQueries,
    ConfirmDeleteQuery,
}

/// Ordered stack of open dialogs. Opening an already-open dialog moves it to the
/// top; Escape pops the top-most entry.
#[derive(Default)]
pub struct Dialogs {
    stack: Vec<DialogId>,
}

impl Dialogs {
    pub fn contains(&self, id: DialogId) -> bool {
        self.stack.contains(&id)
    }

    pub fn is_open(&self) -> bool {
        !self.stack.is_empty()
    }

    pub fn top(&self) -> Option<DialogId> {
        self.stack.last().copied()
    }

    pub fn open(&mut self, id: DialogId) {
        self.stack.retain(|entry| *entry != id);
        self.stack.push(id);
    }

    pub fn close(&mut self, id: DialogId) {
        self.stack.retain(|entry| *entry != id);
    }

    pub fn pop(&mut self) -> Option<DialogId> {
        self.stack.pop()
    }

    pub fn clear(&mut self) {
        self.stack.clear();
    }

    /// Dialogs from bottom to top (layer paint order).
    pub fn iter(&self) -> impl Iterator<Item = DialogId> + '_ {
        self.stack.iter().copied()
    }
}

/// Connection state: saved profiles, live sessions, the active session and the
/// connection selector's open state (port of `src/stores/connectionStore.ts`).
#[derive(Default)]
pub struct Connections {
    pub profiles: Vec<ConnectionProfile>,
    pub profiles_loaded: bool,
    pub profiles_error: Option<String>,
    pub sessions: Vec<SessionInfo>,
    pub active_session: Option<Uuid>,
    pub connecting_profile: Option<Uuid>,
    pub connect_error: Option<String>,
    pub access_error: Option<String>,
    pub access_pending: bool,
    pub menu: rune_kit::MenuState,
    /// Statement timeouts applied to live sessions from the settings/manager.
    pub session_timeouts: std::collections::HashMap<Uuid, u64>,
}

impl Connections {
    pub fn session(&self, session_id: Uuid) -> Option<&SessionInfo> {
        self.sessions
            .iter()
            .find(|session| session.session_id == session_id)
    }

    pub fn active(&self) -> Option<&SessionInfo> {
        self.active_session.and_then(|id| self.session(id))
    }

    pub fn profile(&self, profile_id: Uuid) -> Option<&ConnectionProfile> {
        self.profiles
            .iter()
            .find(|profile| profile.id == profile_id)
    }

    /// Session opened for `profile_id`, if any.
    pub fn session_for_profile(&self, profile_id: Uuid) -> Option<&SessionInfo> {
        self.sessions
            .iter()
            .find(|session| session.profile_id == profile_id)
    }

    /// Current name of the connection behind `session_id`: the saved profile's,
    /// else the name the session was opened with.
    pub fn connection_name(&self, session_id: Uuid) -> Option<&str> {
        let session = self.session(session_id)?;
        Some(
            self.profile(session.profile_id)
                .map_or(session.profile_name.as_str(), |profile| &profile.name),
        )
    }

    /// Text of the connection chip on document tabs: the profile's non-blank
    /// `tab_label`. `None` means the tabs show no chip.
    pub fn tab_label(&self, session_id: Uuid) -> Option<&str> {
        let session = self.session(session_id)?;
        self.profile(session.profile_id)
            .and_then(|profile| profile.tab_label.as_deref())
            .filter(|label| !label.trim().is_empty())
    }

    /// Colour chosen for the connection chip of `session_id`'s profile.
    pub fn tab_color(&self, session_id: Uuid) -> Option<TabColor> {
        let session = self.session(session_id)?;
        self.profile(session.profile_id)?.tab_color
    }

    /// Add or replace a saved profile in the list.
    pub fn upsert_profile(&mut self, profile: ConnectionProfile) {
        if let Some(existing) = self
            .profiles
            .iter_mut()
            .find(|entry| entry.id == profile.id)
        {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
    }
}

type ProfilesResult = Result<Vec<ConnectionProfile>, CommandError>;
type ConnectResult = (Uuid, Result<SessionInfo, CommandError>);
type DisconnectResult = (Uuid, Result<(), CommandError>);
type SchemasResult = (Uuid, Result<Vec<SchemaInfo>, CommandError>);
type TablesResult = (Uuid, String, Result<Vec<TableInfo>, CommandError>);
type PingResult = (Uuid, Result<f64, CommandError>);
type AccessResult = (Uuid, Result<AccessMode, CommandError>);
type ActivityResult = Vec<app_core::dto::McpActivity>;

const PING_INTERVAL_SECS: f64 = 10.0;

/// An open sidebar table context menu. Held here rather than in the row
/// because the rows are virtualised.
#[derive(Clone, Debug)]
pub struct TableMenu {
    pub session_id: Uuid,
    pub schema: String,
    pub name: String,
    pub point: PointerPress,
}

/// An open right-click menu of a SQL tab in the titlebar.
#[derive(Clone, Debug)]
pub struct TabMenu {
    pub tab_id: String,
    pub point: PointerPress,
}

/// The complete UI state owned by the Rune window.
pub struct AppState {
    /// Shared UI-independent core (profiles, sessions, backup).
    pub core: Arc<app_core::state::AppState>,
    pub mcp: McpState,
    pub config_dir: std::path::PathBuf,
    pub prefs: UiPrefs,
    pub app_info: Option<AppInfo>,
    /// Self-update state exposed to the titlebar/welcome UI (see [`crate::updates`]).
    pub update: updates::UpdateStatus,
    /// Background self-update service (disabled in debug/headless/non-Windows builds).
    pub updater: updates::Updater,
    pub startup_started: bool,
    pub shutdown_done: bool,
    /// Startup failure shown as a full-window fatal error panel instead of a
    /// blank/closed window (port of `FatalError` / `AppErrorBoundary`).
    pub fatal_error: Option<String>,

    pub conn: Connections,
    pub manager: ManagerState,
    /// Explorer of the active session (always kept in sync with
    /// `conn.active_session`; non-active sessions live in
    /// `inactive_explorers`).
    pub explorer: Explorer,
    /// Per-session explorers for every open session other than the active one
    /// (port of `schemasBySession` / `tablesBySession` / `expandedBySession`
    /// in `src/stores/explorerStore.ts`).
    pub inactive_explorers: std::collections::HashMap<Uuid, Explorer>,
    pub tabs: Tabs,
    pub palette: PaletteState,
    pub dialogs: Dialogs,
    pub grid_prefs: GridPrefsStore,
    /// Open right-click menu of a grid cell; it acts on the grid's selected cell.
    pub cell_menu: Option<CellMenu>,
    /// Open right-click menu of a sidebar table row.
    pub table_menu: Option<TableMenu>,
    /// Queries stored in `queries.json`.
    pub saved_queries: SavedQueryStore,
    /// Open right-click menu of a titlebar tab.
    pub tab_menu: Option<TabMenu>,
    /// The query name dialog.
    pub query_ui: QueryUiState,
    pub data_tabs: std::collections::HashMap<String, DataTabState>,
    pub structure_tabs: std::collections::HashMap<String, StructureTabState>,
    pub sql_tabs: std::collections::HashMap<String, SqlTabState>,
    pub mcp_ui: McpUiState,
    pub mcp_bridge: McpBridge,
    pub settings: SettingsState,
    pub backup: BackupUiState,
    pub backup_bridge: BackupBridge,
    pub mcp_seen_tab_rev: u64,
    pub mcp_mirror_due: Option<f64>,
    pub mcp_mirror_wake: WakeKey,
    /// Demo fixtures backed by the deterministic fake service path.
    pub demo_mode: bool,
    /// Once-per-run restore of the persisted workspace (`workspace.json`).
    pub restore: WorkspaceRestore,
    /// One-shot flag persisted in `workspace.json` (`restoreOnNextStart`): set
    /// before an update restart so tabs are always restored on the next launch,
    /// even when `restoreSession` is off. Cleared (and persisted) once the
    /// startup restore decision has been made.
    pub(crate) restore_on_next_start: bool,
    /// Runtime mirror of the flag loaded at startup; keeps the forced restore
    /// from being cancelled while `restoreSession` is off. Never persisted.
    pub(crate) update_restore: bool,
    pub(crate) workspace_save_due: Option<f64>,
    pub(crate) workspace_save_wake: WakeKey,
    pub(crate) workspace_saved_sig: Option<WorkspaceSignature>,
    /// Headless-test seam: when set, the root view panics with this message so
    /// panic recovery / the fatal error panel can be exercised.
    #[doc(hidden)]
    pub test_view_panic: Option<String>,
    pub waker: Option<Waker>,

    // Async result slots. Each `Latest` runs one request off the UI thread and
    // delivers only the newest answer back through `poll`.
    pub profiles_task: Latest<ProfilesResult>,
    pub connect_task: Latest<ConnectResult>,
    pub disconnect_task: Latest<DisconnectResult>,
    /// One in-flight schema/table request per session so loading session B
    /// never supersedes session A's answer (port of the per-session request
    /// guards in `explorerStore.ts`).
    pub schemas_tasks: std::collections::HashMap<Uuid, Latest<SchemasResult>>,
    pub tables_tasks: std::collections::HashMap<Uuid, Latest<TablesResult>>,
    pub ping_task: Latest<PingResult>,
    pub access_task: Latest<AccessResult>,
    pub save_task: Latest<Result<ConnectionProfile, CommandError>>,
    pub delete_task: Latest<(Uuid, Result<(), CommandError>)>,
    pub test_task: Latest<(Result<ServerInfo, CommandError>, f64)>,
    pub forget_task: Latest<Result<bool, CommandError>>,
    pub timeout_task: Latest<(Uuid, u64, Result<(), CommandError>)>,
    pub limits_init_task: Latest<QueryLimits>,
    pub settings_get_task: Latest<QueryLimits>,
    pub settings_save_task: Latest<SettingsSaveOutcome>,
    pub mcp_action_task: Latest<Result<(), String>>,
    pub mcp_activity_task: Latest<ActivityResult>,
    pub settings_tools_load_task: Latest<Result<BackupToolsStatus, CommandError>>,
    pub settings_tools_action_task: Latest<Result<BackupToolsStatus, CommandError>>,
    #[cfg(debug_assertions)]
    pub debug_seed_task: Latest<(Uuid, Result<app_core::debug_seed::SeedResult, CommandError>)>,
    pub backup_tools_load_task: Latest<Result<BackupToolsStatus, CommandError>>,
    pub backup_tools_action_task: Latest<Result<BackupToolsStatus, CommandError>>,
    pub backup_job_task: Latest<BackupJobOutcome>,

    // Runtime-only UI state.
    pub sidebar_drag_start: Option<f32>,
    pub last_ping: Option<f64>,
    pub ping_failed: bool,
    pub ping_pending: bool,
    last_ping_at: Option<f64>,
}

impl AppState {
    pub fn new(
        core: Arc<app_core::state::AppState>,
        mcp: McpState,
        config_dir: std::path::PathBuf,
    ) -> Self {
        let prefs = UiPrefs::load(&config_dir);
        let grid_prefs = GridPrefsStore::load(&config_dir);
        let workspace = WorkspaceSnapshot::load(&config_dir);
        let saved_queries = SavedQueryStore::load(&config_dir);
        let restore_on_next_start = workspace.restore_on_next_start;
        let explorer = Explorer {
            include_system: prefs.include_system,
            ..Explorer::default()
        };
        let mut state = Self {
            core,
            mcp,
            config_dir,
            prefs,
            app_info: None,
            update: updates::UpdateStatus::Idle,
            updater: updates::Updater::default(),
            startup_started: false,
            shutdown_done: false,
            fatal_error: None,
            conn: Connections::default(),
            manager: ManagerState::default(),
            explorer,
            inactive_explorers: std::collections::HashMap::new(),
            tabs: Tabs::default(),
            palette: PaletteState::default(),
            dialogs: Dialogs::default(),
            grid_prefs,
            cell_menu: None,
            table_menu: None,
            saved_queries,
            tab_menu: None,
            query_ui: QueryUiState::default(),
            data_tabs: std::collections::HashMap::new(),
            structure_tabs: std::collections::HashMap::new(),
            sql_tabs: std::collections::HashMap::new(),
            mcp_ui: McpUiState::default(),
            mcp_bridge: McpBridge::new(),
            settings: SettingsState::default(),
            backup: BackupUiState::default(),
            backup_bridge: BackupBridge::new(),
            mcp_seen_tab_rev: 0,
            mcp_mirror_due: None,
            mcp_mirror_wake: WakeKey::new(
                NEXT_STATE_WAKE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ),
            demo_mode: false,
            restore: WorkspaceRestore::from_snapshot(workspace),
            restore_on_next_start,
            update_restore: restore_on_next_start,
            workspace_save_due: None,
            workspace_save_wake: WakeKey::new(
                NEXT_STATE_WAKE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ),
            workspace_saved_sig: None,
            test_view_panic: None,
            waker: None,
            profiles_task: Latest::default(),
            connect_task: Latest::default(),
            disconnect_task: Latest::default(),
            schemas_tasks: std::collections::HashMap::new(),
            tables_tasks: std::collections::HashMap::new(),
            ping_task: Latest::default(),
            access_task: Latest::default(),
            save_task: Latest::default(),
            delete_task: Latest::default(),
            test_task: Latest::default(),
            forget_task: Latest::default(),
            timeout_task: Latest::default(),
            limits_init_task: Latest::default(),
            settings_get_task: Latest::default(),
            settings_save_task: Latest::default(),
            mcp_action_task: Latest::default(),
            mcp_activity_task: Latest::default(),
            settings_tools_load_task: Latest::default(),
            settings_tools_action_task: Latest::default(),
            #[cfg(debug_assertions)]
            debug_seed_task: Latest::default(),
            backup_tools_load_task: Latest::default(),
            backup_tools_action_task: Latest::default(),
            backup_job_task: Latest::default(),
            sidebar_drag_start: None,
            last_ping: None,
            ping_failed: false,
            ping_pending: false,
            last_ping_at: None,
        };
        state.subscribe_mcp();
        state
    }

    /// Attach Rune's waker to every `Latest` slot (called from `AppSpec::setup`).
    pub fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker.clone());
        for state in self.data_tabs.values_mut() {
            state.attach_waker(&waker);
        }
        for state in self.structure_tabs.values_mut() {
            state.attach_waker(&waker);
        }
        for state in self.sql_tabs.values_mut() {
            state.attach_waker(&waker);
        }
        self.attach_mcp_waker(waker.clone());
        if self.mcp_bridge.has_queued() {
            waker();
        }
        self.attach_backup_waker(waker.clone());
        if self.backup_bridge.has_queued() {
            waker();
        }
        self.profiles_task.set_waker(waker.clone());
        self.connect_task.set_waker(waker.clone());
        self.disconnect_task.set_waker(waker.clone());
        for task in self.schemas_tasks.values() {
            task.set_waker(waker.clone());
        }
        for task in self.tables_tasks.values() {
            task.set_waker(waker.clone());
        }
        self.ping_task.set_waker(waker.clone());
        self.access_task.set_waker(waker.clone());
        self.save_task.set_waker(waker.clone());
        self.delete_task.set_waker(waker.clone());
        self.test_task.set_waker(waker.clone());
        self.forget_task.set_waker(waker.clone());
        self.timeout_task.set_waker(waker.clone());
        self.limits_init_task.set_waker(waker.clone());
        self.settings_get_task.set_waker(waker.clone());
        self.settings_save_task.set_waker(waker.clone());
        self.mcp_action_task.set_waker(waker.clone());
        self.mcp_activity_task.set_waker(waker.clone());
        self.settings_tools_load_task.set_waker(waker.clone());
        self.settings_tools_action_task.set_waker(waker.clone());
        #[cfg(debug_assertions)]
        self.debug_seed_task.set_waker(waker.clone());
        self.backup_tools_load_task.set_waker(waker.clone());
        self.backup_tools_action_task.set_waker(waker.clone());
        self.backup_job_task.set_waker(waker);
    }

    // -----------------------------------------------------------------------
    // Startup / shutdown
    // -----------------------------------------------------------------------

    /// Attach the Rune app handle used by the background self-update service
    /// (waker and quit-consent requester). Called from `App::on_ready`.
    pub fn attach_updater(&mut self, handle: AppHandle<AppState>) {
        self.updater.attach(handle);
    }

    /// Start deferred, non-visual startup work. Called from `App::on_ready`
    /// (after frame 1) so the window appears before any file/network work.
    pub fn begin_startup(&mut self, tx: &mut Tx) {
        if self.startup_started {
            return;
        }
        self.startup_started = true;
        if self.fatal_error.is_some() {
            return;
        }
        self.apply_color_scheme(tx);
        self.app_info = Some(service::app_info(&self.core));

        // Profile list: small file read, still done off the UI thread.
        let core = Arc::clone(&self.core);
        bridge::run_latest_sync(&self.profiles_task, (), move |()| {
            service::profiles_list(&core)
        });

        // Self-update: start the background service (checks ~10 s after startup,
        // then hourly; downloads and verifies in the background). Disabled in
        // debug/headless builds, without NULLPUNKT_UPDATE_PUBKEY, and outside
        // owned Windows installations.
        if !self.demo_mode {
            self.updater.start(&self.config_dir);
        }

        // Persisted query limits: re-apply with settings_set when stored,
        // otherwise read the backend's current limits with settings_get.
        let stored_limits = self.prefs.query_limits.map(crate::limits::clamp_limits);
        let core = Arc::clone(&self.core);
        if let Some(limits) = stored_limits {
            bridge::run_latest(
                &self.limits_init_task,
                (core, limits),
                move |(core, limits)| async move { service::settings_set(&core, limits).await },
            );
        } else {
            bridge::run_latest(&self.limits_init_task, core, move |core| async move {
                service::settings_get(&core).await
            });
        }

        // MCP endpoint (started after the first frame in on_ready).
        if self.mcp.is_enabled() {
            let dispatch = AppDispatch::new(Arc::clone(&self.core), self.mcp.clone());
            bridge::spawn(async move {
                let mcp_state = dispatch.mcp_state();
                if let Err(err) = mcp_state.start_endpoint(dispatch).await {
                    tracing::warn!(error_kind = err.kind_str(), "failed to start MCP endpoint");
                }
                mcp_state.emit_status();
            });
        } else {
            self.mcp.remove_stale_endpoint_file();
        }
    }

    /// Graceful shutdown on window close/exit (idempotent).
    pub fn shutdown_now(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        // Let the updater dispose itself (forgets pending tickets, `svc.quitting()`).
        self.updater.on_quit();
        // Snapshot the open workspace before the core disconnects the sessions.
        // Includes `restoreOnNextStart`, so an update restart always restores tabs.
        self.save_workspace_snapshot();
        let core = Arc::clone(&self.core);
        let mcp = self.mcp.clone();
        bridge::block_on(async move {
            app_core::shutdown(&core, &mcp).await;
        });
    }

    // -----------------------------------------------------------------------
    // Self-update (backend API used by the titlebar UI)
    // -----------------------------------------------------------------------

    /// Version of the staged, verified update that is ready to install
    /// (`Some` only in [`updates::UpdateStatus::Ready`]).
    pub fn update_ready_version(&self) -> Option<&str> {
        self.update.ready_version()
    }

    /// Whether a verified update is staged and ready to install.
    pub fn update_available(&self) -> bool {
        matches!(self.update, updates::UpdateStatus::Ready { .. })
    }

    /// Triggers "Restart to Update" for a staged update: asks the updater
    /// service to install (`UpdaterService::install`), which requests quit
    /// consent with `QuitReason::Update`; once approved and the `--apply-update`
    /// handoff succeeds the app quits (Windows supervisor swaps the bundle and
    /// relaunches) or relaunches (`Tx::relaunch`, if the platform does).
    /// Install errors return to [`updates::UpdateStatus::Error`] and cancel the
    /// pending quit. The open tabs are always restored after the restart (the
    /// one-shot `restoreOnNextStart` workspace flag is set when handing off).
    pub fn restart_to_update(&mut self, tx: &mut Tx) {
        if !self.update_available() {
            return;
        }
        self.updater.request_install();
        if self.poll_updater(tx) {
            tx.instant();
        }
    }

    /// Polls the background updater service and applies its result on the UI
    /// thread. Returns `true` when visible update state changed (or the app is
    /// handing off to the update helper).
    pub(crate) fn poll_updater(&mut self, tx: &mut Tx) -> bool {
        let step = self.updater.poll(tx);
        let mut changed = false;
        // Only sync from the service while it is running, so scenes and tests
        // can set a deterministic update state with the updater disabled.
        if self.updater.is_active() && (step.changed || *self.updater.status() != self.update) {
            self.update = self.updater.status().clone();
            changed = true;
        }
        if let Some(action) = step.handoff {
            // Always restore tabs after an update restart, even when
            // `restoreSession` is off: set the one-shot flag and persist the
            // workspace now (shutdown_now saves it again on quit).
            self.restore_on_next_start = true;
            self.save_workspace_snapshot();
            match action {
                updates::HandoffAction::Relaunch => tx.relaunch(),
                updates::HandoffAction::Quit => tx.quit(),
            }
            changed = true;
        }
        if changed {
            tx.instant();
        }
        changed
    }

    fn apply_color_scheme(&self, tx: &mut Tx) {
        tx.set_color_scheme(match self.prefs.theme {
            ThemeMode::System => rune::ColorScheme::System,
            ThemeMode::Dark => rune::ColorScheme::Dark,
            ThemeMode::Light => rune::ColorScheme::Light,
        });
    }

    pub fn persist_prefs(&self) {
        self.prefs.save(&self.config_dir);
    }

    // -----------------------------------------------------------------------
    // Theme and chrome preferences
    // -----------------------------------------------------------------------

    pub fn set_theme(&mut self, mode: ThemeMode, tx: &mut Tx) {
        if self.prefs.theme == mode {
            return;
        }
        self.prefs.theme = mode;
        self.persist_prefs();
        self.apply_color_scheme(tx);
        tx.instant();
    }

    pub fn cycle_theme(&mut self, tx: &mut Tx) {
        let next = self.prefs.theme.cycle();
        self.set_theme(next, tx);
    }

    pub fn toggle_sidebar(&mut self) {
        self.prefs.sidebar_collapsed = !self.prefs.sidebar_collapsed;
        self.table_menu = None;
        self.persist_prefs();
    }

    pub fn set_sidebar_width(&mut self, width: f32) {
        self.prefs.sidebar_width = prefs::clamp_sidebar_width(width);
    }

    pub fn include_system(&self) -> bool {
        self.prefs.include_system
    }

    /// Explorer of any open session (the active session's explorer or one of
    /// the parked per-session explorers).
    pub fn explorer(&self, session_id: Uuid) -> Option<&Explorer> {
        if self.conn.active_session == Some(session_id) && self.explorer.session == Some(session_id)
        {
            Some(&self.explorer)
        } else {
            self.inactive_explorers.get(&session_id)
        }
    }

    pub fn explorer_mut(&mut self, session_id: Uuid) -> Option<&mut Explorer> {
        if self.conn.active_session == Some(session_id) && self.explorer.session == Some(session_id)
        {
            Some(&mut self.explorer)
        } else {
            self.inactive_explorers.get_mut(&session_id)
        }
    }

    /// Get the explorer for `session_id`, creating/resetting it when missing.
    fn ensure_explorer(&mut self, session_id: Uuid) -> &mut Explorer {
        if self.conn.active_session == Some(session_id) {
            if self.explorer.session != Some(session_id) {
                self.explorer.reset_for_session(session_id);
            }
            self.explorer.include_system = self.prefs.include_system;
            return &mut self.explorer;
        }
        let include_system = self.prefs.include_system;
        let explorer = self
            .inactive_explorers
            .entry(session_id)
            .or_insert_with(|| {
                let mut explorer = Explorer::default();
                explorer.reset_for_session(session_id);
                explorer.include_system = include_system;
                explorer
            });
        explorer.include_system = include_system;
        explorer
    }

    pub fn set_include_system(&mut self, include: bool) {
        if let Some(session_id) = self.conn.active_session {
            self.set_include_system_for(session_id, include);
            return;
        }
        if self.prefs.include_system == include {
            return;
        }
        self.prefs.include_system = include;
        self.explorer.include_system = include;
        for explorer in self.inactive_explorers.values_mut() {
            explorer.include_system = include;
        }
        self.persist_prefs();
    }

    /// Toggle "Show system schemas" from one session's section: the preference
    /// is shared (like `includeSystem` in `explorerStore.ts`) and only that
    /// session reloads its schema list.
    pub fn set_include_system_for(&mut self, session_id: Uuid, include: bool) {
        let changed = self.prefs.include_system != include;
        if changed {
            self.prefs.include_system = include;
            self.persist_prefs();
        }
        self.explorer.include_system = include;
        for explorer in self.inactive_explorers.values_mut() {
            explorer.include_system = include;
        }
        if changed && self.conn.session(session_id).is_some() {
            self.load_schemas_for(session_id);
        }
    }

    pub fn toggle_include_system(&mut self) {
        let next = !self.include_system();
        self.set_include_system(next);
    }

    pub fn toggle_include_system_for(&mut self, session_id: Uuid) {
        let next = !self.include_system();
        self.set_include_system_for(session_id, next);
    }

    fn remember_schema(&mut self, profile_id: Option<Uuid>, schema: &str) {
        if let Some(profile_id) = profile_id {
            let key = profile_id.to_string();
            if self
                .prefs
                .last_schema_by_profile
                .get(&key)
                .map(String::as_str)
                != Some(schema)
            {
                self.prefs
                    .last_schema_by_profile
                    .insert(key, schema.to_string());
                self.persist_prefs();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Dialogs and palette
    // -----------------------------------------------------------------------

    pub fn open_dialog(&mut self, id: DialogId) {
        match id {
            DialogId::Palette => self.toggle_palette(),
            DialogId::ConnectionManager => self.open_manager(),
            DialogId::Settings => self.open_settings(None),
            DialogId::SavedQueries => self.open_saved_queries(),
            _ => self.dialogs.open(id),
        }
    }

    pub fn close_dialog(&mut self, id: DialogId) {
        match id {
            DialogId::ConnectionManager => {
                self.close_manager_now();
                return;
            }
            DialogId::Settings => {
                self.close_settings();
                return;
            }
            DialogId::Backup => {
                self.backup_close_requested();
                return;
            }
            DialogId::McpEnableConfirm => {
                self.mcp_confirm_enable_cancelled();
                return;
            }
            #[cfg(debug_assertions)]
            DialogId::DebugSeedConfirm => {
                self.debug_seed_confirm_cancelled();
                return;
            }
            DialogId::BackupRestoreConfirm => {
                self.backup_restore_confirm_cancelled();
                return;
            }
            DialogId::QueryName => {
                self.close_query_name();
                return;
            }
            DialogId::SavedQueries => {
                self.close_saved_queries();
                return;
            }
            DialogId::ConfirmDeleteQuery => {
                self.cancel_delete_saved();
                return;
            }
            _ => {}
        }
        self.dialogs.close(id);
        if id == DialogId::Palette {
            self.palette.query.replace_text("");
            self.palette.active = 0;
        }
    }

    pub fn toggle_palette(&mut self) {
        if self.dialogs.contains(DialogId::Palette) {
            self.close_dialog(DialogId::Palette);
        } else {
            self.palette.query.replace_text("");
            self.palette.active = 0;
            self.dialogs.open(DialogId::Palette);
        }
    }

    /// Escape closes only the top-most dialog (or an open select inside the
    /// connection manager first).
    pub fn escape_top_dialog(&mut self, tx: &mut Tx) {
        if self.dialogs.top() == Some(DialogId::ConnectionManager)
            && (self.manager.kind_select.is_open()
                || self.manager.ssl_select.is_open()
                || self.manager.tab_color_select.is_open())
        {
            self.manager.kind_select.close();
            self.manager.ssl_select.close();
            self.manager.tab_color_select.close();
            tx.instant();
            return;
        }
        let Some(id) = self.dialogs.top() else {
            return;
        };
        match id {
            DialogId::Palette => self.close_palette(),
            DialogId::Settings => {
                self.close_settings();
            }
            DialogId::McpEnableConfirm => self.mcp_confirm_enable_cancelled(),
            #[cfg(debug_assertions)]
            DialogId::DebugSeedConfirm => self.debug_seed_confirm_cancelled(),
            DialogId::ConnectionManager => self.request_manager_close(),
            DialogId::ConfirmDiscard => self.manager_confirm_discard_cancelled(),
            DialogId::ConfirmWrites => self.manager_confirm_writes_cancelled(),
            DialogId::ConfirmDelete => self.manager_confirm_delete_cancelled(),
            DialogId::SqlDanger => self.sql_danger_cancel(tx),
            DialogId::Backup => self.backup_close_requested(),
            DialogId::BackupRestoreConfirm => self.backup_restore_confirm_cancelled(),
            DialogId::QueryName => self.close_query_name(),
            DialogId::SavedQueries => self.close_saved_queries(),
            DialogId::ConfirmDeleteQuery => self.cancel_delete_saved(),
        }
        tx.instant();
    }

    pub fn close_palette(&mut self) {
        self.close_dialog(DialogId::Palette);
    }

    pub fn clear_connect_error(&mut self) {
        self.conn.connect_error = None;
    }

    /// Run a palette action by item id (called from the PopupList choose callback).
    pub fn run_palette_id(&mut self, id: &str, tx: &mut Tx) {
        let items = palette::build_items(self);
        let Some(item) = items.into_iter().find(|item| item.id == id) else {
            return;
        };
        self.close_palette();
        self.run_palette_action(item.action, tx);
    }

    fn run_palette_action(&mut self, action: PaletteAction, tx: &mut Tx) {
        match action {
            PaletteAction::NewSqlTab => {
                self.new_sql_tab_active();
            }
            PaletteAction::OpenSettings => self.open_dialog(DialogId::Settings),
            PaletteAction::OpenConnectionManager => self.open_dialog(DialogId::ConnectionManager),
            PaletteAction::ToggleTheme => self.cycle_theme(tx),
            PaletteAction::RefreshSchema => self.refresh_active(),
            PaletteAction::ToggleSystemSchemas => self.toggle_include_system(),
            PaletteAction::DisconnectActive => {
                if let Some(session) = self.conn.active_session {
                    self.disconnect_session(session);
                }
            }
            PaletteAction::ConnectProfile(profile_id) => self.connect_profile(profile_id),
            PaletteAction::SwitchSession(session_id) => self.activate_session(session_id),
            PaletteAction::OpenTable {
                table,
                kind,
                estimated_rows,
            } => {
                if let Some(session) = self.conn.active_session {
                    self.explorer.selected_table_key = Some(table_key(&table.schema, &table.name));
                    self.tabs
                        .open_table_tab(session, kind, table, estimated_rows);
                }
            }
            PaletteAction::SqlRun => {
                if let Some(tab_id) = self.active_tab_id().map(str::to_owned) {
                    self.sql_run(&tab_id, tx);
                }
            }
            PaletteAction::SqlCancel => {
                if let Some(tab_id) = self.active_tab_id().map(str::to_owned) {
                    self.sql_cancel(&tab_id, tx);
                }
            }
            PaletteAction::SqlExport(format) => {
                if let Some(tab_id) = self.active_tab_id().map(str::to_owned) {
                    self.sql_begin_export(&tab_id, format, tx);
                }
            }
            PaletteAction::OpenBackup(tab) => self.open_backup_dialog(tab),
            PaletteAction::SaveQuery => {
                if let Some(tab_id) = self.active_tab_id().map(str::to_owned) {
                    self.save_query(&tab_id);
                }
            }
            PaletteAction::RenameQueryTab => {
                if let Some(tab_id) = self.active_tab_id().map(str::to_owned) {
                    self.open_rename_tab(&tab_id);
                }
            }
            PaletteAction::SavedQueries => self.open_dialog(DialogId::SavedQueries),
            PaletteAction::OpenSavedQuery(id) => {
                self.open_saved_query(id);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Tabs
    // -----------------------------------------------------------------------

    pub fn active_session(&self) -> Option<&SessionInfo> {
        self.conn.active()
    }

    pub fn active_session_id(&self) -> Option<Uuid> {
        self.conn.active_session
    }

    pub fn active_tabs(&self) -> &[Tab] {
        self.conn
            .active_session
            .map(|session| self.tabs.tabs(session))
            .unwrap_or(&[])
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.conn
            .active_session
            .and_then(|session| self.tabs.active_tab(session))
    }

    pub fn active_tab_id(&self) -> Option<&str> {
        self.conn
            .active_session
            .and_then(|session| self.tabs.active_id(session))
    }

    pub fn new_sql_tab_active(&mut self) -> bool {
        let Some(session) = self.conn.active_session else {
            return false;
        };
        self.tabs.new_sql_tab(session, None, None, true);
        true
    }

    pub fn close_active_tab(&mut self) {
        if let Some(session) = self.conn.active_session {
            if let Some(tab_id) = self.tabs.active_id(session).map(str::to_string) {
                self.remove_tab_state(&tab_id);
            }
            self.tabs.close_active(session);
        }
    }

    pub fn cycle_tab(&mut self, delta: i32) {
        if let Some(session) = self.conn.active_session {
            self.tabs.cycle(session, delta);
        }
    }

    pub fn select_tab(&mut self, id: &str) {
        if let Some(session) = self.conn.active_session {
            self.tabs.set_active(session, id);
            if let Some(sql) = self.sql_tabs.get_mut(id) {
                sql.focus_pending = true;
            }
        }
    }

    pub fn close_tab(&mut self, id: &str) {
        if let Some(session) = self.conn.active_session {
            self.tabs.close_tab(session, id);
        }
        self.remove_tab_state(id);
    }

    pub fn reorder_tabs(&mut self, from: usize, to: usize) {
        if let Some(session) = self.conn.active_session {
            self.tabs.reorder(session, from, to);
        }
    }

    pub fn open_selected_table(&mut self, kind: TabKind) -> bool {
        let Some(session) = self.conn.active_session else {
            return false;
        };
        let Some((table, estimated_rows)) = self.explorer.selected_table_ref() else {
            return false;
        };
        self.tabs
            .open_table_tab(session, kind, table, estimated_rows);
        true
    }

    pub fn open_table(
        &mut self,
        kind: TabKind,
        table: TableRef,
        estimated_rows: Option<i64>,
    ) -> bool {
        let Some(session) = self.conn.active_session else {
            return false;
        };
        self.explorer.selected_table_key = Some(table_key(&table.schema, &table.name));
        self.tabs
            .open_table_tab(session, kind, table, estimated_rows);
        true
    }

    /// Focused-section activation: clicking/focusing a sidebar section makes
    /// that session active (its explorer becomes the active one and its tabs
    /// move into the strip).
    pub fn sidebar_select_table(&mut self, session_id: Uuid, key: String) {
        if self.conn.session(session_id).is_none() {
            return;
        }
        if self.conn.active_session != Some(session_id) {
            self.activate_session(session_id);
        }
        if let Some(explorer) = self.explorer_mut(session_id) {
            explorer.selected_table_key = Some(key);
        }
    }

    /// Select the right-clicked sidebar row and open its context menu there.
    pub fn open_table_menu(&mut self, menu: TableMenu) {
        if self.conn.session(menu.session_id).is_none() {
            return;
        }
        let key = table_key(&menu.schema, &menu.name);
        self.sidebar_select_table(menu.session_id, key);
        self.table_menu = Some(menu);
    }

    /// Drop the table menu once its row is gone (disconnect or list reload),
    /// so it cannot reappear later.
    fn prune_table_menu(&mut self) {
        let Some(menu) = &self.table_menu else {
            return;
        };
        let listed = self.conn.session(menu.session_id).is_some()
            && self.explorer(menu.session_id).is_some_and(|explorer| {
                explorer.tables_error.is_none()
                    && explorer
                        .tables
                        .iter()
                        .any(|table| table.schema == menu.schema && table.name == menu.name)
            });
        if !listed {
            self.table_menu = None;
        }
    }

    /// Open (or focus) a table tab for a specific session, activating it first.
    pub fn sidebar_open_table(
        &mut self,
        session_id: Uuid,
        kind: TabKind,
        table: TableRef,
        estimated_rows: Option<i64>,
    ) {
        if self.conn.session(session_id).is_none() {
            return;
        }
        if self.conn.active_session != Some(session_id) {
            self.activate_session(session_id);
        }
        if let Some(explorer) = self.explorer_mut(session_id) {
            explorer.selected_table_key = Some(table_key(&table.schema, &table.name));
        }
        self.tabs
            .open_table_tab(session_id, kind, table, estimated_rows);
    }

    pub fn toggle_session_expanded(&mut self, session_id: Uuid) {
        if self.conn.session(session_id).is_none() {
            return;
        }
        let explorer = self.ensure_explorer(session_id);
        explorer.expanded = !explorer.expanded;
    }

    pub fn set_session_expanded(&mut self, session_id: Uuid, expanded: bool) {
        if self.conn.session(session_id).is_none() {
            return;
        }
        let explorer = self.ensure_explorer(session_id);
        explorer.expanded = expanded;
    }

    /// Session header actions menu (disconnect, backup/restore, manager).
    pub fn sidebar_session_action(&mut self, session_id: Uuid, action: &str) {
        match action {
            "disconnect" => self.disconnect_session(session_id),
            "backup" => {
                self.activate_session(session_id);
                self.open_backup_dialog(crate::backup::BackupDialogTab::Backup);
            }
            "restore" => {
                self.activate_session(session_id);
                self.open_backup_dialog(crate::backup::BackupDialogTab::Restore);
            }
            "manager" => self.open_dialog(DialogId::ConnectionManager),
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // Connections and catalog loading
    // -----------------------------------------------------------------------

    pub fn connect_profile(&mut self, profile_id: Uuid) {
        if let Some(existing) = self
            .conn
            .session_for_profile(profile_id)
            .map(|s| s.session_id)
        {
            self.activate_session(existing);
            self.set_session_expanded(existing, true);
            return;
        }
        if self.conn.connecting_profile == Some(profile_id) {
            return;
        }
        self.conn.connecting_profile = Some(profile_id);
        self.conn.connect_error = None;
        let core = Arc::clone(&self.core);
        bridge::run_latest(
            &self.connect_task,
            profile_id,
            move |profile_id| async move {
                let result = service::session_connect(&core, profile_id).await;
                (profile_id, result)
            },
        );
    }

    pub fn disconnect_session(&mut self, session_id: Uuid) {
        if let Some(profile_id) = self
            .conn
            .session(session_id)
            .map(|session| session.profile_id)
        {
            self.restore_forget_profile(profile_id);
        }
        let core = Arc::clone(&self.core);
        bridge::run_latest(
            &self.disconnect_task,
            session_id,
            move |session_id| async move {
                let result = service::session_disconnect(&core, session_id).await;
                (session_id, result)
            },
        );
    }

    pub fn activate_session(&mut self, session_id: Uuid) {
        if self.conn.session(session_id).is_none() {
            return;
        }
        if self.conn.active_session == Some(session_id) && self.explorer.session == Some(session_id)
        {
            return;
        }
        let previous = self.conn.active_session;
        if let Some(previous) = previous
            && previous != session_id
            && self.explorer.session == Some(previous)
        {
            let mut parked = std::mem::take(&mut self.explorer);
            parked.menu.close();
            parked.schema_select.close();
            self.inactive_explorers.insert(previous, parked);
        }
        self.conn.active_session = Some(session_id);
        self.conn.connect_error = None;
        self.conn.access_error = None;
        self.conn.access_pending = false;
        let include_system = self.prefs.include_system;
        let mut next = match self.inactive_explorers.remove(&session_id) {
            Some(explorer) => explorer,
            None => {
                let mut explorer = Explorer::default();
                explorer.reset_for_session(session_id);
                explorer
            }
        };
        if next.session != Some(session_id) {
            next.reset_for_session(session_id);
        }
        next.include_system = include_system;
        next.menu.close();
        next.schema_select.close();
        self.explorer = next;
        self.last_ping = None;
        self.ping_failed = false;
        self.ping_pending = false;
        self.last_ping_at = None;
        let needs_schemas = self.explorer.schemas.is_empty()
            && !self.explorer.schemas_loading
            && self.explorer.schemas_error.is_none();
        if needs_schemas {
            self.load_schemas_for(session_id);
        }
        self.ping(session_id);
    }

    pub(crate) fn remove_session(&mut self, session_id: Uuid) {
        self.conn.sessions.retain(|s| s.session_id != session_id);
        self.conn.session_timeouts.remove(&session_id);
        self.inactive_explorers.remove(&session_id);
        self.schemas_tasks.remove(&session_id);
        self.tables_tasks.remove(&session_id);
        self.prune_table_menu();
        if self.manager.session_timeout_for == Some(session_id) {
            self.manager.session_timeout_for = None;
            self.manager.session_timeout.replace_text("");
            self.manager.session_timeout_error = None;
            self.manager.session_timeout_notice = None;
            self.manager.session_timeout_pending = false;
        }
        let closed_ids: Vec<String> = self
            .tabs
            .tabs(session_id)
            .iter()
            .map(|tab| tab.id.clone())
            .collect();
        self.tabs.close_session_tabs(session_id);
        for id in closed_ids {
            self.remove_tab_state(&id);
        }
        if self.conn.active_session == Some(session_id) {
            self.conn.active_session = None;
            self.explorer.clear();
            self.last_ping = None;
            self.ping_failed = false;
            self.ping_pending = false;
            self.last_ping_at = None;
            if let Some(next) = self.conn.sessions.first().map(|s| s.session_id) {
                self.activate_session(next);
            }
        }
    }

    /// Remove every session opened from a deleted profile.
    pub(crate) fn remove_sessions_for_profile(&mut self, profile_id: Uuid) {
        self.restore_forget_profile(profile_id);
        let ids: Vec<Uuid> = self
            .conn
            .sessions
            .iter()
            .filter(|session| session.profile_id == profile_id)
            .map(|session| session.session_id)
            .collect();
        for session_id in ids {
            self.remove_session(session_id);
        }
    }

    pub fn load_schemas(&mut self) {
        if let Some(session_id) = self.conn.active_session {
            self.load_schemas_for(session_id);
        }
    }

    /// Load the schema list for one session, independent of the active session.
    pub fn load_schemas_for(&mut self, session_id: Uuid) {
        if self.conn.session(session_id).is_none() {
            return;
        }
        let include_system = self.prefs.include_system;
        {
            let explorer = self.ensure_explorer(session_id);
            explorer.include_system = include_system;
            explorer.schemas_loading = true;
            explorer.schemas_error = None;
        }
        let core = Arc::clone(&self.core);
        let waker = self.waker.clone();
        let task = self.schemas_tasks.entry(session_id).or_insert_with(|| {
            let latest = Latest::default();
            if let Some(waker) = waker {
                latest.set_waker(waker);
            }
            latest
        });
        bridge::run_latest(
            task,
            (core, session_id, include_system),
            move |(core, session_id, include_system)| async move {
                let result = service::schema_list(&core, session_id, include_system).await;
                (session_id, result)
            },
        );
    }

    pub fn select_schema(&mut self, schema: &str) {
        if let Some(session_id) = self.conn.active_session {
            self.select_schema_for(session_id, schema);
        }
    }

    pub fn select_schema_for(&mut self, session_id: Uuid, schema: &str) {
        if self.conn.session(session_id).is_none() {
            return;
        }
        if self.conn.active_session != Some(session_id) {
            self.activate_session(session_id);
        }
        let profile_id = self
            .conn
            .session(session_id)
            .map(|session| session.profile_id);
        let Some(explorer) = self.explorer_mut(session_id) else {
            return;
        };
        if explorer.selected_schema.as_deref() == Some(schema) {
            return;
        }
        explorer.selected_schema = Some(schema.to_string());
        explorer.selected_table_key = None;
        explorer.clear_filter();
        self.remember_schema(profile_id, schema);
        self.load_tables_for(session_id, schema.to_string());
    }

    pub fn load_tables(&mut self, schema: String) {
        if let Some(session_id) = self.conn.active_session {
            self.load_tables_for(session_id, schema);
        }
    }

    /// Load a schema's tables for one session, independent of the active session.
    pub fn load_tables_for(&mut self, session_id: Uuid, schema: String) {
        if self.conn.session(session_id).is_none() {
            return;
        }
        if let Some(explorer) = self.explorer_mut(session_id) {
            explorer.tables_loading = true;
            explorer.tables_error = None;
        }
        let core = Arc::clone(&self.core);
        let waker = self.waker.clone();
        let task = self.tables_tasks.entry(session_id).or_insert_with(|| {
            let latest = Latest::default();
            if let Some(waker) = waker {
                latest.set_waker(waker);
            }
            latest
        });
        bridge::run_latest(
            task,
            (core, session_id, schema),
            move |(core, session_id, schema)| async move {
                let result = service::table_list(&core, session_id, &schema).await;
                (session_id, schema, result)
            },
        );
    }

    pub fn refresh_active(&mut self) {
        if let Some(session_id) = self.conn.active_session {
            self.load_schemas_for(session_id);
        }
    }

    pub fn refresh_session(&mut self, session_id: Uuid) {
        self.load_schemas_for(session_id);
    }

    pub fn toggle_access_mode(&mut self) {
        if let Some(session) = self.conn.active().cloned() {
            self.toggle_session_access_mode(session.session_id);
        }
    }

    /// Flip a specific live session between read-only and read-write (the
    /// saved profile default is unchanged).
    pub fn toggle_session_access_mode(&mut self, session_id: Uuid) {
        if self.conn.access_pending {
            return;
        }
        let Some(session) = self.conn.session(session_id).cloned() else {
            return;
        };
        let next = match session.access_mode {
            AccessMode::ReadOnly => AccessMode::ReadWrite,
            AccessMode::ReadWrite => AccessMode::ReadOnly,
        };
        self.conn.access_pending = true;
        self.conn.access_error = None;
        let core = Arc::clone(&self.core);
        bridge::run_latest(
            &self.access_task,
            (core, session_id, next),
            move |(core, session_id, next)| async move {
                let result = service::session_set_access_mode(&core, session_id, next).await;
                (session_id, result)
            },
        );
    }

    fn ping(&mut self, session_id: Uuid) {
        self.ping_pending = true;
        let core = Arc::clone(&self.core);
        bridge::run_latest(
            &self.ping_task,
            (core, session_id),
            move |(core, session_id)| async move {
                let result = service::session_ping(&core, session_id).await;
                (session_id, result)
            },
        );
    }

    /// Ping the active session whenever the window gains focus (port of the
    /// `window` `focus` listener in `StatusBar.tsx`), in addition to the 10 s
    /// periodic ping in `poll`.
    pub fn ping_on_focus(&mut self, focused: bool) {
        if !focused || self.ping_pending {
            return;
        }
        if let Some(session_id) = self.conn.active_session {
            self.ping(session_id);
        }
    }

    // -----------------------------------------------------------------------
    // Poll: apply async results on the UI thread
    // -----------------------------------------------------------------------

    /// Takes landed answers from every `Latest` slot and applies them on the UI
    /// thread. Returns `true` only when visible state changed.
    pub fn poll_state(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = self.poll_updater(tx);
        changed |= self.poll_manager();
        changed |= self.poll_tab_states(now, tx);
        changed |= self.poll_mcp(now, tx);
        changed |= self.poll_settings(now);
        changed |= self.poll_backup(now);
        changed |= self.poll_sql_tabs(now, tx);

        if let Some(result) = self.profiles_task.take() {
            self.conn.profiles_loaded = true;
            match result {
                Ok(profiles) => {
                    let open_manager =
                        profiles.is_empty() && !self.dialogs.contains(DialogId::ConnectionManager);
                    self.conn.profiles = profiles;
                    self.conn.profiles_error = None;
                    if open_manager {
                        self.open_dialog(DialogId::ConnectionManager);
                    }
                }
                Err(err) => {
                    self.conn.profiles_error = Some(localize_error(&err.to_string()).into_owned());
                }
            }
            changed = true;
        }

        if let Some((profile_id, result)) = self.connect_task.take() {
            self.conn.connecting_profile = None;
            let manager_waits = self.manager.connect_waiting == Some(profile_id);
            if manager_waits {
                self.manager.connect_waiting = None;
            }
            let restore_entry = self.begin_restore_connect_result(profile_id);
            match result {
                Ok(info) => {
                    self.conn.connect_error = None;
                    if let Some(existing) = self
                        .conn
                        .sessions
                        .iter_mut()
                        .find(|session| session.session_id == info.session_id)
                    {
                        *existing = info.clone();
                    } else {
                        self.conn.sessions.push(info.clone());
                    }
                    tracing::info!(
                        profile_id = %profile_id,
                        session_id = %info.session_id,
                        "connected"
                    );
                    self.activate_session(info.session_id);
                    if let Some(entry) = &restore_entry {
                        self.apply_restore_tabs(info.session_id, entry);
                    }
                    if manager_waits {
                        self.manager.busy = None;
                        self.manager.draft.clear_secret_text();
                        self.close_manager_now();
                    }
                }
                Err(err) => {
                    if let Some(entry) = &restore_entry {
                        tracing::warn!(
                            profile_id = %entry.profile_id,
                            "could not restore workspace connection; skipping"
                        );
                    }
                    self.conn.connect_error = Some(localize_error(&err.to_string()).into_owned());
                    if manager_waits {
                        self.manager.busy = None;
                        self.manager.error =
                            Some(crate::manager::DisplayError::from_command_error(&err));
                        self.manager.draft.clear_secret_text();
                    }
                }
            }
            changed = true;
        }

        if let Some((session_id, result)) = self.disconnect_task.take() {
            match result {
                Ok(()) => self.remove_session(session_id),
                Err(err) if err.kind_str() == "sessionNotFound" => self.remove_session(session_id),
                Err(err) => {
                    self.conn.connect_error = Some(localize_error(&err.to_string()).into_owned())
                }
            }
            changed = true;
        }

        let schema_task_keys: Vec<Uuid> = self.schemas_tasks.keys().copied().collect();
        for key in schema_task_keys {
            let landed = self.schemas_tasks.get(&key).and_then(|task| task.take());
            let Some((session_id, result)) = landed else {
                continue;
            };
            self.schemas_tasks.remove(&key);
            let mut pick_schema = false;
            if let Some(explorer) = self.explorer_mut(session_id) {
                explorer.schemas_loading = false;
                match result {
                    Ok(schemas) => {
                        explorer.schemas = schemas;
                        explorer.schemas_error = None;
                        pick_schema = true;
                    }
                    Err(err) => {
                        explorer.schemas_error =
                            Some(localize_error(&err.to_string()).into_owned());
                    }
                }
            }
            if pick_schema {
                self.pick_schema_after_load(session_id);
            }
            changed = true;
        }

        let table_task_keys: Vec<Uuid> = self.tables_tasks.keys().copied().collect();
        for key in table_task_keys {
            let landed = self.tables_tasks.get(&key).and_then(|task| task.take());
            let Some((session_id, schema, result)) = landed else {
                continue;
            };
            self.tables_tasks.remove(&key);
            if let Some(explorer) = self.explorer_mut(session_id)
                && explorer.selected_schema.as_deref() == Some(schema.as_str())
            {
                explorer.tables_loading = false;
                match result {
                    Ok(tables) => {
                        explorer.tables_schema = Some(schema);
                        explorer.tables_error = None;
                        explorer.set_tables(tables);
                    }
                    Err(err) => {
                        explorer.tables_error = Some(localize_error(&err.to_string()).into_owned());
                    }
                }
            }
            self.prune_table_menu();
            changed = true;
        }

        if let Some((session_id, result)) = self.ping_task.take()
            && self.conn.active_session == Some(session_id)
        {
            self.ping_pending = false;
            self.last_ping_at = Some(now);
            match result {
                Ok(ms) => {
                    self.last_ping = Some(ms);
                    self.ping_failed = false;
                }
                Err(_) => {
                    self.last_ping = None;
                    self.ping_failed = true;
                }
            }
            changed = true;
        }

        if let Some((session_id, result)) = self.access_task.take() {
            self.conn.access_pending = false;
            match result {
                Ok(mode) => {
                    if let Some(session) = self
                        .conn
                        .sessions
                        .iter_mut()
                        .find(|session| session.session_id == session_id)
                    {
                        session.access_mode = mode;
                        session.server_info.access_mode = mode;
                    }
                    self.conn.access_error = None;
                }
                Err(err) => {
                    self.conn.access_error = Some(localize_error(&err.to_string()).into_owned());
                }
            }
            changed = true;
        }

        changed |= self.poll_workspace(now, tx);

        // Periodic ping while connected (does not itself change visible state).
        if let Some(session_id) = self.conn.active_session
            && !self.ping_pending
            && self
                .last_ping_at
                .is_none_or(|at| now - at >= PING_INTERVAL_SECS)
            && self.ping_started_ever()
        {
            self.ping(session_id);
        }

        if changed {
            tx.instant();
        }
        changed
    }

    fn ping_started_ever(&self) -> bool {
        self.last_ping_at.is_some()
    }

    fn pick_schema_after_load(&mut self, session_id: Uuid) {
        let profile_id = self
            .conn
            .session(session_id)
            .map(|session| session.profile_id);
        let stored = profile_id
            .map(|id| id.to_string())
            .and_then(|key| self.prefs.last_schema_by_profile.get(&key))
            .cloned();
        let Some(explorer) = self.explorer_mut(session_id) else {
            return;
        };
        let names: Vec<String> = explorer.schemas.iter().map(|s| s.name.clone()).collect();
        let current = explorer.selected_schema.clone();
        let selected = current
            .filter(|name| names.iter().any(|n| n == name))
            .or_else(|| stored.filter(|name| names.iter().any(|n| n == name)))
            .or_else(|| names.iter().find(|name| name.as_str() == "public").cloned())
            .or_else(|| names.first().cloned());
        explorer.selected_schema = selected.clone();
        if selected.is_none() {
            *explorer.tables = Vec::new();
            explorer.tables_loading = false;
            explorer.tables_error = None;
            explorer.tables_schema = None;
            explorer.selected_table_key = None;
        }
        self.prune_table_menu();
        if let Some(schema) = selected {
            self.remember_schema(profile_id, &schema);
            self.load_tables_for(session_id, schema);
        }
    }
}

// ---------------------------------------------------------------------------
// Key handling (App::on_key_capture and element-level handlers)
// ---------------------------------------------------------------------------

/// Global hotkeys via `App::on_key_capture` (port of `src/hooks/useHotkeys.ts`).
///
/// The command palette (`Mod+K`) works even while typing or when another modal
/// is open. Escape closes the top-most dialog/palette. Other shortcuts are
/// ignored while typing in a field or while a modal is open.
pub fn on_key_capture(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.is_command('k') && !ev.mods.alt && !ev.mods.shift {
        s.toggle_palette();
        return true;
    }
    if ev.key == Key::Escape {
        if s.dialogs.is_open() {
            s.escape_top_dialog(tx);
            return true;
        }
        // While the calendar popover of an inline date/date-time editor is
        // open, Escape belongs to the popover (it closes the calendar).
        if s.data_editing_picker_open_active() {
            return false;
        }
        // Escape cancels an open inline cell editor and returns focus to the grid.
        if s.data_cancel_editing_active(tx) {
            tx.instant();
            return true;
        }
        // Esc anywhere while a query is running cancels it (port of the
        // window-level Escape handler in SqlTab.tsx).
        if let Some(tab_id) = s.active_tab_id().map(str::to_owned)
            && s.sql_tabs.get(&tab_id).is_some_and(|st| st.running)
        {
            s.sql_cancel(&tab_id, tx);
            tx.instant();
            return true;
        }
        if s.data_close_inspector_active() {
            tx.instant();
            return true;
        }
        return false;
    }
    // Save works while typing in the SQL editor.
    if ev.is_command('s')
        && !ev.mods.shift
        && !ev.mods.alt
        && !s.dialogs.is_open()
        && let Some(tab_id) = s
            .active_tab()
            .filter(|tab| tab.kind == TabKind::Sql)
            .map(|tab| tab.id.clone())
    {
        s.save_query(&tab_id);
        tx.instant();
        return true;
    }
    if s.dialogs.is_open() || tx.text_focused() {
        return false;
    }
    if ev.is_command('c') && ev.mods.shift && !ev.mods.alt {
        s.open_dialog(DialogId::ConnectionManager);
        return true;
    }
    if ev.is_command('t') && !ev.mods.shift && !ev.mods.alt {
        return s.new_sql_tab_active();
    }
    if ev.is_command('w') && !ev.mods.shift && !ev.mods.alt {
        s.close_active_tab();
        return true;
    }
    if ev.mods.ctrl && ev.key == Key::Tab && !ev.mods.alt {
        s.cycle_tab(if ev.mods.shift { -1 } else { 1 });
        return true;
    }
    if ev.key == Key::Function(5) {
        if let Some(tab_id) = s.active_tab_id().map(str::to_string)
            && s.data_tabs.contains_key(&tab_id)
        {
            s.data_refresh(&tab_id);
            tx.instant();
            return true;
        }
        s.refresh_active();
        return true;
    }
    if matches!(&ev.key, Key::Text(text) if text == "/")
        && !ev.mods.cmd
        && !ev.mods.ctrl
        && !ev.mods.alt
        && !ev.mods.shift
    {
        if s.prefs.sidebar_collapsed {
            s.prefs.sidebar_collapsed = false;
            s.persist_prefs();
            tx.instant();
        }
        if let Some(session_id) = s.conn.active_session {
            if let Some(explorer) = s.explorer_mut(session_id) {
                explorer.expanded = true;
            }
            tx.focus(crate::ui::sidebar::table_filter_key(session_id), true);
        }
        return true;
    }
    false
}

/// Rune window focus hook (`App::on_focus`).
pub fn on_window_focus(s: &mut AppState, focused: bool, _tx: &mut Tx) {
    s.ping_on_focus(focused);
}

/// Quit-consent hook (`App::on_quit_request_with_reason`). The app has no
/// unsaved-document prompt, so every quit — including `QuitReason::Update`
/// update restarts — is approved.
pub fn on_quit_request_with_reason(
    _s: &mut AppState,
    _reason: rune::QuitReason,
    _tx: &mut Tx,
) -> rune::QuitResponse {
    rune::QuitResponse::Quit
}

/// Sidebar key capture: Enter opens the selected table's Data tab, Shift+Enter
/// opens its Structure tab (port of the TableList Enter handling).
pub fn sidebar_key_preview(s: &mut AppState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.key != Key::Enter || ev.mods.cmd || ev.mods.alt || ev.mods.ctrl {
        return false;
    }
    let kind = if ev.mods.shift {
        TabKind::Structure
    } else {
        TabKind::Data
    };
    s.open_selected_table(kind)
}

/// Filter input keys for one session: arrows move the selected row (and focus
/// the newly selected table), Escape clears the filter.
pub fn filter_key_for(session_id: Uuid, s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.conn.session(session_id).is_none() {
        return false;
    }
    match ev.key {
        Key::Down => sidebar_move_selection(s, session_id, 1, tx),
        Key::Up => sidebar_move_selection(s, session_id, -1, tx),
        Key::Escape => {
            let has_filter = s
                .explorer(session_id)
                .is_some_and(|explorer| !explorer.filter.text.is_empty());
            if has_filter {
                if let Some(explorer) = s.explorer_mut(session_id) {
                    explorer.clear_filter();
                }
                tx.instant();
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Filter input keys for the active session (kept for callers/tests).
pub fn filter_key(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(session_id) = s.conn.active_session else {
        return false;
    };
    filter_key_for(session_id, s, ev, tx)
}

/// Move the selected table within one session's filtered list. When the
/// selection crosses the first/last row, focus moves to the adjacent session
/// section so keyboard navigation works across sidebar sections.
pub fn sidebar_move_selection(s: &mut AppState, session_id: Uuid, delta: i32, tx: &mut Tx) -> bool {
    if s.conn.session(session_id).is_none() {
        return false;
    }
    if s.conn.active_session != Some(session_id) {
        s.activate_session(session_id);
    }
    let moved = {
        let Some(explorer) = s.explorer_mut(session_id) else {
            return false;
        };
        let visible = explorer.visible_rows();
        if visible.is_empty() {
            None
        } else {
            let current = explorer.selected_table_key.as_deref().and_then(|key| {
                visible
                    .iter()
                    .position(|&index| table_key_of(&explorer.tables[index]) == key)
            });
            let at_edge = match current {
                Some(index) => {
                    (delta > 0 && index + 1 >= visible.len()) || (delta < 0 && index == 0)
                }
                None => false,
            };
            if at_edge {
                None
            } else {
                explorer.move_selection(delta).map(|key| {
                    let table = explorer
                        .table_by_key(&key)
                        .map(|table| (table.schema.clone(), table.name.clone()));
                    (key, table)
                })
            }
        }
    };
    let Some((key, table)) = moved else {
        // Cross to the previous/next session section.
        return sidebar_focus_adjacent_session(s, session_id, delta, tx);
    };
    if let Some((schema, name)) = table {
        let row = crate::ui::sidebar::row_key_for(session_id, &schema, &name);
        tx.scroll_into_view(row.clone());
        tx.focus(row, false);
    }
    let _ = key;
    tx.instant();
    true
}

/// Focus the adjacent sidebar session header (or its first/last table row).
fn sidebar_focus_adjacent_session(
    s: &mut AppState,
    session_id: Uuid,
    delta: i32,
    tx: &mut Tx,
) -> bool {
    let sessions: Vec<Uuid> = s
        .conn
        .sessions
        .iter()
        .map(|session| session.session_id)
        .collect();
    let Some(index) = sessions.iter().position(|id| *id == session_id) else {
        return false;
    };
    let next_index = index as i32 + delta;
    if next_index < 0 || next_index >= sessions.len() as i32 {
        return false;
    }
    let next_session = sessions[next_index as usize];
    s.activate_session(next_session);
    let target = if delta > 0 {
        // Moving down: land on the first table of the next expanded section.
        let first = s.explorer_mut(next_session).and_then(|explorer| {
            if !explorer.expanded {
                return None;
            }
            let visible = explorer.visible_rows();
            let index = *visible.first()?;
            let table = explorer.tables.get(index)?;
            Some((table.schema.clone(), table.name.clone()))
        });
        match first {
            Some((schema, name)) => {
                let key = table_key(&schema, &name);
                if let Some(explorer) = s.explorer_mut(next_session) {
                    explorer.selected_table_key = Some(key);
                }
                let row = crate::ui::sidebar::row_key_for(next_session, &schema, &name);
                tx.scroll_into_view(row.clone());
                row
            }
            None => crate::ui::sidebar::session_header_key(next_session),
        }
    } else {
        // Moving up: land on the last table of the previous expanded section.
        let last = s.explorer_mut(next_session).and_then(|explorer| {
            if !explorer.expanded {
                return None;
            }
            let visible = explorer.visible_rows();
            let index = *visible.last()?;
            let table = explorer.tables.get(index)?;
            Some((table.schema.clone(), table.name.clone()))
        });
        match last {
            Some((schema, name)) => {
                let key = table_key(&schema, &name);
                if let Some(explorer) = s.explorer_mut(next_session) {
                    explorer.selected_table_key = Some(key);
                }
                let row = crate::ui::sidebar::row_key_for(next_session, &schema, &name);
                tx.scroll_into_view(row.clone());
                row
            }
            None => crate::ui::sidebar::session_header_key(next_session),
        }
    };
    tx.focus(target, false);
    tx.instant();
    true
}

/// Command palette search field keys: arrows move the highlight, Enter runs the
/// active command, Tab is swallowed.
pub fn palette_key(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Down => {
            let len = palette_results_len(s);
            if len > 0 {
                s.palette.active = (s.palette.active.min(len - 1) + 1) % len;
            }
            true
        }
        Key::Up => {
            let len = palette_results_len(s);
            if len > 0 {
                s.palette.active = (s.palette.active.min(len - 1) + len - 1) % len;
            }
            true
        }
        Key::Enter => {
            let items = palette::build_items(s);
            let order = palette::filter_items(&items, &s.palette.query.text);
            if !order.is_empty() {
                let index = s.palette.active.min(order.len() - 1);
                let id = items[order[index]].id.clone();
                s.run_palette_id(&id, tx);
            }
            true
        }
        Key::Tab => true,
        Key::Escape => {
            s.close_palette();
            true
        }
        _ => false,
    }
}

fn palette_results_len(s: &AppState) -> usize {
    let items = palette::build_items(s);
    palette::filter_items(&items, &s.palette.query.text).len()
}

/// `AppSpec::poll` entry point: applies landed async results.
pub fn poll(s: &mut AppState, now: f64, tx: &mut Tx) -> bool {
    s.poll_state(now, tx)
}
