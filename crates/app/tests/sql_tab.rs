//! Headless tests for the SQL tab, danger guardrail and MCP proposal panel.

#![forbid(unsafe_code)]

use std::time::Duration;

use app_core::dto::{McpProposal, McpStatus, McpUiEvent};
use nullpunkt_app::sql_tab::{ResultKeys, SqlKeysFetch};
use nullpunkt_app::state::{AppState, DialogId};
use nullpunkt_app::tabs::TabKind;
use nullpunkt_app::test_support;
use rune::{Env, Key, KeyEvent, Mods, Runtime};
use uuid::Uuid;

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

fn runtime(state: AppState) -> Runtime<AppState> {
    nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0))
}

fn active_tab_id(rt: &Runtime<AppState>) -> String {
    rt.state.active_tab_id().expect("active tab id").to_string()
}

fn focus_editor(rt: &mut Runtime<AppState>) {
    let tab_id = active_tab_id(rt);
    let key = rt
        .state
        .sql_tab(&tab_id)
        .map(|state| state.editor_key())
        .expect("sql tab state");
    rt.click(&key);
    rt.frame(DT);
}

fn mod_enter(rt: &mut Runtime<AppState>) {
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    rt.frame(DT);
}

fn wait_for(rt: &mut Runtime<AppState>, mut done: impl FnMut(&AppState) -> bool, what: &str) {
    for _ in 0..500 {
        if done(&rt.state) {
            for _ in 0..3 {
                rt.frame(DT);
            }
            return;
        }
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("timed out waiting for {what}");
}

fn demo_mcp_status() -> McpStatus {
    McpStatus {
        enabled: true,
        listening: true,
        clients_connected: 1,
        exposed_profile_ids: vec![test_support::demo_profile_id()],
        command: "nullpunkt".into(),
        args: vec!["--mcp".into()],
        config_snippet: "{}".into(),
        client_setups: app_core::mcp::client_setups("nullpunkt", &["--mcp".into()]),
        error: None,
    }
}

#[test]
fn sql_tab_renders_toolbar_editor_and_results() {
    let sql = "SELECT id, customer, total\nFROM public.orders\nWHERE status = 'paid';";
    let mut rt = runtime(test_support::demo_sql_state(sql));
    for _ in 0..4 {
        rt.frame(DT);
    }
    let tab_id = active_tab_id(&rt);
    for key in [
        "sql-tab",
        "sql-toolbar",
        "sql-run",
        "sql-run-hint",
        "sql-cancel",
        "sql-elapsed",
        "sql-max-rows",
        "sql-export-button",
        "sql-split",
        "sql-editor-pane",
        "sql-results-pane",
        "sql-result-grid-row",
        "sql-result-strip",
        "sql-result-elapsed",
        "sql-result-rows",
        "statusbar-query",
        "statusbar-rows",
    ] {
        assert!(rt.find(key).is_some(), "missing {key}");
    }
    assert!(
        rt.find(&format!("sql-editor-{tab_id}")).is_some(),
        "SQL code editor mounted"
    );
    // SQL results reuse the phase-4 grid renderer (headers + virtual cells).
    let elements = rt.elements();
    let headers = elements
        .iter()
        .filter(|e| e.role == "columnheader" && !e.exiting)
        .count();
    assert_eq!(headers, 7, "gutter + 6 result columns");
    let cells = elements
        .iter()
        .filter(|e| e.role == "gridcell" && !e.exiting)
        .count();
    assert!(cells >= 4 * 8, "virtualized result rows mounted: {cells}");
    // The editor renders line numbers for the highlighted query.
    let gutter = elements
        .iter()
        .find(|e| e.key.as_deref() == Some("gutter-numbers"))
        .and_then(|e| e.text.clone())
        .unwrap_or_default();
    assert!(gutter.starts_with("1\n2"), "line numbers: {gutter:?}");
    drop(elements);

    // Status bar carries backend elapsed + row count for the active tab.
    let query_text = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("statusbar-query"))
        .and_then(|e| e.text)
        .unwrap_or_default();
    assert!(
        query_text.starts_with("query ") && query_text != "query —",
        "{query_text:?}"
    );
    let rows_text = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("statusbar-rows"))
        .and_then(|e| e.text)
        .unwrap_or_default();
    assert!(rows_text.starts_with("rows 2"), "rows text: {rows_text:?}");
}

#[test]
fn mod_enter_runs_the_demo_query_and_populates_results() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, "SELECT 1;");
    let mut rt = runtime(state);
    rt.frame(DT);
    focus_editor(&mut rt);
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| {
            s.sql_tab(&tab_id)
                .is_some_and(|st| !st.running && st.outcome.is_some())
        },
        "demo query result",
    );
    let sql = rt.state.sql_tab(&tab_id).expect("sql state");
    let outcome = sql.outcome.as_ref().expect("outcome");
    assert_eq!(outcome.results.len(), 1);
    let grid = sql.result_grid(0).expect("rows result");
    assert!(grid.page.as_ref().is_some_and(|page| page.page_rows() > 0));
    assert!(rt.find("sql-result-grid-row").is_some());
    let tab = rt.state.active_tab().expect("active tab");
    assert_eq!(tab.kind, TabKind::Sql);
    let stats = tab.stats.expect("status bar stats");
    assert!(stats.elapsed_ms.is_some());
    assert!(stats.rows.unwrap_or(0) > 0);
    // Per-tab SQL text is stored on the tab for the MCP mirror.
    assert_eq!(tab.sql.as_deref(), Some("SELECT 1;"));

    // Whole-editor run of a multi-statement script returns one result per
    // statement and shows the result tabs.
    rt.update(|s, tx| {
        let session_id = {
            let st = s.sql_tab_mut(&tab_id).expect("sql state");
            st.edit.replace_text("SELECT 1;\nSELECT 2;");
            st.session_id
        };
        let text = s.sql_tab(&tab_id).expect("sql state").edit.text.clone();
        s.tabs.set_sql(session_id, &tab_id, &text);
        let _ = tx;
    });
    rt.frame(DT);
    focus_editor(&mut rt);
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| {
            s.sql_tab(&tab_id).is_some_and(|st| {
                !st.running && st.outcome.as_ref().is_some_and(|o| o.results.len() == 2)
            })
        },
        "multi statement result",
    );
    assert!(rt.find("sql-result-tab-0").is_some());
    assert!(rt.find("sql-result-tab-1").is_some());
}

