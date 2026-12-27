//! AppState-level tests for workspace snapshot building and the
//! “Reopen last session on startup” settings switch.

#![forbid(unsafe_code)]

use db_core::TableRef;
use nullpunkt_app::state::AppState;
use nullpunkt_app::tabs::TabKind;
use nullpunkt_app::test_support;
use nullpunkt_app::workspace::TabKindSnapshot;
use rune::{Env, Runtime};

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

fn runtime(state: AppState) -> Runtime<AppState> {
    nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0))
}

fn table(schema: &str, name: &str) -> TableRef {
    TableRef {
        schema: schema.into(),
        name: name.into(),
    }
}

#[test]
fn workspace_snapshot_captures_open_sessions_tabs_and_sql_text() {
    let mut state = test_support::demo_two_sessions_state();
    let local = test_support::demo_session_id();
    let staging = test_support::demo_staging_session_id();

    state
        .tabs
        .open_table_tab(local, TabKind::Data, table("public", "orders"), Some(100));
    let sql_id = test_support::open_demo_sql_tab(&mut state, "SELECT 1;");
    if let Some(sql) = state.sql_tabs.get_mut(&sql_id) {
        // The live editor text is preferred over a stale tab.sql mirror.
        sql.edit.replace_text("SELECT 42;");
    }
    state.tabs.open_table_tab(
        staging,
        TabKind::Structure,
        table("public", "invoices"),
        None,
    );

    let snapshot = state.workspace_snapshot();
    assert_eq!(
        snapshot.active_profile_id,
        Some(test_support::demo_profile_id())
    );
    assert_eq!(snapshot.sessions.len(), 2);

    let local_snapshot = &snapshot.sessions[0];
    assert_eq!(local_snapshot.profile_id, test_support::demo_profile_id());
    assert_eq!(local_snapshot.tabs.len(), 2);
    assert_eq!(local_snapshot.tabs[0].kind, TabKindSnapshot::Data);
    assert_eq!(local_snapshot.tabs[0].schema.as_deref(), Some("public"));
    assert_eq!(local_snapshot.tabs[0].table.as_deref(), Some("orders"));
    assert_eq!(local_snapshot.tabs[0].title, "public.orders");
    assert_eq!(local_snapshot.tabs[1].kind, TabKindSnapshot::Sql);
    assert_eq!(local_snapshot.tabs[1].title, "Query 1");
    assert_eq!(local_snapshot.tabs[1].sql.as_deref(), Some("SELECT 42;"));
    assert_eq!(local_snapshot.active_index, Some(1));

    let staging_snapshot = &snapshot.sessions[1];
    assert_eq!(
        staging_snapshot.profile_id,
        test_support::demo_staging_profile_id()
    );
    assert_eq!(staging_snapshot.tabs.len(), 1);
    assert_eq!(staging_snapshot.tabs[0].kind, TabKindSnapshot::Structure);
    assert_eq!(staging_snapshot.tabs[0].table.as_deref(), Some("invoices"));
    assert_eq!(staging_snapshot.active_index, Some(0));
}

#[test]
fn appearance_restore_session_switch_defaults_on_and_persists() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    assert!(rt.state.prefs.restore_session);

    rt.click("statusbar-settings");
    rt.frame(DT);
    assert!(rt.find("settings-appearance-startup-card").is_some());
    assert!(rt.find("settings-restore-session").is_some());
    assert!(
        rt.elements()
            .iter()
            .any(|element| { element.text.as_deref() == Some("Reopen last session on startup") })
    );

    // The startup card starts below the fold of the pane.
    rt.wheel(640.0, 450.0, -1000.0);
    for _ in 0..30 {
        rt.frame(DT);
    }
    rt.click("settings-restore-session");
    rt.frame(DT);
    assert!(!rt.state.prefs.restore_session);
    let ui = std::fs::read_to_string(rt.state.config_dir.join("ui.json")).unwrap();
    assert!(ui.contains("\"restoreSession\": false"), "ui.json: {ui}");

    rt.click("settings-restore-session");
    rt.frame(DT);
    assert!(rt.state.prefs.restore_session);
    let ui = std::fs::read_to_string(rt.state.config_dir.join("ui.json")).unwrap();
    assert!(ui.contains("\"restoreSession\": true"), "ui.json: {ui}");
}
