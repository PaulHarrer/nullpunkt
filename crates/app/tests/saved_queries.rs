//! Headless tests for renaming SQL tabs and saving queries.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use app_core::mcp::McpState;
use db_core::MemorySecretStore;
use nullpunkt_app::palette::{self, PaletteGroup};

use nullpunkt_app::saved_queries::{SavedQuery, SavedQueryStore};
use nullpunkt_app::state::{AppState, DialogId};
use nullpunkt_app::tabs::TabKind;
use nullpunkt_app::test_support;
use nullpunkt_app::workspace::{
    SessionSnapshot, TabKindSnapshot, TabSnapshot, WorkspaceRestore, WorkspaceSnapshot,
};
use rune::{Env, Key, KeyEvent, Mods, Runtime};

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);
const SQL: &str = "SELECT 1;";

fn runtime(state: AppState) -> Runtime<AppState> {
    let mut rt =
        nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0));
    settle(&mut rt);
    rt
}

/// One demo session with an active SQL tab (`Query 1`). Uses a temp config dir.
fn sql_runtime(sql: &str) -> Runtime<AppState> {
    let state = test_support::demo_sql_state(sql);
    assert!(state.config_dir.starts_with(std::env::temp_dir()));
    runtime(state)
}

fn settle(rt: &mut Runtime<AppState>) {
    for _ in 0..30 {
        rt.frame(DT);
    }
}

fn key(rt: &mut Runtime<AppState>, key: Key) {
    rt.key(KeyEvent::from(key));
    settle(rt);
}

fn command(rt: &mut Runtime<AppState>, c: char) {
    rt.key(KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    });
    settle(rt);
}

fn type_text(rt: &mut Runtime<AppState>, text: &str) {
    for ch in text.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(DT);
    }
}

fn centre(rt: &Runtime<AppState>, key: &str) -> (f32, f32) {
    let [x, y, w, h] = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
        .unwrap_or_else(|| panic!("missing {key}"))
        .rect;
    (x + w / 2.0, y + h / 2.0)
}

fn click_at(rt: &mut Runtime<AppState>, (x, y): (f32, f32)) {
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
}

fn double_click(rt: &mut Runtime<AppState>, at: (f32, f32)) {
    click_at(rt, at);
    rt.frame(0.05);
    click_at(rt, at);
    settle(rt);
}

fn right_click(rt: &mut Runtime<AppState>, key: &str) {
    let (x, y) = centre(rt, key);
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    settle(rt);
}

fn click(rt: &mut Runtime<AppState>, key: &str) {
    rt.click(key);
    settle(rt);
}

fn tab_id(rt: &Runtime<AppState>) -> String {
    rt.state.active_tab_id().expect("active tab").to_string()
}

fn title(rt: &Runtime<AppState>) -> String {
    rt.state.active_tab().expect("active tab").title.clone()
}

fn editor_text(rt: &Runtime<AppState>) -> String {
    rt.state
        .sql_tab(&tab_id(rt))
        .expect("sql tab")
        .edit
        .text
        .clone()
}

fn focus_editor(rt: &mut Runtime<AppState>) {
    let key = format!("sql-editor-{}", tab_id(rt));
    click(rt, &key);
}

fn open_rename(rt: &mut Runtime<AppState>) {
    let tab = format!("t-{}", tab_id(rt));
    let at = centre(rt, &tab);
    double_click(rt, at);
    assert!(rt.state.dialogs.contains(DialogId::QueryName));
}

fn dialog_open(rt: &Runtime<AppState>) -> bool {
    rt.state.dialogs.contains(DialogId::QueryName)
}

fn queries(rt: &Runtime<AppState>) -> Vec<SavedQuery> {
    SavedQueryStore::load(&rt.state.config_dir).list().to_vec()
}

fn has_text(rt: &Runtime<AppState>, key: &str, needle: &str) -> bool {
    rt.elements()
        .into_iter()
        .any(|e| e.key.as_deref() == Some(key) && e.text.is_some_and(|text| text.contains(needle)))
}

/// Label and disabled state of the toolbar save button.
fn save_button(rt: &Runtime<AppState>) -> (String, bool) {
    let button = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("sql-save") && !e.exiting)
        .expect("save button");
    (button.label.unwrap_or_default(), button.disabled)
}