#[test]
fn selection_only_runs_the_selected_statement() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let sql = "SELECT 1;\nSELECT 2;";
    let tab_id = test_support::open_demo_sql_tab(&mut state, sql);
    let mut rt = runtime(state);
    rt.frame(DT);
    focus_editor(&mut rt);
    // Select the second statement only, after the click has placed the caret.
    let start = sql.find("SELECT 2").unwrap();
    rt.update(|s, _| {
        if let Some(st) = s.sql_tabs.get_mut(&tab_id) {
            st.edit.set_selection(start, sql.len());
        }
    });
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| {
            s.sql_tab(&tab_id)
                .is_some_and(|st| !st.running && st.outcome.is_some())
        },
        "selection result",
    );
    let sql_state = rt.state.sql_tab(&tab_id).expect("sql state");
    assert_eq!(
        sql_state.outcome.as_ref().map(|o| o.results.len()),
        Some(1),
        "only the selected statement ran"
    );
}

#[test]
fn danger_dialog_appears_and_escape_closes_it() {
    let sql = "DROP TABLE public.legacy_events;";
    let mut rt = runtime(test_support::demo_sql_rw_state(sql));
    rt.frame(DT);
    focus_editor(&mut rt);
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| s.dialogs.contains(DialogId::SqlDanger) && s.sql_pending_danger().is_some(),
        "danger dialog",
    );
    assert!(rt.find("sql-danger-body").is_some(), "danger dialog body");
    assert!(rt.find("sql-danger-confirm").is_some(), "confirm button");
    assert!(rt.find("sql-danger-cancel").is_some(), "cancel button");
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(
        texts.iter().any(|t| t.contains("DROP")),
        "danger kind label shown"
    );
    assert!(
        texts.iter().any(|t| t.contains("Dangerous statement")),
        "dialog title shown"
    );

    // Escape closes the dialog and cancels the run.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::SqlDanger));
    let tab_id = active_tab_id(&rt);
    let state = rt.state.sql_tab(&tab_id).expect("sql state");
    assert!(state.pending_danger.is_none());
    assert_eq!(
        state.neutral_message.as_deref(),
        Some("Cancelled — nothing was executed.")
    );
    assert!(rt.find("sql-neutral").is_some());

    // Confirming re-runs with confirmed_dangerous and executes the statement.
    focus_editor(&mut rt);
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| s.dialogs.contains(DialogId::SqlDanger) && s.sql_pending_danger().is_some(),
        "danger dialog again",
    );
    rt.click("sql-danger-confirm");
    wait_for(
        &mut rt,
        |s| {
            s.sql_tab(&tab_id)
                .is_some_and(|st| !st.running && st.outcome.is_some())
        },
        "confirmed execution",
    );
    assert!(!rt.state.dialogs.contains(DialogId::SqlDanger));
    let state = rt.state.sql_tab(&tab_id).expect("sql state");
    assert!(state.run_error.is_none());
    assert_eq!(state.outcome.as_ref().map(|o| o.results.len()), Some(1));
}

#[test]
fn read_only_write_rejection_is_shown() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    // Demo session starts read-only.
    let tab_id = test_support::open_demo_sql_tab(&mut state, "DELETE FROM public.orders;");
    let mut rt = runtime(state);
    rt.frame(DT);
    focus_editor(&mut rt);
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| {
            s.sql_tab(&tab_id)
                .is_some_and(|st| !st.running && st.run_error.is_some())
        },
        "read-only error",
    );
    let state = rt.state.sql_tab(&tab_id).expect("sql state");
    let error = state.run_error.as_ref().expect("run error");
    assert_eq!(error.kind, "readOnlyViolation");
    assert!(error.message.starts_with("This connection is read-only."));
    assert!(error.hint.is_some());
    assert!(rt.find("sql-error-details").is_some());
}

