//! Deterministic demo state for headless snapshots (`--scene demo`,
//! `--scene demo-data`) and integration tests. No network or keyring access is
//! performed: the core uses an in-memory secret store and a throwaway config
//! directory under the OS temp folder.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use app_core::dto::SessionInfo;
use app_core::mcp::McpState;
use db_core::{
    ConnectionProfile, DEFAULT_CONNECT_TIMEOUT_MS, DEFAULT_STATEMENT_TIMEOUT_MS, DbKind,
    MemorySecretStore, SchemaInfo, ServerInfo, SslConfig, TableInfo, TableKind, TableRef,
};
use uuid::Uuid;

use crate::state::AppState;
use crate::tabs::TabKind;

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(1);

/// Saved profile id used by the demo fixture scenes.
pub fn demo_profile_id() -> Uuid {
    Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111)
}

/// Open session id used by the demo fixture scenes.
pub fn demo_session_id() -> Uuid {
    Uuid::from_u128(0xaaaa_aaaa_aaaa_4aaa_8aaa_aaaa_aaaa_aaaa)
}

/// Saved profile id of the demo `staging` profile.
pub fn demo_staging_profile_id() -> Uuid {
    Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222)
}

/// Open session id of the second demo session (`staging`).
pub fn demo_staging_session_id() -> Uuid {
    Uuid::from_u128(0xbbbb_bbbb_bbbb_4bbb_8bbb_bbbb_bbbb_bbbb)
}