#[test]
fn double_click_renames_the_tab_and_keeps_the_focus_in_the_dialog() {
    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    assert_eq!(rt.state.query_ui.name_edit.text, "Query 1");

    for _ in 0..60 {
        rt.frame(DT);
    }
    type_text(&mut rt, "Report");
    assert_eq!(rt.state.query_ui.name_edit.text, "Report");
    assert_eq!(editor_text(&rt), SQL);

    key(&mut rt, Key::Enter);
    assert!(!dialog_open(&rt));
    assert!(rt.find("query-name-input").is_none());
    assert_eq!(title(&rt), "Report");
    assert!(queries(&rt).is_empty(), "renaming does not save");

    // The editor has the focus again.
    type_text(&mut rt, "x");
    assert_ne!(editor_text(&rt), SQL);
}

#[test]
fn escape_and_blank_names_keep_the_title() {
    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    type_text(&mut rt, "Other");
    key(&mut rt, Key::Escape);
    assert!(!dialog_open(&rt));
    assert_eq!(title(&rt), "Query 1");

    open_rename(&mut rt);
    type_text(&mut rt, "  ");
    key(&mut rt, Key::Enter);
    assert!(!dialog_open(&rt));
    assert_eq!(title(&rt), "Query 1");

    open_rename(&mut rt);
    click(&mut rt, "query-name-cancel");
    assert!(!dialog_open(&rt));
}

#[test]
fn right_click_rename_works_and_table_tabs_offer_no_rename() {
    let mut rt = sql_runtime(SQL);
    let tab = format!("t-{}", tab_id(&rt));
    right_click(&mut rt, &tab);
    assert!(rt.state.tab_menu.is_some());
    click(&mut rt, "tab-rename");
    assert!(rt.state.tab_menu.is_none());
    assert!(dialog_open(&rt));
    type_text(&mut rt, "Menu name");
    assert_eq!(rt.state.query_ui.name_edit.text, "Menu name");
    click(&mut rt, "query-name-submit");
    assert_eq!(title(&rt), "Menu name");

    let mut rt = runtime(test_support::demo_data_state());
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.kind),
        Some(TabKind::Data)
    );
    let tab = format!("t-{}", tab_id(&rt));
    let at = centre(&rt, &tab);
    double_click(&mut rt, at);
    assert!(!dialog_open(&rt));
    right_click(&mut rt, &tab);
    assert!(rt.state.tab_menu.is_none());
    assert!(rt.find("tab-rename").is_none());
}

#[test]
fn tab_shortcuts_are_ignored_while_the_dialog_is_open() {
    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    command(&mut rt, 'w');
    command(&mut rt, 't');
    assert_eq!(rt.state.active_tabs().len(), 1);
    assert!(dialog_open(&rt));
}

#[test]
fn closing_the_tab_or_disconnecting_closes_the_dialog() {
    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    let id = tab_id(&rt);
    rt.update(|s, _tx| s.close_tab(&id));
    settle(&mut rt);
    assert!(!dialog_open(&rt));
    assert!(rt.state.query_ui.name_target.is_none());
    assert!(rt.find("query-name-input").is_none());

    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    let session = rt.state.active_session_id().expect("session");
    rt.update(|s, _tx| s.disconnect_session(session));
    for _ in 0..300 {
        rt.frame(DT);
        if rt.state.conn.session(session).is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    settle(&mut rt);
    assert!(rt.state.conn.session(session).is_none(), "disconnected");
    assert!(!dialog_open(&rt));
    assert!(rt.find("query-name-input").is_none());
}

#[test]
fn save_shortcut_names_the_query_then_updates_it() {
    let mut rt = sql_runtime(SQL);
    focus_editor(&mut rt);
    command(&mut rt, 's');
    assert!(dialog_open(&rt));
    assert_eq!(rt.state.query_ui.name_edit.text, "Query 1");

    type_text(&mut rt, "Totals");
    key(&mut rt, Key::Enter);
    assert!(!dialog_open(&rt));
    assert_eq!(title(&rt), "Totals");
    let saved = queries(&rt);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].name, "Totals");
    assert_eq!(saved[0].sql, SQL);
    assert_eq!(
        rt.state.active_tab().and_then(|tab| tab.saved_query),
        Some(saved[0].id)
    );
    assert_eq!(save_button(&rt), ("Saved".to_string(), true));

    type_text(&mut rt, " -- more");
    let text = editor_text(&rt);
    assert_ne!(text, SQL);
    assert_eq!(save_button(&rt), ("Save".to_string(), false));
    command(&mut rt, 's');
    assert!(!dialog_open(&rt));
    let updated = queries(&rt);
    assert_eq!(updated.len(), 1, "no duplicate");
    assert_eq!(updated[0].id, saved[0].id);
    assert_eq!(updated[0].sql, text);
}