#[test]
fn mcp_proposal_arrives_via_event_and_insert_puts_it_in_the_editor() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, "SELECT 1;");
    let mut rt = runtime(state);
    rt.frame(DT);
    // Point the editor caret at the end of the existing text.
    rt.update(|s, _| {
        if let Some(st) = s.sql_tabs.get_mut(&tab_id) {
            let end = st.edit.text.len();
            st.edit.set_caret(end);
        }
    });
    rt.frame(DT);

    let proposal_id = Uuid::from_u128(0x7777_7777_7777_4777_8777_7777_7777_7777);
    let proposal = McpProposal {
        id: proposal_id,
        tab_id: Some(tab_id.clone()),
        session_id: test_support::demo_session_id(),
        open_new_tab: false,
        title: Some("Users query".into()),
        explanation: Some("Lists the newest users.".into()),
        sql: "SELECT id FROM public.users;".into(),
        classification: "read".into(),
        dangers: Vec::new(),
        created_at: nullpunkt_app::mcp::now_millis(),
    };
    // Emit status + proposal through the real McpState sink (fake backend
    // events forwarded by the McpUiSink).
    rt.state.mcp.emit(McpUiEvent::Status {
        status: demo_mcp_status(),
    });
    rt.state.mcp.emit(McpUiEvent::Proposal { proposal });
    for _ in 0..4 {
        rt.frame(DT);
    }
    assert!(rt.find("mcp-panel").is_some(), "MCP panel appears");
    assert_eq!(rt.state.mcp_ui.proposals(&tab_id).len(), 1);
    let insert_key = format!("mcp-insert-{proposal_id}");
    assert!(rt.find(&insert_key).is_some(), "insert button shown");

    rt.click(&insert_key);
    rt.frame(DT);
    let sql_state = rt.state.sql_tab(&tab_id).expect("sql state");
    assert!(
        sql_state.edit.text.contains("SELECT id FROM public.users;"),
        "proposal SQL inserted: {:?}",
        sql_state.edit.text
    );
    assert!(
        sql_state.edit.text.starts_with("SELECT 1;"),
        "existing editor content kept"
    );
    let tab = rt.state.active_tab().expect("active tab");
    assert!(
        tab.sql
            .as_deref()
            .unwrap_or("")
            .contains("SELECT id FROM public.users;")
    );
    // Proposals are not executed automatically.
    assert!(sql_state.outcome.is_none());
    assert!(!sql_state.running);

    // Dismiss removes the proposal.
    let dismiss_key = format!("mcp-dismiss-{proposal_id}");
    assert!(rt.find(&dismiss_key).is_some());
    rt.click(&dismiss_key);
    rt.frame(DT);
    assert!(rt.state.mcp_ui.proposals(&tab_id).is_empty());
}

#[test]
fn escape_cancels_a_running_query() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, "WAIT");
    let mut rt = runtime(state);
    rt.frame(DT);
    // Run from the toolbar button (focus is on the button, not the editor):
    // Escape still cancels through the app-level key path.
    rt.click("sql-run");
    rt.frame(DT);
    assert!(rt.state.sql_tab(&tab_id).is_some_and(|st| st.running));
    assert!(rt.find("sql-running").is_some(), "running state visible");
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    wait_for(
        &mut rt,
        |s| s.sql_tab(&tab_id).is_some_and(|st| !st.running),
        "cancelled query",
    );
    let state = rt.state.sql_tab(&tab_id).expect("sql state");
    assert_eq!(state.neutral_message.as_deref(), Some("Query cancelled"));
    assert!(state.outcome.is_none());
    assert!(rt.find("sql-neutral").is_some());
}

#[test]
fn typing_opens_completion_and_enter_accepts_candidate() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, "");
    let mut rt = runtime(state);
    rt.frame(DT);
    focus_editor(&mut rt);
    for ch in "sel".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(DT);
    }
    let sql = rt.state.sql_tab(&tab_id).expect("sql state");
    assert!(sql.completion.open, "completion popup opens while typing");
    assert!(
        sql.completion.items.iter().any(|item| item == "SELECT"),
        "keyword candidates: {:?}",
        sql.completion.items
    );
    assert!(
        rt.elements().iter().any(|e| {
            e.key
                .as_deref()
                .is_some_and(|key| key.starts_with("sql-completion"))
        }),
        "completion popup mounted"
    );
    // The list sits directly below the caret line, not below the whole editor.
    for _ in 0..30 {
        rt.frame(DT);
    }
    let popup_id = format!("sql-completion-{tab_id}-content");
    let caret = rt
        .elements()
        .iter()
        .find_map(|e| e.caret)
        .expect("editor caret");
    let popup = rt
        .elements()
        .iter()
        .find(|e| e.key.as_deref() == Some(popup_id.as_str()))
        .expect("completion popup")
        .target;
    let gap = popup[1] - (caret[1] + caret[3]);
    assert!(
        (0.0..=8.0).contains(&gap) && (popup[0] - caret[0]).abs() <= 8.0,
        "popup {popup:?} directly below caret {caret:?}"
    );
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(DT);
    let sql = rt.state.sql_tab(&tab_id).expect("sql state");
    assert_eq!(sql.edit.text, "SELECT");
    assert!(!sql.completion.open);

    // Ctrl+Space opens the explicit completion list (including tables).
    rt.key(KeyEvent::from(Key::Text(" ".into())));
    rt.frame(DT);
    rt.key(KeyEvent {
        key: Key::Text(" ".into()),
        mods: Mods {
            ctrl: true,
            ..Mods::default()
        },
    });
    rt.frame(DT);
    let sql = rt.state.sql_tab(&tab_id).expect("sql state");
    assert!(sql.completion.open, "Ctrl+Space opens completions");
    assert!(sql.completion.items.iter().any(|item| item == "orders"));
}