fn temp_config_dir() -> PathBuf {
    let n = NEXT_FIXTURE.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("nullpunkt-test-{}-{n}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Build an `AppState` backed by a fresh temporary config directory and an
/// in-memory secret store.
pub fn fixture() -> AppState {
    fixture_with_mcp(false, &[])
}

/// Like [`fixture`], with a pre-written `mcp.json` (enabled/exposed settings
/// loaded by `McpState::new` before the UI subscribes).
pub fn fixture_with_mcp(enabled: bool, exposed_profile_ids: &[Uuid]) -> AppState {
    let config_dir = temp_config_dir();
    let mcp_json = serde_json::json!({
        "version": 1,
        "enabled": enabled,
        "exposedProfileIds": exposed_profile_ids,
    });
    let _ = std::fs::write(
        config_dir.join("mcp.json"),
        serde_json::to_string_pretty(&mcp_json).unwrap_or_default(),
    );
    let core = Arc::new(
        app_core::state::AppState::new(&config_dir, Arc::new(MemorySecretStore::new()))
            .expect("temporary core state"),
    );
    let mcp = McpState::new(&config_dir).expect("temporary MCP state");
    AppState::new(core, mcp, config_dir)
}

fn profile(id: Uuid, name: &str, host: &str, database: &str) -> ConnectionProfile {
    ConnectionProfile {
        id,
        name: name.into(),
        kind: DbKind::Postgres,
        host: host.into(),
        port: 5432,
        database: database.into(),
        username: "demo".into(),
        ssl: SslConfig::default(),
        read_only: true,
        statement_timeout_ms: DEFAULT_STATEMENT_TIMEOUT_MS,
        connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
        tab_label: None,
        tab_color: None,
        ssh_tunnel: None,
    }
}

fn table(
    schema: &str,
    name: &str,
    kind: TableKind,
    estimated_rows: Option<i64>,
    size_bytes: Option<i64>,
) -> TableInfo {
    TableInfo {
        schema: schema.into(),
        name: name.into(),
        kind,
        estimated_rows,
        size_bytes,
        comment: None,
    }
}

/// Populate `s` with a connected fake session, schemas and tables (no tabs
/// open, so the Welcome tab is visible).
pub fn seed_demo(s: &mut AppState) {
    s.demo_mode = true;
    s.prefs.theme = crate::theme::ThemeMode::System;
    s.prefs.language = crate::i18n::Language::System;
    s.prefs.sidebar_collapsed = false;
    s.prefs.sidebar_width = crate::prefs::SIDEBAR_DEFAULT_WIDTH;
    s.app_info = Some(app_core::service::app_info(&s.core));
    s.startup_started = true;

    let profile_id = demo_profile_id();
    let staging_id = Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222);
    let session_id = demo_session_id();
    let server = ServerInfo {
        kind: DbKind::Postgres,
        version: "16.4".into(),
        database: "nullpunkt".into(),
        user: "demo".into(),
        access_mode: db_core::AccessMode::ReadOnly,
    };
    let session = SessionInfo {
        session_id,
        profile_id,
        profile_name: "local".into(),
        kind: DbKind::Postgres,
        access_mode: db_core::AccessMode::ReadOnly,
        server_info: server,
    };

    s.conn.profiles = vec![
        profile(profile_id, "local", "localhost", "nullpunkt"),
        profile(staging_id, "staging", "db.staging.internal", "app"),
    ];
    s.conn.profiles_loaded = true;
    s.conn.profiles_error = None;
    s.conn.sessions = vec![session];
    s.conn.active_session = Some(session_id);
    s.conn.connecting_profile = None;
    s.conn.connect_error = None;

    s.explorer.reset_for_session(session_id);
    s.explorer.schemas = vec![
        SchemaInfo {
            name: "public".into(),
            owner: Some("demo".into()),
            is_system: false,
        },
        SchemaInfo {
            name: "analytics".into(),
            owner: Some("demo".into()),
            is_system: false,
        },
    ];
    s.explorer.selected_schema = Some("public".into());
    s.explorer.tables_schema = Some("public".into());
    s.explorer.schemas_loading = false;
    s.explorer.tables_loading = false;
    s.explorer.set_tables(vec![
        table(
            "public",
            "users",
            TableKind::Table,
            Some(12_840),
            Some(24_576),
        ),
        table(
            "public",
            "orders",
            TableKind::Table,
            Some(48_210),
            Some(1_572_864),
        ),
        table(
            "public",
            "order_items",
            TableKind::Table,
            Some(182_340),
            Some(6_291_456),
        ),
        table(
            "public",
            "product_catalog",
            TableKind::Table,
            Some(2_600),
            Some(131_072),
        ),
        table(
            "public",
            "audit_log",
            TableKind::PartitionedTable,
            Some(9_000),
            Some(2_097_152),
        ),
        table(
            "public",
            "active_orders",
            TableKind::View,
            Some(1_200),
            None,
        ),
        table(
            "public",
            "monthly_revenue",
            TableKind::MaterializedView,
            Some(24),
            Some(16_384),
        ),
    ]);
    s.explorer.selected_table_key = Some("public.orders".into());

    s.tabs = crate::tabs::Tabs::default();
    s.palette = crate::palette::PaletteState::default();
    s.dialogs = crate::state::Dialogs::default();

    s.last_ping = Some(12.4);
    s.ping_failed = false;
    s.ping_pending = false;
    s.update = crate::updates::UpdateStatus::Idle;
    s.restore_on_next_start = false;
    s.update_restore = false;
}

fn demo_table() -> TableRef {
    TableRef {
        schema: "public".into(),
        name: "orders".into(),
    }
}

fn seed_data_tab(
    s: &mut AppState,
    selected: Option<(usize, usize)>,
    inspect: Option<(usize, usize)>,
) {
    let Some(session) = s.conn.active_session else {
        return;
    };
    let table = demo_table();
    let tab_id = s
        .tabs
        .open_table_tab(session, TabKind::Data, table.clone(), Some(48_210));
    let req = db_core::RowsRequest {
        table,
        offset: 0,
        limit: crate::limits::DEFAULT_LIMITS.max_rows as u32,
        sort: Vec::new(),
        quick_filter: None,
    };
    let mut state = crate::data::seeded_data_tab(tab_id.clone(), session, req.table.clone(), &req);
    state.selection = selected.map(|(row, col)| crate::grid::GridCoordinate::new(row, col));
    state.inspect = inspect.map(|(row, col)| crate::grid::GridCoordinate::new(row, col));
    s.data_tabs.insert(tab_id, state);
}

/// `seed_demo` plus a seeded Data tab for `public.orders` with a selected cell.
pub fn seed_demo_data(s: &mut AppState) {
    seed_demo(s);
    seed_data_tab(s, Some((2, 2)), None);
}

pub fn seed_demo_data_dark(s: &mut AppState) {
    seed_demo_data(s);
    s.prefs.theme = crate::theme::ThemeMode::Dark;
}

pub fn seed_demo_data_light(s: &mut AppState) {
    seed_demo_data(s);
    s.prefs.theme = crate::theme::ThemeMode::Light;
}

fn seed_demo_update_ready(s: &mut AppState, dark: bool) {
    seed_demo(s);
    s.prefs.theme = if dark {
        crate::theme::ThemeMode::Dark
    } else {
        crate::theme::ThemeMode::Light
    };
    s.update = crate::updates::UpdateStatus::Ready {
        version: "0.2.0".into(),
    };
}

/// Demo scene: a verified update is staged, dark theme (titlebar Update button).
pub fn seed_demo_update_ready_dark(s: &mut AppState) {
    seed_demo_update_ready(s, true);
}

/// Demo scene: a verified update is staged, light theme (titlebar Update button).
pub fn seed_demo_update_ready_light(s: &mut AppState) {
    seed_demo_update_ready(s, false);
}

pub fn seed_demo_data_inspector_dark(s: &mut AppState) {
    seed_demo(s);
    seed_data_tab(s, Some((1, 4)), Some((1, 4)));
    s.prefs.theme = crate::theme::ThemeMode::Dark;
}

pub fn seed_demo_data_inspector_light(s: &mut AppState) {
    seed_demo(s);
    seed_data_tab(s, Some((1, 4)), Some((1, 4)));
    s.prefs.theme = crate::theme::ThemeMode::Light;
}

fn seed_structure(s: &mut AppState) {
    seed_demo(s);
    if let Some(session) = s.conn.active_session {
        let table = demo_table();
        let tab_id = s
            .tabs
            .open_table_tab(session, TabKind::Structure, table.clone(), None);
        let state = crate::data::seeded_structure_tab(tab_id.clone(), session, table);
        s.structure_tabs.insert(tab_id, state);
    }
}

pub fn seed_demo_structure_dark(s: &mut AppState) {
    seed_structure(s);
    s.prefs.theme = crate::theme::ThemeMode::Dark;
}

pub fn seed_demo_structure_light(s: &mut AppState) {
    seed_structure(s);
    s.prefs.theme = crate::theme::ThemeMode::Light;
}

/// Demo state value for tests.
pub fn demo_state() -> AppState {
    let mut s = fixture();
    seed_demo(&mut s);
    s
}

/// Add the second open `staging` session with its own explorer state (both
/// sections expanded by default). Keeps `local` active.
pub fn seed_demo_two_sessions(s: &mut AppState) {
    if s.conn
        .sessions
        .iter()
        .any(|session| session.session_id == demo_staging_session_id())
    {
        return;
    }
    let staging_id = demo_staging_profile_id();
    if !s
        .conn
        .profiles
        .iter()
        .any(|profile| profile.id == staging_id)
    {
        s.conn
            .profiles
            .push(profile(staging_id, "staging", "db.staging.internal", "app"));
    }
    let session_id = demo_staging_session_id();
    s.conn.sessions.push(SessionInfo {
        session_id,
        profile_id: staging_id,
        profile_name: "staging".into(),
        kind: DbKind::Postgres,
        access_mode: db_core::AccessMode::ReadOnly,
        server_info: ServerInfo {
            kind: DbKind::Postgres,
            version: "15.8".into(),
            database: "app".into(),
            user: "demo".into(),
            access_mode: db_core::AccessMode::ReadOnly,
        },
    });
    let mut explorer = crate::explorer::Explorer::default();
    explorer.reset_for_session(session_id);
    explorer.include_system = s.prefs.include_system;
    explorer.schemas = vec![
        SchemaInfo {
            name: "public".into(),
            owner: Some("demo".into()),
            is_system: false,
        },
        SchemaInfo {
            name: "billing".into(),
            owner: Some("demo".into()),
            is_system: false,
        },
    ];
    explorer.selected_schema = Some("public".into());
    explorer.tables_schema = Some("public".into());
    explorer.set_tables(vec![
        table(
            "public",
            "customers",
            TableKind::Table,
            Some(12_400),
            Some(49_152),
        ),
        table(
            "public",
            "invoices",
            TableKind::Table,
            Some(87_900),
            Some(3_145_728),
        ),
        table(
            "public",
            "shipments",
            TableKind::Table,
            Some(31_200),
            Some(786_432),
        ),
        table(
            "public",
            "pending_invoices",
            TableKind::View,
            Some(1_450),
            None,
        ),
    ]);
    explorer.selected_table_key = Some("public.invoices".into());
    s.inactive_explorers.insert(session_id, explorer);
}

/// Demo state with two open sessions (see [`seed_demo_two_sessions`]).
pub fn demo_two_sessions_state() -> AppState {
    let mut s = demo_state();
    seed_demo_two_sessions(&mut s);
    s
}

/// Sidebar snapshot scene: two sessions, `staging` collapsed and the active
/// `local` filter highlighting matching table names.
pub fn seed_demo_phase6b_sidebar(s: &mut AppState, dark: bool) {
    seed_demo(s);
    seed_demo_two_sessions(s);
    s.prefs.theme = if dark {
        crate::theme::ThemeMode::Dark
    } else {
        crate::theme::ThemeMode::Light
    };
    s.explorer.filter.replace_text("order");
    s.explorer.sync_filter();
    if let Some(staging) = s.inactive_explorers.get_mut(&demo_staging_session_id()) {
        staging.expanded = false;
    }
}

pub fn seed_demo_phase6b_sidebar_dark(s: &mut AppState) {
    seed_demo_phase6b_sidebar(s, true);
}

pub fn seed_demo_phase6b_sidebar_light(s: &mut AppState) {
    seed_demo_phase6b_sidebar(s, false);
}

/// Settings snapshot scene: left section navigation.
pub fn seed_demo_phase6b_settings_nav(s: &mut AppState, dark: bool) {
    seed_demo_settings(s, crate::settings::SettingsSection::QueryLimits, dark);
}

pub fn seed_demo_phase6b_settings_nav_dark(s: &mut AppState) {
    seed_demo_phase6b_settings_nav(s, true);
}

pub fn seed_demo_phase6b_settings_nav_light(s: &mut AppState) {
    seed_demo_phase6b_settings_nav(s, false);
}

/// Backup dialog snapshot scene on the Backup form with the tab strip visible.
pub fn seed_demo_phase6b_backup_tabs(s: &mut AppState, dark: bool) {
    seed_demo(s);
    s.prefs.theme = if dark {
        crate::theme::ThemeMode::Dark
    } else {
        crate::theme::ThemeMode::Light
    };
    s.backup.tools_status = Some(demo_tools_status());
    s.backup.tools_loading = false;
    s.backup.tab = crate::backup::BackupDialogTab::Backup;
    s.backup.log_open = true;
    s.dialogs.open(crate::state::DialogId::Backup);
}

pub fn seed_demo_phase6b_backup_tabs_dark(s: &mut AppState) {
    seed_demo_phase6b_backup_tabs(s, true);
}

pub fn seed_demo_phase6b_backup_tabs_light(s: &mut AppState) {
    seed_demo_phase6b_backup_tabs(s, false);
}

/// Demo state with a seeded Data tab (500 rows of synthetic orders).
pub fn demo_data_state() -> AppState {
    let mut s = fixture();
    seed_demo_data(&mut s);
    s
}

/// Demo state with a seeded Structure tab.
pub fn demo_structure_state() -> AppState {
    let mut s = fixture();
    seed_structure(&mut s);
    s
}

fn set_demo_read_write(s: &mut AppState) {
    let session_id = demo_session_id();
    if let Some(session) = s
        .conn
        .sessions
        .iter_mut()
        .find(|session| session.session_id == session_id)
    {
        session.access_mode = db_core::AccessMode::ReadWrite;
        session.server_info.access_mode = db_core::AccessMode::ReadWrite;
    }
}

/// Open a demo SQL tab with the given SQL and no prepared outcome. Returns the
/// tab id.
pub fn open_demo_sql_tab(s: &mut AppState, sql: &str) -> String {
    let session = demo_session_id();
    let tab_id = s
        .tabs
        .new_sql_tab(session, Some(sql.to_string()), None, true);
    let state = crate::sql_tab::SqlTabState::new(
        tab_id.clone(),
        session,
        sql.to_string(),
        s.prefs.sql_split,
        true,
        None,
    );
    s.sql_tabs.insert(tab_id.clone(), state);
    tab_id
}

fn seed_demo_sql_outcome(s: &mut AppState, tab_id: &str, sql: &str, read_only: bool) {
    let outcome =
        crate::sql_tab::prepared_demo_outcome(sql, true, read_only, None).expect("demo outcome");
    let elapsed = outcome.elapsed_ms;
    let state_outcome = crate::sql_tab::build_outcome_state(tab_id, 1, outcome);
    let session = demo_session_id();
    if let Some(state) = s.sql_tabs.get_mut(tab_id) {
        state.outcome = Some(state_outcome);
        state.last_elapsed_ms = Some(elapsed);
        state.active_result = 0;
        if let Some(grid) = state.result_grid_mut(0) {
            grid.selection = Some(crate::grid::GridCoordinate::new(1, 1));
        }
    }
    if let Some(state) = s.sql_tabs.get(tab_id) {
        let stats = state.stats();
        s.tabs.set_stats(session, tab_id, stats);
    }
}

/// Demo state with an active SQL tab whose query is highlighted and has a
/// prepared result grid (used by headless tests and snapshots).
pub fn demo_sql_state(sql: &str) -> AppState {
    let mut s = fixture();
    seed_demo(&mut s);
    let tab_id = open_demo_sql_tab(&mut s, sql);
    seed_demo_sql_outcome(&mut s, &tab_id, sql, true);
    s
}

/// Demo state with an active read-write SQL tab (for danger/guardrail tests).
pub fn demo_sql_rw_state(sql: &str) -> AppState {
    let mut s = fixture();
    seed_demo(&mut s);
    set_demo_read_write(&mut s);
    open_demo_sql_tab(&mut s, sql);
    s
}

fn demo_mcp_status() -> app_core::dto::McpStatus {
    app_core::dto::McpStatus {
        enabled: true,
        listening: true,
        clients_connected: 1,
        exposed_profile_ids: vec![demo_profile_id()],
        command: "nullpunkt".into(),
        args: vec!["--mcp".into()],
        config_snippet: "{\n  \"mcpServers\": {\n    \"nullpunkt\": {\n      \"command\": \"nullpunkt\",\n      \"args\": [\"--mcp\"]\n    }\n  }\n}".into(),
        client_setups: app_core::mcp::client_setups("nullpunkt", &["--mcp".into()]),
        error: None,
    }
}

/// Demo state with MCP enabled and the demo profile exposed.
pub fn demo_mcp_state(sql: &str) -> AppState {
    let mut s = fixture();
    seed_demo(&mut s);
    s.mcp_bridge.clear();
    s.mcp_ui.status = Some(demo_mcp_status());
    let tab_id = open_demo_sql_tab(&mut s, sql);
    seed_demo_sql_outcome(&mut s, &tab_id, sql, true);
    let now = crate::mcp::now_millis();
    s.mcp_ui.now_ms = now;
    let proposal = app_core::dto::McpProposal {
        id: Uuid::from_u128(0x6666_6666_6666_4666_8666_6666_6666_6666),
        tab_id: Some(tab_id.clone()),
        session_id: demo_session_id(),
        open_new_tab: false,
        title: Some("Proposed query".into()),
        explanation: None,
        sql: "SELECT 1;".into(),
        classification: "read".into(),
        dangers: Vec::new(),
        created_at: now,
    };
    s.mcp_ui.proposals_by_tab.insert(tab_id, vec![proposal]);
    s
}

pub fn seed_demo_sql_dark(s: &mut AppState) {
    seed_demo(s);
    let sql = "SELECT id, customer, status, total, is_paid\nFROM public.orders\nWHERE status = 'paid'\nORDER BY created_at DESC\nLIMIT 50;";
    let tab_id = open_demo_sql_tab(s, sql);
    seed_demo_sql_outcome(s, &tab_id, sql, true);
    s.prefs.theme = crate::theme::ThemeMode::Dark;
}

pub fn seed_demo_sql_light(s: &mut AppState) {
    seed_demo_sql_dark(s);
    s.prefs.theme = crate::theme::ThemeMode::Light;
}

/// Saved queries in a temporary directory (scenes run on the real config
/// directory, which must stay untouched), with the active tab linked to one.
fn seed_demo_saved_queries(s: &mut AppState) {
    use db_core::DbKind;

    seed_demo_sql_dark(s);
    s.saved_queries = crate::saved_queries::SavedQueryStore::load(&temp_config_dir());
    for (name, sql, kind) in [
        ("Open invoices", "SELECT * FROM invoices;", DbKind::Postgres),
        (
            "Monthly revenue by customer segment including refunds and discounts",
            "SELECT 1;",
            DbKind::Postgres,
        ),
        ("Active users", "SELECT * FROM users;", DbKind::MySql),
    ] {
        s.saved_queries
            .create(name, sql, kind)
            .expect("demo saved query");
    }
    let session = demo_session_id();
    let tab_id = s
        .active_tab_id()
        .map(str::to_owned)
        .expect("active SQL tab");
    s.tabs.set_title(session, &tab_id, "Paid orders");
    s.save_query(&tab_id);
}

pub fn seed_demo_saved_queries_dark(s: &mut AppState) {
    seed_demo_saved_queries(s);
    s.open_saved_queries();
    s.prefs.theme = crate::theme::ThemeMode::Dark;
}

pub fn seed_demo_saved_queries_light(s: &mut AppState) {
    seed_demo_saved_queries_dark(s);
    s.prefs.theme = crate::theme::ThemeMode::Light;
}

pub fn seed_demo_query_name_dark(s: &mut AppState) {
    seed_demo_saved_queries(s);
    if let Some(tab_id) = s.active_tab_id().map(str::to_owned) {
        s.open_rename_tab(&tab_id);
    }
    s.prefs.theme = crate::theme::ThemeMode::Dark;
}

pub fn seed_demo_query_name_light(s: &mut AppState) {
    seed_demo_query_name_dark(s);
    s.prefs.theme = crate::theme::ThemeMode::Light;
}

fn seed_demo_danger(s: &mut AppState) {
    seed_demo(s);
    set_demo_read_write(s);
    let sql = "DROP TABLE public.legacy_events;";
    let tab_id = open_demo_sql_tab(s, sql);
    let dangers = db_core::detect_dangers(sql);
    if let Some(state) = s.sql_tabs.get_mut(&tab_id) {
        state.pending_danger = Some(crate::sql_tab::PendingDanger {
            sql: sql.to_string(),
            base_offset: 0,
            full_sql: sql.to_string(),
            max_rows: None,
            dangers,
        });
    }
    s.dialogs.open(crate::state::DialogId::SqlDanger);
}

pub fn seed_demo_danger_dark(s: &mut AppState) {
    seed_demo_danger(s);
    s.prefs.theme = crate::theme::ThemeMode::Dark;
}

pub fn seed_demo_danger_light(s: &mut AppState) {
    seed_demo_danger(s);
    s.prefs.theme = crate::theme::ThemeMode::Light;
}

fn seed_demo_mcp(s: &mut AppState) {
    s.prefs.theme = crate::theme::ThemeMode::Dark;
    s.mcp_bridge.clear();
    s.mcp_ui.status = Some(demo_mcp_status());
    let sql = "SELECT id, customer, total, status\nFROM public.orders\nWHERE total > 500\nORDER BY total DESC\nLIMIT 25;";
    let tab_id = open_demo_sql_tab(s, sql);
    seed_demo_sql_outcome(s, &tab_id, sql, true);
    let now = crate::mcp::now_millis();
    s.mcp_ui.now_ms = now;
    let proposal = app_core::dto::McpProposal {
        id: Uuid::from_u128(0x5555_5555_5555_4555_8555_5555_5555_5555),
        tab_id: Some(tab_id.clone()),
        session_id: demo_session_id(),
        open_new_tab: false,
        title: Some("Slow orders over 500".into()),
        explanation: Some(
            "Lists the highest-value orders so you can review recent large purchases."
                .into(),
        ),
        sql: "SELECT id, customer, status, total\nFROM public.orders\nWHERE total > 500\nORDER BY total DESC\nLIMIT 25;".into(),
        classification: "read".into(),
        dangers: Vec::new(),
        created_at: now.saturating_sub(120_000),
    };
    s.mcp_ui.proposals_by_tab.insert(tab_id, vec![proposal]);
}

pub fn seed_demo_mcp_dark(s: &mut AppState) {
    seed_demo(s);
    seed_demo_mcp(s);
    s.prefs.theme = crate::theme::ThemeMode::Dark;
}

pub fn seed_demo_mcp_light(s: &mut AppState) {
    seed_demo(s);
    seed_demo_mcp(s);
    s.prefs.theme = crate::theme::ThemeMode::Light;
}

/// Deterministic fake seed result for demo mode (no backend call).
#[cfg(debug_assertions)]
pub fn demo_seed_result(
    options: &app_core::debug_seed::SeedOptions,
) -> app_core::debug_seed::SeedResult {
    use app_core::debug_seed::SeedResult;
    let rows = i64::from(options.rows);
    let customers = (rows / 10).max(1);
    let order_items = rows * 2 + (rows + 1) / 2;
    SeedResult {
        schema: options.schema.clone(),
        counts: vec![
            ("customers".into(), customers),
            ("products".into(), 200),
            ("orders".into(), rows),
            ("order_items".into(), order_items),
            ("all_types".into(), 50),
            ("order_summary (view)".into(), customers),
        ],
        duration_ms: 1_250,
    }
}

/// Demo status for the external PostgreSQL backup tools.
pub fn demo_tools_status() -> app_core::dto::BackupToolsStatus {
    use app_core::dto::{BackupToolsStatus, ToolInfo};
    BackupToolsStatus {
        tools_dir: Some("C:\\Program Files\\PostgreSQL\\17\\bin".into()),
        pg_dump: Some(ToolInfo {
            path: "C:\\Program Files\\PostgreSQL\\17\\bin\\pg_dump.exe".into(),
            version: Some("17.2".into()),
        }),
        pg_restore: Some(ToolInfo {
            path: "C:\\Program Files\\PostgreSQL\\17\\bin\\pg_restore.exe".into(),
            version: Some("17.2".into()),
        }),
        psql: Some(ToolInfo {
            path: "C:\\Program Files\\PostgreSQL\\17\\bin\\psql.exe".into(),
            version: Some("17.2".into()),
        }),
    }
}

fn seed_demo_settings(s: &mut AppState, section: crate::settings::SettingsSection, dark: bool) {
    seed_demo(s);
    s.prefs.theme = if dark {
        crate::theme::ThemeMode::Dark
    } else {
        crate::theme::ThemeMode::Light
    };
    s.mcp_bridge.clear();
    s.mcp_ui.status = Some(demo_mcp_status());
    let now = crate::mcp::now_millis();
    s.mcp_ui.activity = vec![
        app_core::dto::McpActivity {
            id: 3,
            at: now.saturating_sub(4_000),
            tool: "run_read_only_query".into(),
            connection_name: Some("local".into()),
            sql: Some("SELECT id, customer, status, total FROM public.orders ORDER BY created_at DESC LIMIT 25".into()),
            ok: true,
            message: None,
        },
        app_core::dto::McpActivity {
            id: 2,
            at: now.saturating_sub(45_000),
            tool: "list_tables".into(),
            connection_name: Some("local".into()),
            sql: None,
            ok: true,
            message: None,
        },
        app_core::dto::McpActivity {
            id: 1,
            at: now.saturating_sub(120_000),
            tool: "run_read_only_query".into(),
            connection_name: Some("staging".into()),
            sql: Some("DELETE FROM public.orders".into()),
            ok: false,
            message: Some("read-only statement required".into()),
        },
    ];
    s.settings.section = section;
    s.settings.limits = db_core::QueryLimits::default();
    s.settings
        .max_rows
        .replace_text(crate::limits::DEFAULT_LIMITS.max_rows.to_string());
    s.settings
        .max_cell_chars
        .replace_text(crate::limits::DEFAULT_LIMITS.max_cell_chars.to_string());
    s.settings.timeout_ms.replace_text("30000");
    s.settings.timeout_session = s.conn.active_session;
    s.settings.tools_status = Some(demo_tools_status());
    s.settings.tools_loading = false;
    s.dialogs.open(crate::state::DialogId::Settings);
}

pub fn seed_demo_settings_appearance_dark(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::Appearance, true);
}
pub fn seed_demo_settings_appearance_light(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::Appearance, false);
}
pub fn seed_demo_settings_query_dark(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::QueryLimits, true);
}
pub fn seed_demo_settings_query_light(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::QueryLimits, false);
}
pub fn seed_demo_settings_grid_dark(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::Grid, true);
}
pub fn seed_demo_settings_grid_light(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::Grid, false);
}
pub fn seed_demo_settings_mcp_dark(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::Mcp, true);
}
pub fn seed_demo_settings_mcp_light(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::Mcp, false);
}
pub fn seed_demo_settings_backup_tools_dark(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::BackupTools, true);
}
pub fn seed_demo_settings_backup_tools_light(s: &mut AppState) {
    seed_demo_settings(s, crate::settings::SettingsSection::BackupTools, false);
}