#[test]
fn custom_titles_save_directly_and_collisions_show_an_error() {
    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    type_text(&mut rt, "Totals");
    key(&mut rt, Key::Enter);
    click(&mut rt, "sql-save");
    assert!(!dialog_open(&rt), "a custom title needs no dialog");
    assert_eq!(queries(&rt)[0].name, "Totals");

    // A second tab cannot take the same name.
    rt.update(|s, _tx| {
        s.new_sql_tab_active();
    });
    settle(&mut rt);
    focus_editor(&mut rt);
    type_text(&mut rt, "SELECT 2");
    command(&mut rt, 's');
    type_text(&mut rt, "totals");
    key(&mut rt, Key::Enter);
    assert!(dialog_open(&rt));
    assert!(has_text(&rt, "query-name-error", "already exists"));
    assert_eq!(title(&rt), "Query 2");
    assert_eq!(queries(&rt).len(), 1);
    key(&mut rt, Key::Escape);

    // Same for a tab whose custom title is taken.
    open_rename(&mut rt);
    type_text(&mut rt, "Totals");
    key(&mut rt, Key::Enter);
    command(&mut rt, 's');
    assert!(dialog_open(&rt));
    assert!(has_text(&rt, "query-name-error", "already exists"));
    assert_eq!(queries(&rt).len(), 1);
    assert_eq!(queries(&rt)[0].sql, SQL, "never overwritten");
}

#[test]
fn renaming_a_linked_tab_renames_the_entry_and_the_other_linked_tabs() {
    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    type_text(&mut rt, "Totals");
    key(&mut rt, Key::Enter);
    command(&mut rt, 's');
    let id = queries(&rt)[0].id;
    let first = tab_id(&rt);
    let session = rt.state.active_session_id().expect("session");
    rt.update(|s, _tx| {
        s.new_sql_tab_active();
        let second = s.active_tab_id().expect("second tab").to_string();
        s.tabs.set_saved_query(session, &second, Some(id));
    });
    settle(&mut rt);

    open_rename(&mut rt);
    type_text(&mut rt, "Sums");
    key(&mut rt, Key::Enter);
    assert!(!dialog_open(&rt));
    assert_eq!(queries(&rt)[0].name, "Sums");
    assert!(rt.state.active_tabs().iter().all(|tab| tab.title == "Sums"));
    assert_eq!(rt.state.active_tabs()[0].id, first);
}

#[test]
fn a_link_to_a_missing_entry_creates_a_new_one() {
    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    type_text(&mut rt, "Totals");
    key(&mut rt, Key::Enter);
    command(&mut rt, 's');
    let old = queries(&rt)[0].id;
    SavedQueryStore::load(&rt.state.config_dir)
        .delete(old)
        .expect("delete");

    focus_editor(&mut rt);
    type_text(&mut rt, "x");
    command(&mut rt, 's');
    let saved = queries(&rt);
    assert_eq!(saved.len(), 1);
    assert_ne!(saved[0].id, old);
    assert_eq!(
        rt.state.active_tab().and_then(|tab| tab.saved_query),
        Some(saved[0].id)
    );
}