#[test]
fn error_with_position_moves_the_caret_and_shows_error_details() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let sql = "SELECT __error__;";
    let tab_id = test_support::open_demo_sql_tab(&mut state, sql);
    let mut rt = runtime(state);
    rt.frame(DT);
    focus_editor(&mut rt);
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| {
            s.sql_tab(&tab_id)
                .is_some_and(|st| !st.running && st.run_error.is_some())
        },
        "database error",
    );
    let state = rt.state.sql_tab(&tab_id).expect("sql state");
    let error = state.run_error.as_ref().expect("error");
    assert_eq!(error.kind, "database");
    let position = state.error_position.expect("line/col position");
    assert_eq!((position.line, position.col), (1, 8));
    assert_eq!(state.error_offset, Some(7));
    assert_eq!(state.edit.focus, 7, "caret moved to failing position");
    assert!(rt.find("sql-error-details").is_some());
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|text| text == "at line 1, col 8"));
}

#[test]
fn command_statement_shows_affected_rows() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    // Make the demo session read-write so the UPDATE runs.
    if let Some(session) = state.conn.sessions.first_mut() {
        session.access_mode = db_core::AccessMode::ReadWrite;
        session.server_info.access_mode = db_core::AccessMode::ReadWrite;
    }
    let sql = "UPDATE public.orders SET status = 'paid' WHERE id = 1;";
    let tab_id = test_support::open_demo_sql_tab(&mut state, sql);
    let mut rt = runtime(state);
    rt.frame(DT);
    focus_editor(&mut rt);
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| {
            s.sql_tab(&tab_id)
                .is_some_and(|st| !st.running && st.outcome.is_some())
        },
        "update outcome",
    );
    let state = rt.state.sql_tab(&tab_id).expect("sql state");
    let outcome = state.outcome.as_ref().expect("outcome");
    match &outcome.results[0] {
        nullpunkt_app::sql_tab::SqlResultState::Command {
            tag, rows_affected, ..
        } => {
            assert_eq!(tag, "UPDATE 3");
            assert_eq!(*rows_affected, Some(3));
        }
        _ => panic!("expected command result"),
    }
    assert!(rt.find("sql-command-result").is_some());
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(texts.iter().any(|text| text == "UPDATE 3"));
    assert!(texts.iter().any(|text| text == "3 rows affected"));
    assert!(texts.iter().any(|text| text == "rows affected 3"));
    let rows_text = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("statusbar-rows"))
        .and_then(|e| e.text)
        .unwrap_or_default();
    assert_eq!(rows_text, "rows 3");
}

#[test]
fn split_separator_keys_resize_and_persist() {
    let mut rt = runtime(test_support::demo_sql_state("SELECT 1;"));
    rt.frame(DT);
    rt.frame(DT);
    let tab_id = active_tab_id(&rt);
    let before = rt.state.sql_tab(&tab_id).unwrap().split_fraction;
    rt.update(|_, tx| tx.focus("sql-split", true));
    rt.frame(DT);
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(DT);
    let after = rt.state.sql_tab(&tab_id).unwrap().split_fraction;
    assert!(
        after > before,
        "Down grows the editor fraction: {before} -> {after}"
    );
    assert_eq!(rt.state.prefs.sql_split, after, "split persisted in prefs");
    rt.key(KeyEvent::from(Key::Home));
    rt.frame(DT);
    assert_eq!(
        rt.state.sql_tab(&tab_id).unwrap().split_fraction,
        nullpunkt_app::prefs::SQL_SPLIT_MIN
    );
    rt.key(KeyEvent::from(Key::End));
    rt.frame(DT);
    assert_eq!(
        rt.state.sql_tab(&tab_id).unwrap().split_fraction,
        nullpunkt_app::prefs::SQL_SPLIT_MAX
    );
}

#[test]
fn mcp_activity_is_shown_in_settings() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let mut rt = runtime(state);
    rt.frame(DT);
    rt.state.mcp.emit(McpUiEvent::Status {
        status: demo_mcp_status(),
    });
    rt.state.mcp.emit(McpUiEvent::Activity {
        entry: app_core::dto::McpActivity {
            id: 42,
            at: nullpunkt_app::mcp::now_millis(),
            tool: "list_tables".into(),
            connection_name: Some("local".into()),
            sql: Some("SELECT *\nFROM public.orders".into()),
            ok: true,
            message: None,
        },
    });
    for _ in 0..3 {
        rt.frame(DT);
    }
    rt.click("statusbar-settings");
    rt.frame(DT);
    rt.click("settings-nav-mcp");
    rt.frame(DT);
    assert!(rt.find("settings-mcp-activity").is_some());
    let elements = rt.elements();
    let texts: Vec<String> = elements.iter().filter_map(|e| e.text.clone()).collect();
    assert!(texts.iter().any(|text| text == "list_tables"));
    assert!(
        texts
            .iter()
            .any(|text| text.contains("SELECT * FROM public.orders"))
    );
}

#[test]
fn max_rows_select_opens_listbox_and_applies_choice() {
    let mut rt = runtime(test_support::demo_sql_state("SELECT 1;"));
    for _ in 0..3 {
        rt.frame(DT);
    }
    let tab_id = active_tab_id(&rt);
    assert_eq!(rt.state.sql_tab(&tab_id).unwrap().max_rows, None);

    rt.click("sql-max-rows-select-trigger");
    rt.frame(DT);
    assert!(
        rt.find("sql-max-rows-select-content").is_some(),
        "max-rows listbox content mounted"
    );
    let option = "sql-max-rows-select-option-100";
    assert!(rt.find(option).is_some(), "Max 100 option mounted");

    rt.click(option);
    rt.frame(DT);
    assert_eq!(rt.state.sql_tab(&tab_id).unwrap().max_rows, Some(100));
}