#[cfg(debug_assertions)]
fn seed_demo_settings_debug(s: &mut AppState, dark: bool) {
    seed_demo_settings(s, crate::settings::SettingsSection::Debug, dark);
    if let Some(profile) = s
        .conn
        .profiles
        .iter_mut()
        .find(|profile| profile.id == demo_profile_id())
    {
        profile.read_only = false;
    }
    s.settings.debug_profile_id = Some(demo_profile_id());
}
#[cfg(debug_assertions)]
pub fn seed_demo_settings_debug_dark(s: &mut AppState) {
    seed_demo_settings_debug(s, true);
}
#[cfg(debug_assertions)]
pub fn seed_demo_settings_debug_light(s: &mut AppState) {
    seed_demo_settings_debug(s, false);
}

fn seed_demo_backup_progress(s: &mut AppState, dark: bool) {
    seed_demo(s);
    s.prefs.theme = if dark {
        crate::theme::ThemeMode::Dark
    } else {
        crate::theme::ThemeMode::Light
    };
    s.backup.tools_status = Some(demo_tools_status());
    s.backup.tools_loading = false;
    let picked = app_core::dto::PickedFile {
        token: Uuid::from_u128(0x9999),
        file_name: "nullpunkt_20261220_1545.dump".into(),
        format: app_core::dto::BackupFormat::Custom,
        size_bytes: None,
        compressed: false,
    };
    s.backup.phase = crate::backup::JobPhase::Running {
        kind: crate::backup::JobKind::Backup,
        picked,
    };
    s.backup.job_id = Some(Uuid::from_u128(0x4242));
    s.backup.tab = crate::backup::BackupDialogTab::Backup;
    s.backup.log_open = true;
    s.backup.logs = vec![
        "pg_dump: last built-in OID is 16383".into(),
        "pg_dump: reading extensions".into(),
        "pg_dump: reading schemas".into(),
        "pg_dump: reading user-defined tables".into(),
        "pg_dump: reading user-defined functions".into(),
        "pg_dump: reading user-defined types".into(),
        "pg_dump: reading procedural languages".into(),
        "pg_dump: reading large objects".into(),
        "pg_dump: reading extensions".into(),
        "pg_dump: finding the columns and types of table \"public.users\"".into(),
        "pg_dump: finding the columns and types of table \"public.orders\"".into(),
        "pg_dump: finding the columns and types of table \"public.order_items\"".into(),
        "pg_dump: finding the columns and types of table \"public.product_catalog\"".into(),
        "pg_dump: finding default expressions of table \"public.orders\"".into(),
        "pg_dump: dumping contents of table \"public.users\"".into(),
        "pg_dump: dumping contents of table \"public.orders\"".into(),
        "pg_dump: dumping contents of table \"public.order_items\"".into(),
        "pg_dump: dumping contents of table \"public.product_catalog\"".into(),
        "pg_dump: dumping contents of table \"public.audit_log\"".into(),
        "pg_dump: saving database definition".into(),
    ];
    s.dialogs.open(crate::state::DialogId::Backup);
}