#[test]
fn an_unwritable_store_shows_a_dismissible_banner() {
    let mut rt = sql_runtime(SQL);
    open_rename(&mut rt);
    type_text(&mut rt, "Totals");
    key(&mut rt, Key::Enter);
    std::fs::create_dir(rt.state.config_dir.join("queries.json.tmp")).expect("block writes");

    command(&mut rt, 's');
    assert!(!dialog_open(&rt));
    assert!(rt.find("sql-save-error-row").is_some());
    assert!(queries(&rt).is_empty());
    assert_eq!(rt.state.active_tab().and_then(|tab| tab.saved_query), None);
    click(&mut rt, "sql-save-error-dismiss");
    assert!(rt.find("sql-save-error-row").is_none());
}

#[test]
fn save_from_the_tab_menu_and_blank_sql_is_not_saved() {
    let mut rt = sql_runtime("   ");
    command(&mut rt, 's');
    assert!(!dialog_open(&rt));
    assert!(queries(&rt).is_empty());

    let mut rt = sql_runtime(SQL);
    let tab = format!("t-{}", tab_id(&rt));
    right_click(&mut rt, &tab);
    click(&mut rt, "tab-save");
    assert!(dialog_open(&rt));
    type_text(&mut rt, "From menu");
    key(&mut rt, Key::Enter);
    assert_eq!(queries(&rt)[0].name, "From menu");
}

#[test]
fn two_quick_clicks_on_a_close_button_do_not_open_the_dialog() {
    let mut rt = sql_runtime(SQL);
    rt.update(|s, _tx| {
        s.new_sql_tab_active();
        s.new_sql_tab_active();
    });
    settle(&mut rt);
    let id = tab_id(&rt);
    let [x, y, w, h] = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(format!("t-{id}").as_str()))
        .expect("tab")
        .rect;
    // The close button sits at the trailing end of the tab.
    let close = (x + w - 14.0, y + h / 2.0);
    double_click(&mut rt, close);
    assert!(rt.state.active_tabs().len() < 3, "a close button was hit");
    assert!(!dialog_open(&rt));
}

/// Save the active tab (default title) under `name`.
fn save_as(rt: &mut Runtime<AppState>, name: &str) -> uuid::Uuid {
    command(rt, 's');
    type_text(rt, name);
    key(rt, Key::Enter);
    queries(rt)
        .into_iter()
        .find(|query| query.name == name)
        .expect("saved")
        .id
}

fn close_active_tab(rt: &mut Runtime<AppState>) {
    let id = tab_id(rt);
    rt.update(|s, _tx| s.close_tab(&id));
    settle(rt);
}

fn open_list(rt: &mut Runtime<AppState>) {
    click(rt, "sql-saved-queries");
    assert!(list_open(rt));
}

fn list_open(rt: &Runtime<AppState>) -> bool {
    rt.state.dialogs.contains(DialogId::SavedQueries)
}

#[test]
fn a_saved_query_reopens_from_the_list_without_running() {
    let mut rt = sql_runtime(SQL);
    let id = save_as(&mut rt, "Totals");
    close_active_tab(&mut rt);
    assert!(rt.state.active_tabs().is_empty());

    rt.update(|s, _tx| s.open_saved_queries());
    settle(&mut rt);
    click(&mut rt, &format!("saved-open-{id}"));
    assert!(!list_open(&rt));
    assert_eq!(title(&rt), "Totals");
    assert_eq!(editor_text(&rt), SQL);
    assert_eq!(
        rt.state.active_tab().and_then(|tab| tab.saved_query),
        Some(id)
    );
    let state = rt.state.sql_tab(&tab_id(&rt)).expect("sql tab");
    assert!(!state.running);
    assert!(state.outcome.is_none());

    // The editor of the opened query has the focus.
    type_text(&mut rt, "x");
    assert_ne!(editor_text(&rt), SQL);
}

#[test]
fn a_new_app_state_still_lists_the_query() {
    let mut rt = sql_runtime(SQL);
    let id = save_as(&mut rt, "Totals");

    let dir = rt.state.config_dir.clone();
    let core = app_core::state::AppState::new(&dir, Arc::new(MemorySecretStore::new()))
        .expect("core state");
    let mcp = McpState::new(&dir).expect("mcp state");
    let restarted = AppState::new(Arc::new(core), mcp, dir);
    assert_eq!(restarted.saved_queries.get(id).expect("listed").sql, SQL);
}