fn run_sql(state: AppState, tab_id: &str) -> Runtime<AppState> {
    let mut rt = runtime(state);
    rt.frame(DT);
    focus_editor(&mut rt);
    mod_enter(&mut rt);
    wait_for(
        &mut rt,
        |s| {
            s.sql_tab(tab_id)
                .is_some_and(|st| !st.running && st.outcome.is_some())
        },
        "query result",
    );
    rt
}

fn wait_for_keys(rt: &mut Runtime<AppState>, tab_id: &str) {
    wait_for(
        rt,
        |s| {
            s.sql_tab(tab_id)
                .and_then(|st| st.result_grid(0))
                .is_some_and(|grid| grid.version > 0)
        },
        "result keys",
    );
}

#[test]
fn result_headers_show_keys_and_fk_link_opens_the_referenced_table() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, "SELECT id, customer_id FROM orders;");
    let mut rt = run_sql(state, &tab_id);
    wait_for_keys(&mut rt, &tab_id);

    let grid = rt
        .state
        .sql_tab(&tab_id)
        .and_then(|st| st.result_grid(0))
        .expect("rows result");
    assert!(grid.columns[0].is_primary_key, "PK icon on id");
    assert_eq!(grid.columns[6].name, "customer_id");
    assert!(grid.columns[6].foreign_key.is_some());
    assert!(!grid.columns[1].is_primary_key && grid.columns[1].foreign_key.is_none());
    assert_eq!(grid.unique_key, vec![0]);
    assert!(rt.find("fk-key-c6").is_some(), "missing FK key icon");
    assert!(rt.find("fk-link-c6").is_some(), "missing FK link");
    assert!(rt.find("fk-link-c1").is_none());

    rt.click("fk-link-c6");
    rt.frame(DT);
    let tab = rt.state.active_tab().expect("active tab");
    assert_eq!(tab.kind, TabKind::Data);
    let table = tab.table.as_ref().expect("table");
    assert_eq!(
        (table.schema.as_str(), table.name.as_str()),
        ("public", "customers")
    );
}

fn right_click(rt: &mut Runtime<AppState>, (x, y): (f32, f32)) {
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    for _ in 0..30 {
        rt.frame(DT);
    }
}

#[test]
fn result_cell_menu_queries_the_referenced_row() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, "SELECT id, customer_id FROM orders;");
    let mut rt = run_sql(state, &tab_id);
    wait_for_keys(&mut rt, &tab_id);

    let (row, col) = (1, 6);
    let (columns, expected_value) = {
        let grid = rt
            .state
            .sql_tab(&tab_id)
            .and_then(|st| st.result_grid(0))
            .expect("rows result");
        assert_eq!(grid.columns[col].name, "customer_id");
        assert!(grid.columns[col].foreign_key.is_some());
        (
            grid.columns.len(),
            grid.page
                .as_ref()
                .expect("page")
                .raw(row, col)
                .expect("cell")
                .to_string(),
        )
    };
    let expected_sql =
        format!("SELECT * FROM \"public\".\"customers\" WHERE \"id\" = '{expected_value}';");
    let rect = rt
        .elements()
        .into_iter()
        .filter(|e| e.role == "gridcell" && !e.exiting)
        .nth(row * columns + col)
        .expect("result grid cell")
        .rect;
    let point = (rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0);

    right_click(&mut rt, point);
    {
        let grid = rt
            .state
            .sql_tab(&tab_id)
            .and_then(|st| st.result_grid(0))
            .expect("rows result");
        assert_eq!(
            grid.selection,
            Some(nullpunkt_app::grid::GridCoordinate::new(row, col))
        );
    }
    assert!(rt.find("grid-cell-copy").is_some(), "menu is open");
    assert!(
        rt.find("grid-cell-open-referenced").is_some(),
        "FK result cell offers the referenced-row item"
    );

    rt.click("grid-cell-open-referenced");
    rt.frame(DT);
    assert!(rt.state.cell_menu.is_none(), "menu closes after the action");
    let new_tab = active_tab_id(&rt);
    assert_ne!(new_tab, tab_id);
    let session = test_support::demo_session_id();
    assert_eq!(rt.state.conn.active_session, Some(session));
    let tab = rt
        .state
        .tabs
        .tabs(session)
        .iter()
        .find(|tab| tab.id == new_tab)
        .expect("new tab in the same session");
    assert_eq!(tab.kind, TabKind::Sql);
    assert_eq!(tab.sql.as_deref(), Some(expected_sql.as_str()));
    assert!(
        rt.state.sql_tab(&tab_id).is_some(),
        "source result tab stays open"
    );
    let (editor_key, text, started) = {
        let sql_state = rt.state.sql_tab(&new_tab).expect("new sql tab state");
        (
            sql_state.editor_key(),
            sql_state.edit.text.clone(),
            sql_state.running || sql_state.outcome.is_some(),
        )
    };
    assert_eq!(text, expected_sql);
    assert!(started, "the query was started");
    // The editor gets focus once the new tab's view mounts.
    for _ in 0..3 {
        rt.frame(DT);
    }
    assert!(
        rt.elements()
            .into_iter()
            .any(|e| e.focused && e.path.contains(&editor_key)),
        "editor {editor_key} focused"
    );
}