pub fn seed_demo_backup_progress_dark(s: &mut AppState) {
    seed_demo_backup_progress(s, true);
}
pub fn seed_demo_backup_progress_light(s: &mut AppState) {
    seed_demo_backup_progress(s, false);
}

/// Demo state with a large synthetic Data page (`rows` × `cols`) for the grid
/// scrolling benchmark and 100k-row virtualization tests.
pub fn bench_data_state(rows: usize, cols: usize) -> AppState {
    let mut s = fixture();
    seed_demo(&mut s);
    let Some(session) = s.conn.active_session else {
        return s;
    };
    let table = demo_table();
    let tab_id = s
        .tabs
        .open_table_tab(session, TabKind::Data, table.clone(), Some(rows as i64));
    let result_columns: Vec<db_core::ResultColumn> = (0..cols)
        .map(|col| db_core::ResultColumn {
            name: format!("col_{col}"),
            type_name: Some(
                match col % 3 {
                    0 => "bigint",
                    1 => "text",
                    _ => "boolean",
                }
                .to_string(),
            ),
        })
        .collect();
    let mut result_rows = Vec::with_capacity(rows);
    for row in 0..rows {
        let mut values = Vec::with_capacity(cols);
        for col in 0..cols {
            let value = match col % 3 {
                0 => Some(((row * 31 + col * 7) % 1_000_000).to_string()),
                1 => Some(format!("v{}", (row * 17 + col) % 100_000)),
                _ => Some(
                    if (row + col).is_multiple_of(2) {
                        "true"
                    } else {
                        "false"
                    }
                    .to_string(),
                ),
            };
            values.push(value);
        }
        result_rows.push(values);
    }
    let page = db_core::RowsPage {
        result: db_core::ResultSet {
            columns: result_columns,
            rows: result_rows,
            truncated_cells: Vec::new(),
            row_count: rows as u64,
            has_more: false,
        },
        offset: 0,
        limit: rows as u32,
        elapsed_ms: 1.0,
    };
    let mut state = crate::data::DataTabState::new(tab_id.clone(), session, table, false, None);
    let prepared = crate::data::PreparedPage::from_rows_page(page);
    let grid_page = crate::data::GridPage::from_prepared(prepared, None);
    state.columns = grid_page.columns.clone();
    state.page = Some(grid_page);
    state.loading = false;
    state.page_size = rows as u32;
    state.columns_applied = true;
    s.data_tabs.insert(tab_id, state);
    s
}

/// Command palette snapshot scene: a search with highlighted matches, over the
/// sidebar with an active table filter.
pub fn seed_demo_palette_search_dark(s: &mut AppState) {
    seed_demo_phase6b_sidebar(s, true);
    s.toggle_palette();
    s.palette.query.replace_text("order view");
}

pub fn seed_demo_palette_search_light(s: &mut AppState) {
    seed_demo_palette_search_dark(s);
    s.prefs.theme = crate::theme::ThemeMode::Light;
}