#[test]
fn reopening_focuses_the_linked_tab_and_other_sessions_get_their_own() {
    let mut state = test_support::demo_two_sessions_state();
    test_support::open_demo_sql_tab(&mut state, SQL);
    let mut rt = runtime(state);
    let id = save_as(&mut rt, "Totals");
    focus_editor(&mut rt);
    type_text(&mut rt, "x");
    let edited = editor_text(&rt);
    let first = tab_id(&rt);
    rt.update(|s, _tx| {
        s.new_sql_tab_active();
    });
    settle(&mut rt);

    open_list(&mut rt);
    click(&mut rt, &format!("saved-open-{id}"));
    assert_eq!(tab_id(&rt), first);
    assert_eq!(rt.state.active_tabs().len(), 2);
    assert_eq!(editor_text(&rt), edited);

    rt.update(|s, _tx| s.activate_session(test_support::demo_staging_session_id()));
    settle(&mut rt);
    rt.update(|s, _tx| assert!(s.open_saved_query(id)));
    settle(&mut rt);
    assert_ne!(tab_id(&rt), first);
    assert_eq!(editor_text(&rt), SQL);
}

#[test]
fn opening_needs_an_active_session() {
    let mut rt = sql_runtime(SQL);
    let id = save_as(&mut rt, "Totals");
    rt.update(|s, _tx| {
        s.conn.active_session = None;
        s.open_saved_queries();
        assert!(!s.open_saved_query(id));
    });
    settle(&mut rt);
    assert!(list_open(&rt));
    assert!(rt.find("saved-queries-offline").is_some());
}

#[test]
fn renaming_in_the_list_retitles_open_tabs_and_escape_closes_one_dialog() {
    let mut rt = sql_runtime(SQL);
    let id = save_as(&mut rt, "Totals");
    open_list(&mut rt);

    click(&mut rt, &format!("saved-rename-{id}"));
    assert!(dialog_open(&rt));
    key(&mut rt, Key::Escape);
    assert!(!dialog_open(&rt));
    assert!(list_open(&rt));

    click(&mut rt, &format!("saved-rename-{id}"));
    type_text(&mut rt, "Sums");
    key(&mut rt, Key::Enter);
    assert!(!dialog_open(&rt));
    assert!(list_open(&rt));
    assert_eq!(title(&rt), "Sums");
    assert_eq!(queries(&rt)[0].name, "Sums");

    // Closing the list returns the focus to the editor.
    key(&mut rt, Key::Escape);
    assert!(!list_open(&rt));
    type_text(&mut rt, "x");
    assert_ne!(editor_text(&rt), SQL);
}

#[test]
fn delete_needs_confirmation_and_the_tab_keeps_its_text() {
    let mut rt = sql_runtime(SQL);
    let id = save_as(&mut rt, "Totals");
    open_list(&mut rt);

    click(&mut rt, &format!("saved-delete-{id}"));
    assert!(rt.state.dialogs.contains(DialogId::ConfirmDeleteQuery));
    assert_eq!(queries(&rt).len(), 1);
    key(&mut rt, Key::Escape);
    assert!(!rt.state.dialogs.contains(DialogId::ConfirmDeleteQuery));
    assert!(list_open(&rt));
    assert_eq!(queries(&rt).len(), 1);

    click(&mut rt, &format!("saved-delete-{id}"));
    click(&mut rt, "confirm-delete-query-confirm");
    assert!(queries(&rt).is_empty());
    assert!(list_open(&rt));
    assert!(rt.find("saved-queries-empty").is_some());
    key(&mut rt, Key::Escape);
    assert_eq!(editor_text(&rt), SQL);
    assert_eq!(title(&rt), "Totals");

    command(&mut rt, 's');
    let saved = queries(&rt);
    assert_eq!(saved.len(), 1);
    assert_ne!(saved[0].id, id);
}

#[test]
fn a_failed_delete_is_shown_in_the_list_until_reopened() {
    let mut rt = sql_runtime(SQL);
    let id = save_as(&mut rt, "Totals");
    std::fs::create_dir(rt.state.config_dir.join("queries.json.tmp")).expect("block writes");
    open_list(&mut rt);
    click(&mut rt, &format!("saved-delete-{id}"));
    click(&mut rt, "confirm-delete-query-confirm");
    assert!(list_open(&rt));
    assert!(rt.find("saved-queries-error").is_some());
    assert_eq!(queries(&rt).len(), 1);

    key(&mut rt, Key::Escape);
    open_list(&mut rt);
    assert!(rt.find("saved-queries-error").is_none());
}