#[test]
fn keys_of_another_run_are_ignored() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, "SELECT * FROM orders;");
    let mut rt = run_sql(state, &tab_id);
    wait_for_keys(&mut rt, &tab_id);

    let st = rt.state.sql_tab(&tab_id).expect("sql state");
    let token = st.outcome.as_ref().expect("outcome").token;
    nullpunkt_app::bridge::run_latest_sync(&st.keys_task, token, |token| SqlKeysFetch {
        token: token.wrapping_add(1),
        keys: vec![(
            0,
            ResultKeys {
                columns: vec![None; 6],
                sources: vec![None; 6],
                unique_key: vec![3],
            },
        )],
    });
    for _ in 0..50 {
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    let grid = rt
        .state
        .sql_tab(&tab_id)
        .and_then(|st| st.result_grid(0))
        .expect("rows result");
    assert_eq!((grid.version, grid.unique_key.clone()), (1, vec![0]));
}

#[test]
fn script_with_a_non_read_statement_gets_no_keys() {
    let mut state = test_support::demo_sql_rw_state(
        "SELECT * FROM orders;\nUPDATE orders SET status = 'paid' WHERE id = 1;",
    );
    let tab_id = state.active_tab_id().expect("active tab").to_string();
    state.sql_tab_mut(&tab_id).expect("sql state").outcome = None;
    let mut rt = run_sql(state, &tab_id);
    for _ in 0..50 {
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    let grid = rt
        .state
        .sql_tab(&tab_id)
        .and_then(|st| st.result_grid(0))
        .expect("rows result");
    assert_eq!(grid.version, 0);
    assert!(!grid.columns[0].is_primary_key);
}

const ORDERS_QUERY: &str =
    "SELECT *\nFROM \"public\".\"orders\" AS t\nORDER BY t.\"id\" ASC NULLS LAST\nLIMIT 500;";

/// Run `sql` on the demo session and wait until the result headers are complete.
fn sorted_run(sql: &str) -> (Runtime<AppState>, String) {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, sql);
    let mut rt = run_sql(state, &tab_id);
    wait_for_keys(&mut rt, &tab_id);
    (rt, tab_id)
}

fn wait_idle(rt: &mut Runtime<AppState>, tab_id: &str) {
    wait_for(
        rt,
        |s| s.sql_tab(tab_id).is_some_and(|st| !st.running),
        "idle tab",
    );
}

fn click_header(rt: &mut Runtime<AppState>, tab_id: &str, column: &str) {
    rt.click(column);
    rt.frame(DT);
    wait_idle(rt, tab_id);
}

fn editor_text(rt: &Runtime<AppState>, tab_id: &str) -> String {
    rt.state
        .sql_tab(tab_id)
        .expect("sql state")
        .edit
        .text
        .clone()
}

/// The accessible label of a column's sort arrow.
fn arrow(rt: &Runtime<AppState>, column: &str) -> Option<String> {
    let key = format!("sort-{column}");
    rt.elements()
        .iter()
        .find(|e| e.key.as_deref() == Some(key.as_str()) && !e.exiting)
        .and_then(|e| e.label.clone())
}

fn rows_of(rt: &Runtime<AppState>, tab_id: &str, result: usize) -> usize {
    rt.state
        .sql_tab(tab_id)
        .and_then(|st| st.result_grid(result))
        .expect("rows result")
        .row_count()
}

fn sort_error(rt: &Runtime<AppState>, tab_id: &str) -> Option<String> {
    let state = rt.state.sql_tab(tab_id).expect("sql state");
    state.sort_error.as_ref().map(|error| error.message.clone())
}

#[test]
fn header_click_cycles_the_order_by_and_the_arrows() {
    let (mut rt, tab_id) = sorted_run(ORDERS_QUERY);
    assert_eq!(arrow(&rt, "c0").as_deref(), Some("Sorted ascending"));

    click_header(&mut rt, &tab_id, "c0");
    let text = editor_text(&rt, &tab_id);
    assert_eq!(text, ORDERS_QUERY.replace("ASC", "DESC"));
    assert_eq!(arrow(&rt, "c0").as_deref(), Some("Sorted descending"));
    let tab = rt.state.active_tab().expect("active tab");
    assert_eq!(tab.sql.as_deref(), Some(text.as_str()));
    assert!(!rt.state.sql_tab(&tab_id).unwrap().completion.open);

    click_header(&mut rt, &tab_id, "c0");
    let text = editor_text(&rt, &tab_id);
    assert!(!text.contains("ORDER BY"), "{text}");
    assert!(text.ends_with("LIMIT 500;"), "{text}");
    assert_eq!(arrow(&rt, "c0"), None);

    click_header(&mut rt, &tab_id, "c0");
    let text = editor_text(&rt, &tab_id);
    assert!(
        text.contains("ORDER BY") && !text.contains("DESC"),
        "{text}"
    );
    assert_eq!(arrow(&rt, "c0").as_deref(), Some("Sorted ascending"));
    assert_eq!(sort_error(&rt, &tab_id), None);
}

#[test]
fn multi_sort_keeps_the_primary_key_last_and_one_undo_restores_the_text() {
    let (mut rt, tab_id) = sorted_run(ORDERS_QUERY);
    click_header(&mut rt, &tab_id, "c2");
    let first = editor_text(&rt, &tab_id);
    let (status, id) = (first.find("\"status\""), first.find("t.\"id\""));
    assert!(status.is_some() && status < id, "{first}");
    assert_eq!(
        arrow(&rt, "c2").as_deref(),
        Some("Sorted ascending, priority 1")
    );
    assert_eq!(
        arrow(&rt, "c0").as_deref(),
        Some("Sorted ascending, priority 2")
    );

    click_header(&mut rt, &tab_id, "c3");
    let second = editor_text(&rt, &tab_id);
    let positions = ["\"status\"", "\"total\"", "t.\"id\""].map(|name| second.find(name));
    assert!(positions.is_sorted() && positions[0].is_some(), "{second}");
    assert_eq!(
        arrow(&rt, "c0").as_deref(),
        Some("Sorted ascending, priority 3")
    );

    rt.update(|s, _| s.sql_tab_mut(&tab_id).unwrap().edit.undo());
    assert_eq!(editor_text(&rt, &tab_id), first);
}

#[test]
fn sorting_keeps_the_selection_over_the_statement() {
    let sql = "SELECT * FROM orders;\nSELECT 2;";
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let tab_id = test_support::open_demo_sql_tab(&mut state, sql);
    let mut rt = runtime(state);
    rt.frame(DT);
    focus_editor(&mut rt);
    let end = sql.find(';').unwrap();
    rt.update(|s, _| s.sql_tab_mut(&tab_id).unwrap().edit.set_selection(0, end));
    mod_enter(&mut rt);
    wait_for_keys(&mut rt, &tab_id);

    click_header(&mut rt, &tab_id, "c2");
    let state = rt.state.sql_tab(&tab_id).unwrap();
    let selected = state.edit.selected();
    assert!(
        selected.starts_with("SELECT * FROM orders") && selected.contains("ORDER BY"),
        "{selected:?}"
    );
    assert_eq!(state.run_range().0, selected);
}

#[test]
fn sorting_a_script_result_changes_only_that_result() {
    let sql = "SELECT * FROM orders;\nSELECT * FROM orders;\nSELECT * FROM orders;";
    let (mut rt, tab_id) = sorted_run(sql);
    rt.click("sql-result-tab-1");
    rt.frame(DT);
    rt.state.sql_set_max_rows(&tab_id, Some(5));

    click_header(&mut rt, &tab_id, "c2");
    assert_eq!(rows_of(&rt, &tab_id, 0), 24);
    assert_eq!(rows_of(&rt, &tab_id, 1), 5, "rows were replaced");
    assert_eq!(rows_of(&rt, &tab_id, 2), 24);
    assert_eq!(rt.state.sql_tab(&tab_id).unwrap().active_result, 1);
    let text = editor_text(&rt, &tab_id);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "SELECT * FROM orders;");
    assert!(lines[1].contains("ORDER BY"), "{text}");
    assert_eq!(lines[2], "SELECT * FROM orders;");

    // The shifted offset of the later result still points at its statement.
    rt.click("sql-result-tab-2");
    rt.frame(DT);
    click_header(&mut rt, &tab_id, "c2");
    assert_eq!(sort_error(&rt, &tab_id), None);
    let text = editor_text(&rt, &tab_id);
    assert_eq!(text.matches("ORDER BY").count(), 2, "{text}");
    assert_eq!(text.lines().next(), Some("SELECT * FROM orders;"));
}

#[test]
fn sorting_runs_only_the_select_of_a_script() {
    let state = test_support::demo_sql_rw_state(
        "INSERT INTO orders (id) VALUES (1);\nSELECT * FROM orders;",
    );
    let tab_id = state.active_tab_id().expect("active tab").to_string();
    let mut rt = run_sql(state, &tab_id);
    rt.click("sql-result-tab-1");
    rt.frame(DT);

    // A second INSERT would add a result or be refused by the read-only run.
    click_header(&mut rt, &tab_id, "c2");
    assert_eq!(sort_error(&rt, &tab_id), None);
    let state = rt.state.sql_tab(&tab_id).unwrap();
    assert_eq!(state.outcome.as_ref().unwrap().results.len(), 2);
    assert_eq!(state.active_result, 1);
    assert!(state.run_error.is_none());
    assert!(
        state
            .edit
            .text
            .starts_with("INSERT INTO orders (id) VALUES (1);\nSELECT * FROM orders ORDER BY")
    );
}

#[test]
fn an_edited_statement_is_not_sorted_but_a_moved_one_is() {
    let (mut rt, tab_id) = sorted_run("SELECT * FROM orders;");
    rt.update(|s, _| {
        let edit = &mut s.sql_tab_mut(&tab_id).unwrap().edit;
        edit.replace_text("SELECT * FROM orders WHERE id = 1;");
    });
    let token = rt.state.sql_tab(&tab_id).unwrap().run_token;
    click_header(&mut rt, &tab_id, "c2");
    assert_eq!(
        sort_error(&rt, &tab_id).as_deref(),
        Some("The query in the editor has changed. Run it again to sort.")
    );
    assert_eq!(rt.state.sql_tab(&tab_id).unwrap().run_token, token);
    assert_eq!(
        editor_text(&rt, &tab_id),
        "SELECT * FROM orders WHERE id = 1;"
    );
    assert!(rt.find("sql-sort-error-row").is_some());
    rt.click("sql-sort-error-dismiss");
    rt.frame(DT);
    assert!(rt.find("sql-sort-error-row").is_none());

    rt.update(|s, _| {
        let edit = &mut s.sql_tab_mut(&tab_id).unwrap().edit;
        edit.replace_text("-- note\nSELECT 1;\nSELECT * FROM orders;");
    });
    click_header(&mut rt, &tab_id, "c2");
    assert_eq!(sort_error(&rt, &tab_id), None);
    let text = editor_text(&rt, &tab_id);
    assert!(
        text.starts_with("-- note\nSELECT 1;\nSELECT * FROM orders ORDER BY"),
        "{text}"
    );
}