#[test]
fn a_load_error_is_shown_in_the_list() {
    let mut state = test_support::demo_state();
    let dir = state.config_dir.clone();
    std::fs::write(dir.join("queries.json"), "{ broken").expect("write");
    state.saved_queries = SavedQueryStore::load(&dir);
    state.open_saved_queries();
    let rt = runtime(state);
    assert!(rt.find("saved-queries-load-error").is_some());
}

#[test]
fn long_names_stay_inside_the_dialog() {
    let mut rt = sql_runtime(SQL);
    let id = save_as(&mut rt, &"W".repeat(80));
    open_list(&mut rt);
    let delete = centre(&rt, &format!("saved-delete-{id}"));
    assert!(delete.0 < (SIZE.0 + 560.0) / 2.0, "{delete:?}");
}

fn palette_run(rt: &mut Runtime<AppState>, search: &str) {
    command(rt, 'k');
    type_text(rt, search);
    key(rt, Key::Enter);
    assert!(!rt.state.dialogs.contains(DialogId::Palette));
}

#[test]
fn the_palette_finds_and_opens_queries_and_dialogs_keep_the_focus() {
    let mut rt = sql_runtime(SQL);
    let id = save_as(&mut rt, "Quarterly");
    close_active_tab(&mut rt);
    palette_run(&mut rt, "Open query: Quarterly");
    assert_eq!(title(&rt), "Quarterly");
    assert_eq!(
        rt.state.active_tab().and_then(|tab| tab.saved_query),
        Some(id)
    );
    type_text(&mut rt, "x");
    assert_ne!(editor_text(&rt), SQL);

    palette_run(&mut rt, "Rename query tab");
    assert!(dialog_open(&rt));
    type_text(&mut rt, "Yearly");
    assert_eq!(rt.state.query_ui.name_edit.text, "Yearly");
    key(&mut rt, Key::Escape);

    palette_run(&mut rt, "Saved queries");
    assert!(list_open(&rt));
    let edited = editor_text(&rt);
    type_text(&mut rt, "zz");
    assert_eq!(editor_text(&rt), edited, "the dialog keeps the focus");
    key(&mut rt, Key::Escape);
    assert!(!list_open(&rt));

    palette_run(&mut rt, "Save query");
    assert_eq!(queries(&rt)[0].sql, edited);
}

#[test]
fn an_empty_palette_search_caps_saved_queries_at_ten() {
    let mut state = test_support::demo_state();
    for n in 0..12 {
        state
            .saved_queries
            .create(&format!("Q{n}"), SQL, db_core::DbKind::Postgres)
            .expect("create");
    }
    let items = palette::build_items(&state);
    let shown = palette::filter_items(&items, "")
        .into_iter()
        .filter(|&i| items[i].group == PaletteGroup::Queries)
        .count();
    assert_eq!(shown, 10);
}

#[test]
fn restoring_a_renamed_query_uses_its_name_and_keeps_the_text() {
    let mut state = test_support::demo_state();
    let id = state
        .saved_queries
        .create("Old", SQL, db_core::DbKind::Postgres)
        .expect("create");
    state.saved_queries.rename(id, "New").expect("rename");
    let mut restore = WorkspaceRestore::from_snapshot(WorkspaceSnapshot {
        sessions: vec![SessionSnapshot {
            profile_id: test_support::demo_profile_id(),
            tabs: vec![TabSnapshot {
                kind: TabKindSnapshot::Sql,
                schema: None,
                table: None,
                title: "Old".into(),
                sql: Some("SELECT 'draft';".into()),
                saved_query_id: Some(id),
            }],
            active_index: Some(0),
        }],
        ..WorkspaceSnapshot::default()
    });
    restore.start(&state.conn.profiles, true);
    state.restore = restore;

    let rt = runtime(state);
    assert_eq!(title(&rt), "New");
    assert_eq!(editor_text(&rt), "SELECT 'draft';");
}