/// Make the first result's statement one that the demo backend fails or delays.
fn replace_statement(rt: &mut Runtime<AppState>, tab_id: &str, sql: &str) {
    rt.update(|s, _| {
        let state = s.sql_tab_mut(tab_id).unwrap();
        state.edit.replace_text(sql);
        let result = &mut state.outcome.as_mut().unwrap().results[0];
        if let nullpunkt_app::sql_tab::SqlResultState::Rows {
            source: Some(source),
            ..
        } = result
        {
            source.sql = sql.to_string();
        }
    });
}

#[test]
fn a_failed_or_cancelled_sort_keeps_the_rows() {
    let (mut rt, tab_id) = sorted_run("SELECT * FROM orders;");
    replace_statement(
        &mut rt,
        &tab_id,
        "SELECT * FROM orders WHERE customer <> '__error__'",
    );
    click_header(&mut rt, &tab_id, "c2");
    assert!(sort_error(&rt, &tab_id).is_some_and(|m| m.contains("syntax error")));
    assert_eq!(rows_of(&rt, &tab_id, 0), 24);
    assert!(rt.state.sql_tab(&tab_id).unwrap().run_error.is_none());
    assert!(editor_text(&rt, &tab_id).contains("ORDER BY"));
    assert_eq!(arrow(&rt, "c2").as_deref(), Some("Sorted ascending"));
    assert!(rt.find("sql-sort-error-row").is_some());
    assert!(rt.find("sql-result-grid-row").is_some());

    replace_statement(
        &mut rt,
        &tab_id,
        "SELECT * FROM orders WHERE customer <> 'wait'",
    );
    rt.click("c2");
    rt.frame(DT);
    let state = rt.state.sql_tab(&tab_id).unwrap();
    assert!(state.running && state.sorting == Some(0));
    assert!(state.sort_error.is_none());
    assert!(rt.find("sql-running").is_none(), "the grid stays");
    assert!(rt.find("sql-result-grid-row").is_some());
    // Further header clicks are ignored while the sort runs.
    let text = editor_text(&rt, &tab_id);
    rt.click("c3");
    rt.frame(DT);
    assert_eq!(editor_text(&rt, &tab_id), text);
    rt.key(KeyEvent::from(Key::Escape));
    wait_idle(&mut rt, &tab_id);
    assert_eq!(sort_error(&rt, &tab_id).as_deref(), Some("Query cancelled"));
    assert_eq!(rows_of(&rt, &tab_id, 0), 24);
}

#[test]
fn sorting_keeps_column_layout_and_keys_and_the_fk_link_does_not_sort() {
    let sql = "SELECT id, customer_id FROM orders;";
    let (mut rt, tab_id) = sorted_run(sql);
    let (grid_key, order) = {
        let grid = rt
            .state
            .sql_tab_mut(&tab_id)
            .and_then(|st| st.result_grid_mut(0))
            .unwrap();
        grid.grid.set_column_width("c1", 222.0);
        grid.grid
            .set_column_order(["#row", "c2", "c1"].map(String::from).to_vec());
        (grid.grid_key.clone(), grid.grid.column_order().to_vec())
    };
    rt.frame(DT);

    click_header(&mut rt, &tab_id, "c2");
    let grid = rt
        .state
        .sql_tab(&tab_id)
        .and_then(|st| st.result_grid(0))
        .unwrap();
    assert_eq!(grid.grid_key, grid_key);
    assert_eq!(grid.grid.column_width("c1"), Some(222.0));
    assert_eq!(grid.grid.column_order(), order.as_slice());
    assert!(grid.columns[0].is_primary_key);
    assert!(grid.columns[6].foreign_key.is_some());
    assert_eq!(grid.unique_key, vec![0]);
    assert_eq!(arrow(&rt, "c2").as_deref(), Some("Sorted ascending"));
    assert_eq!(arrow(&rt, "c1"), None);

    let text = editor_text(&rt, &tab_id);
    rt.click("fk-link-c6");
    rt.frame(DT);
    assert_eq!(rt.state.active_tab().unwrap().kind, TabKind::Data);
    assert_eq!(editor_text(&rt, &tab_id), text);
}

#[test]
fn results_that_cannot_be_sorted_have_no_sort_affordance() {
    let (mut rt, tab_id) = sorted_run("SELECT * FROM orders FOR UPDATE;");
    let grid = rt.state.sql_tab(&tab_id).unwrap().result_grid(0).unwrap();
    assert!(grid.sort.is_none());
    let token = rt.state.sql_tab(&tab_id).unwrap().run_token;
    click_header(&mut rt, &tab_id, "c2");
    assert_eq!(rt.state.sql_tab(&tab_id).unwrap().run_token, token);
    assert_eq!(sort_error(&rt, &tab_id), None);
    assert_eq!(
        editor_text(&rt, &tab_id),
        "SELECT * FROM orders FOR UPDATE;"
    );
}
