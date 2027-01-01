//! Headless tests for the native Data and Structure tabs.

#![forbid(unsafe_code)]

use std::time::Duration;

use nullpunkt_app::grid::GridCoordinate;
use nullpunkt_app::state::AppState;
use nullpunkt_app::tabs::TabKind;
use nullpunkt_app::test_support;
use rune::{Env, Key, KeyEvent, Mods, Runtime};

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

fn runtime(state: AppState) -> Runtime<AppState> {
    nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0))
}

fn command(c: char) -> KeyEvent {
    KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            cmd: true,
            ..Mods::default()
        },
    }
}

fn press(rt: &mut Runtime<AppState>, key: Key) {
    rt.key(KeyEvent::from(key));
    rt.frame(DT);
}

fn press_with(rt: &mut Runtime<AppState>, key: Key, mods: Mods) {
    rt.key(KeyEvent { key, mods });
    rt.frame(DT);
}

fn active_data_tab(rt: &Runtime<AppState>) -> &nullpunkt_app::data::DataTabState {
    let id = rt
        .state
        .active_tab_id()
        .expect("active data tab id")
        .to_string();
    rt.state.data_tabs.get(&id).expect("data tab state")
}

fn focus_grid(rt: &mut Runtime<AppState>) {
    let grid_key = active_data_tab(rt).grid_key.clone();
    rt.update(|_, tx| tx.focus(grid_key, true));
    rt.frame(DT);
}

fn wait_until_idle_fetch(rt: &mut Runtime<AppState>) {
    let tab_id = rt.state.active_tab_id().unwrap().to_string();
    for _ in 0..400 {
        let done = rt
            .state
            .data_tabs
            .get(&tab_id)
            .is_some_and(|state| !state.loading);
        if done {
            break;
        }
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    // settle the landed result's commit
    for _ in 0..3 {
        rt.frame(DT);
    }
    assert!(
        rt.state
            .data_tabs
            .get(&tab_id)
            .is_some_and(|state| !state.loading),
        "page fetch settles"
    );
}

#[test]
fn data_tab_renders_grid_toolbar_headers_and_selected_cell() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);

    for key in [
        "data-tab",
        "data-toolbar",
        "data-filter",
        "data-refresh",
        "data-open-query",
        "data-export-button",
        "data-page-size",
        "data-prev-page",
        "data-next-page",
        "data-range-label",
        "data-grid-wrap",
    ] {
        assert!(rt.find(key).is_some(), "missing {key}");
    }
    let elements = rt.elements();
    let headers = elements
        .iter()
        .filter(|e| e.role == "columnheader" && !e.exiting)
        .count();
    assert_eq!(headers, 11, "gutter + 10 data columns");
    let cells = elements
        .iter()
        .filter(|e| e.role == "gridcell" && !e.exiting)
        .count();
    assert!(cells >= 9 * 10, "virtualized rows mounted: {cells} cells");
    assert!(
        elements
            .iter()
            .any(|e| e.key.as_deref() == Some("active-cell") && !e.exiting),
        "selected cell has the accent outline element"
    );
    let state = active_data_tab(&rt);
    assert_eq!(state.selection, Some(GridCoordinate::new(2, 2)));
    assert_eq!(state.range_label(), "rows 1–500+");
    assert_eq!(state.page.as_ref().unwrap().page_rows(), 500);
}

#[test]
fn data_grid_keyboard_navigation_moves_the_selected_cell() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    focus_grid(&mut rt);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(2, 2))
    );

    press(&mut rt, Key::Down);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(3, 2))
    );
    press(&mut rt, Key::Right);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(3, 3))
    );
    press(&mut rt, Key::Home);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(3, 0))
    );
    press(&mut rt, Key::End);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(3, 9))
    );
    press_with(
        &mut rt,
        Key::Home,
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(0, 0))
    );
    press_with(
        &mut rt,
        Key::End,
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(499, 9))
    );
    // The selected cell is scrolled into view and mounted.
    for _ in 0..60 {
        rt.frame(DT);
    }
    assert!(
        rt.elements()
            .into_iter()
            .any(|e| !e.exiting && e.key.as_deref() == Some("active-cell")),
        "last cell scrolled into the mounted window"
    );
    let page_rows = ((active_data_tab(&rt).grid_height / 28.0).floor() as usize)
        .saturating_sub(2)
        .max(1);
    press(&mut rt, Key::PageUp);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(499 - page_rows, 9))
    );
    press(&mut rt, Key::Up);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(499 - page_rows - 1, 9))
    );
}

#[test]
fn enter_opens_inspector_and_escape_closes_it() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    focus_grid(&mut rt);
    // Selected cell (2, 2) is a customer name.
    let expected = active_data_tab(&rt)
        .page
        .as_ref()
        .unwrap()
        .raw(2, 2)
        .unwrap()
        .to_string();

    press(&mut rt, Key::Enter);
    assert_eq!(
        active_data_tab(&rt).inspect,
        Some(GridCoordinate::new(2, 2))
    );
    assert!(rt.find("grid-inspector").is_some(), "inspector mounted");
    assert!(rt.find("inspector-value").is_some(), "value section");
    let elements = rt.elements();
    assert!(
        elements
            .iter()
            .any(|e| e.key.as_deref() == Some("inspector-value")
                && e.text.as_deref() == Some(expected.as_str())
                || e.text.as_deref() == Some(expected.as_str())),
        "inspector shows the full value"
    );

    press(&mut rt, Key::Escape);
    assert_eq!(active_data_tab(&rt).inspect, None);
    assert!(
        rt.find("grid-inspector").is_none(),
        "Escape closes the inspector"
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
fn right_click_menu_copies_the_clicked_cell() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    let (row, col) = (2, 1);
    let expected = active_data_tab(&rt)
        .page
        .as_ref()
        .unwrap()
        .raw(row, col)
        .unwrap()
        .to_string();
    // Right-click the text itself: the cell menu must win over text selection.
    let rect = rt
        .elements()
        .into_iter()
        .filter(|e| e.role == "gridcell" && !e.exiting)
        .nth(row * 10 + col)
        .expect("grid cell")
        .rect;
    let point = (rect[0] + 14.0, rect[1] + rect[3] / 2.0);

    right_click(&mut rt, point);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(row, col))
    );
    assert!(rt.find("grid-cell-copy").is_some(), "menu is open");
    assert!(rt.take_copy_request().is_none(), "nothing copied yet");

    rt.click("grid-cell-copy");
    rt.frame(DT);
    let clip = rt.take_copy_request();
    assert_eq!(clip.as_deref(), Some(expected.as_str()));
    assert!(rt.state.cell_menu.is_none(), "menu closes after copying");

    // Escape closes the menu without copying.
    right_click(&mut rt, point);
    assert!(rt.state.cell_menu.is_some());
    press(&mut rt, Key::Escape);
    assert!(rt.state.cell_menu.is_none());
    assert!(rt.take_copy_request().is_none());
}

#[test]
fn right_click_menu_queries_the_referenced_row() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    let (row, col) = (2, 1);
    let orders_tab = rt.state.active_tab_id().expect("orders tab").to_string();
    let expected_value = active_data_tab(&rt)
        .page
        .as_ref()
        .unwrap()
        .raw(row, col)
        .unwrap()
        .to_string();
    let expected_sql =
        format!("SELECT * FROM \"public\".\"customers\" WHERE \"id\" = '{expected_value}';");
    let rect = rt
        .elements()
        .into_iter()
        .filter(|e| e.role == "gridcell" && !e.exiting)
        .nth(row * 10 + col)
        .expect("grid cell")
        .rect;
    let point = (rect[0] + 14.0, rect[1] + rect[3] / 2.0);

    right_click(&mut rt, point);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(row, col))
    );
    assert!(rt.find("grid-cell-copy").is_some(), "menu is open");
    assert!(
        rt.find("grid-cell-open-referenced").is_some(),
        "FK cell offers the referenced-row item"
    );

    rt.click("grid-cell-open-referenced");
    rt.frame(DT);
    assert!(rt.state.cell_menu.is_none(), "menu closes after the action");
    let new_tab = rt.state.active_tab_id().expect("new sql tab").to_string();
    assert_ne!(new_tab, orders_tab);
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
        rt.state.data_tabs.contains_key(&orders_tab),
        "source data tab stays open"
    );
    assert!(
        rt.state
            .tabs
            .tabs(session)
            .iter()
            .any(|tab| tab.id == orders_tab),
        "source data tab remains in the strip"
    );
    let sql_state = rt.state.sql_tab(&new_tab).expect("new sql tab state");
    assert_eq!(sql_state.edit.text, expected_sql);
    assert!(
        sql_state.running || sql_state.outcome.is_some(),
        "the query was started"
    );
}

#[test]
fn right_click_referenced_row_reports_a_quoting_error_without_opening_a_tab() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    let orders_tab = rt.state.active_tab_id().expect("orders tab").to_string();
    rt.update(|s, _| {
        s.data_tabs.get_mut(&orders_tab).unwrap().columns[1]
            .foreign_key
            .as_mut()
            .unwrap()
            .schema = "bad\0schema".into();
    });
    let (row, col) = (2, 1);
    let rect = rt
        .elements()
        .into_iter()
        .filter(|e| e.role == "gridcell" && !e.exiting)
        .nth(row * 10 + col)
        .expect("grid cell")
        .rect;
    let point = (rect[0] + 14.0, rect[1] + rect[3] / 2.0);
    right_click(&mut rt, point);
    assert!(rt.find("grid-cell-open-referenced").is_some());

    rt.click("grid-cell-open-referenced");
    rt.frame(DT);
    assert_eq!(rt.state.active_tab_id(), Some(orders_tab.as_str()));
    assert_eq!(rt.state.tabs.tabs(test_support::demo_session_id()).len(), 1);
    let state = rt.state.data_tabs.get(&orders_tab).expect("data tab");
    assert!(
        state
            .error
            .as_ref()
            .is_some_and(|err| err.message.contains("Could not build query")),
        "build error surfaced: {:?}",
        state.error
    );
}

#[test]
fn right_click_menu_has_no_referenced_row_item_for_a_non_fk_column() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    // Column c2 is `customer` (text), not a foreign key.
    let (row, col) = (2, 2);
    let rect = rt
        .elements()
        .into_iter()
        .filter(|e| e.role == "gridcell" && !e.exiting)
        .nth(row * 10 + col)
        .expect("grid cell")
        .rect;
    let point = (rect[0] + 14.0, rect[1] + rect[3] / 2.0);
    right_click(&mut rt, point);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(row, col))
    );
    assert!(rt.find("grid-cell-copy").is_some(), "menu is open");
    assert!(
        rt.find("grid-cell-open-referenced").is_none(),
        "non-FK cell has no referenced-row item"
    );
}

#[test]
fn inspector_shows_pretty_json_and_copy_copies_the_full_value() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    focus_grid(&mut rt);
    // Inspect metadata (column 4, row 1): a JSON object.
    press_with(
        &mut rt,
        Key::End,
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    // Move to row 1, col 4 via keyboard: Home, End? Use state selection to stay focused.
    rt.update(|s, _| {
        let id = s.active_tab_id().unwrap().to_string();
        let state = s.data_tabs.get_mut(&id).unwrap();
        state.selection = Some(GridCoordinate::new(1, 4));
    });
    rt.frame(DT);
    press(&mut rt, Key::Enter);
    assert_eq!(
        active_data_tab(&rt).inspect,
        Some(GridCoordinate::new(1, 4))
    );
    assert!(rt.find("inspector-json").is_some(), "JSON preview shown");
    let raw = active_data_tab(&rt)
        .page
        .as_ref()
        .unwrap()
        .raw(1, 4)
        .unwrap()
        .to_string();
    let pretty = active_data_tab(&rt)
        .page
        .as_ref()
        .map(|_| nullpunkt_app::grid::pretty_json(Some(&raw)))
        .unwrap()
        .unwrap();
    assert!(pretty.contains("\n  \"source\":"));
    assert!(rt.find("inspector-json").is_some());

    rt.click("inspector-copy");
    rt.frame(DT);
    assert_eq!(
        active_data_tab(&rt).last_copied.as_deref(),
        Some(raw.as_str())
    );
    let clip = rt.take_copy_request();
    assert_eq!(clip.as_deref(), Some(raw.as_str()));

    // Escape from the global capture path also closes the inspector.
    rt.update(|_, tx| tx.blur());
    rt.frame(DT);
    press(&mut rt, Key::Escape);
    assert_eq!(active_data_tab(&rt).inspect, None);
}

#[test]
fn mod_c_copies_the_selected_cell_full_text() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    focus_grid(&mut rt);
    let expected = active_data_tab(&rt)
        .page
        .as_ref()
        .unwrap()
        .raw(2, 2)
        .unwrap()
        .to_string();
    rt.key(command('c'));
    rt.frame(DT);
    assert_eq!(
        active_data_tab(&rt).last_copied.as_deref(),
        Some(expected.as_str())
    );
    let clip = rt.take_copy_request();
    assert_eq!(clip.as_deref(), Some(expected.as_str()));
    assert!(rt.find("data-copied-toast").is_some(), "copied toast");

    // Move down and copy again: the new cell's value is copied.
    press(&mut rt, Key::Down);
    let second = active_data_tab(&rt)
        .page
        .as_ref()
        .unwrap()
        .raw(3, 2)
        .unwrap()
        .to_string();
    rt.key(command('c'));
    rt.frame(DT);
    assert_eq!(
        active_data_tab(&rt).last_copied.as_deref(),
        Some(second.as_str())
    );
}

#[test]
fn header_click_cycles_sort_asc_desc_none_and_refetches() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    // Column c3 is "status".
    rt.click("c3");
    rt.frame(DT);
    {
        let state = active_data_tab(&rt);
        let sort = state
            .sort
            .first()
            .expect("ascending sort after first click");
        assert_eq!(sort.column, "status");
        assert_eq!(sort.direction, db_core::SortDirection::Asc);
    }
    wait_until_idle_fetch(&mut rt);

    rt.click("c3");
    rt.frame(DT);
    {
        let state = active_data_tab(&rt);
        let sort = state
            .sort
            .first()
            .expect("descending sort after second click");
        assert_eq!(sort.column, "status");
        assert_eq!(sort.direction, db_core::SortDirection::Desc);
        assert!(sort_label(&rt, "status").is_some());
    }
    wait_until_idle_fetch(&mut rt);

    rt.click("c3");
    rt.frame(DT);
    {
        let state = active_data_tab(&rt);
        assert!(state.sort.is_empty(), "third click clears the sort");
        assert!(sort_label(&rt, "status").is_none(), "indicator cleared");
    }
    wait_until_idle_fetch(&mut rt);
}

fn sort_label(rt: &Runtime<AppState>, column: &str) -> Option<String> {
    let key = format!("sort-{column}");
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key.as_str()) && !e.exiting)
        .and_then(|e| e.label)
}

#[test]
fn several_columns_sort_in_activation_order() {
    use db_core::SortDirection::{Asc, Desc};
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    let click = |rt: &mut Runtime<AppState>, key: &str| {
        rt.click(key);
        rt.frame(DT);
        wait_until_idle_fetch(rt);
    };
    let sorts = |rt: &Runtime<AppState>| {
        active_data_tab(rt)
            .sort
            .iter()
            .map(|spec| (spec.column.clone(), spec.direction))
            .collect::<Vec<_>>()
    };
    let status = || "status".to_string();
    let id = || "id".to_string();

    // status descending, then id ascending.
    click(&mut rt, "c3");
    click(&mut rt, "c3");
    click(&mut rt, "c0");
    assert_eq!(sorts(&rt), vec![(status(), Desc), (id(), Asc)]);
    assert_eq!(
        sort_label(&rt, "status").as_deref(),
        Some("Sorted descending, priority 1")
    );
    assert_eq!(
        sort_label(&rt, "id").as_deref(),
        Some("Sorted ascending, priority 2")
    );
    {
        let page = active_data_tab(&rt).page.as_ref().unwrap();
        let key = |row: usize| {
            (
                page.raw(row, 3).map(str::to_string),
                page.raw(row, 0).unwrap().parse::<i64>().unwrap(),
            )
        };
        let mut ties = 0;
        for row in 1..page.page_rows() {
            let (previous, current) = (key(row - 1), key(row));
            assert!(previous.0 >= current.0, "status descending at row {row}");
            if previous.0 == current.0 {
                ties += 1;
                assert!(previous.1 < current.1, "id ascending at row {row}");
            }
        }
        assert!(ties > 0, "demo data has equal statuses");
    }

    // Changing a direction keeps the priority.
    click(&mut rt, "c0");
    assert_eq!(sorts(&rt), vec![(status(), Desc), (id(), Desc)]);

    // Clearing the first sort leaves the second one active.
    click(&mut rt, "c3");
    assert_eq!(sorts(&rt), vec![(id(), Desc)]);
    assert_eq!(sort_label(&rt, "id").as_deref(), Some("Sorted descending"));

    // Sorting it again puts it last.
    click(&mut rt, "c3");
    assert_eq!(sorts(&rt), vec![(id(), Desc), (status(), Asc)]);
}

#[test]
fn foreign_key_header_icon_opens_referenced_table_without_sorting() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    // Column c1 is `customer_id`, a foreign key to public.customers.
    let orders_tab = rt.state.active_tab_id().expect("orders tab").to_string();
    let elements = rt.elements();
    let link = elements
        .iter()
        .find(|e| e.key.as_deref() == Some("fk-link-c1"))
        .expect("foreign-key link icon mounted");
    assert_eq!(link.role, "button");
    assert_eq!(
        link.label.as_deref(),
        Some("Open referenced table public.customers")
    );
    assert!(
        rt.find("fk-key-c1").is_some(),
        "FK-only column shows the yellow key icon"
    );
    // PK-only column `id` keeps its hidden blue key without a button.
    assert!(rt.find("fk-key-c0").is_none());

    rt.click("fk-link-c1");
    rt.frame(DT);
    let active = rt.state.active_tab().expect("active tab");
    assert_eq!(active.kind, TabKind::Data);
    let table = active.table.as_ref().expect("referenced table");
    assert_eq!(table.schema, "public");
    assert_eq!(table.name, "customers");
    let orders = rt
        .state
        .data_tabs
        .get(&orders_tab)
        .expect("orders tab state retained");
    assert!(
        orders.sort.is_empty(),
        "clicking the FK icon must not sort the column"
    );
    assert!(orders.grid.sort().is_none());
}

#[test]
fn filter_applies_on_enter_and_escape_clears_it() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    rt.click("data-filter");
    rt.frame(DT);
    for ch in "pending".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(DT);
    }
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(DT);
    assert_eq!(active_data_tab(&rt).filter_applied, "pending");
    wait_until_idle_fetch(&mut rt);
    {
        let state = active_data_tab(&rt);
        let page = state.page.as_ref().unwrap();
        assert!(page.page_rows() > 0);
        let status_col = state
            .columns
            .iter()
            .position(|column| column.name == "status")
            .unwrap();
        for row in 0..page.page_rows() {
            assert_eq!(page.raw(row, status_col), Some("pending"));
        }
    }
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert_eq!(active_data_tab(&rt).filter_applied, "");
    wait_until_idle_fetch(&mut rt);
    assert_eq!(active_data_tab(&rt).page.as_ref().unwrap().page_rows(), 500);
}

#[test]
fn filter_clear_button_clears_text_and_reloads_unfiltered_rows() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    rt.click("data-filter");
    rt.frame(DT);
    for ch in "pending".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(DT);
    }
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(DT);
    assert_eq!(active_data_tab(&rt).filter.text, "pending");
    assert_eq!(active_data_tab(&rt).filter_applied, "pending");
    wait_until_idle_fetch(&mut rt);

    rt.click("data-filter/action");
    rt.frame(DT);
    assert_eq!(active_data_tab(&rt).filter.text, "");
    assert_eq!(active_data_tab(&rt).filter_applied, "");
    wait_until_idle_fetch(&mut rt);
    assert_eq!(active_data_tab(&rt).page.as_ref().unwrap().page_rows(), 500);
}

#[test]
fn structure_tab_renders_columns_indexes_and_foreign_keys() {
    let mut rt = runtime(test_support::demo_structure_state());
    rt.frame(0.0);

    for key in [
        "structure-tab",
        "structure-toolbar",
        "structure-open-data",
        "structure-refresh",
        "structure-columns",
        "structure-columns-table",
        "structure-indexes",
        "structure-indexes-table",
        "structure-foreign-keys",
        "structure-foreign-keys-table",
    ] {
        assert!(rt.find(key).is_some(), "missing {key}");
    }
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    for expected in [
        "orders_pkey",
        "orders_customer_id_idx",
        "orders_customer_id_fkey",
        "public.customers",
        "customer_id",
        "IDENTITY",
        "PRIMARY",
        "UNIQUE",
    ] {
        assert!(
            texts.iter().any(|text| text == expected),
            "missing text {expected:?}"
        );
    }

    rt.click("structure-copy-columns");
    rt.frame(DT);
    let clip = rt.take_copy_request().expect("copied columns");
    let text = clip.content().text();
    assert!(text.starts_with("#\tName\tType"), "{text:?}");
    assert!(text.contains("id\tbigint"), "{text:?}");
}

#[test]
fn scrolling_to_the_last_row_auto_paginates_and_preserves_selection() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    focus_grid(&mut rt);
    press_with(
        &mut rt,
        Key::End,
        Mods {
            cmd: true,
            ..Mods::default()
        },
    );
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(499, 9))
    );
    for _ in 0..400 {
        let done = active_data_tab(&rt)
            .page
            .as_ref()
            .is_some_and(|page| page.page_rows() == 1000)
            && !active_data_tab(&rt).loading_more;
        if done {
            break;
        }
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    for _ in 0..3 {
        rt.frame(DT);
    }
    let state = active_data_tab(&rt);
    assert_eq!(state.page.as_ref().unwrap().page_rows(), 1000);
    assert_eq!(state.range_label(), "rows 1–1,000+");
    assert_eq!(
        state.selection,
        Some(GridCoordinate::new(499, 9)),
        "selection preserved across append"
    );
}

#[test]
fn paging_next_and_previous_fetches_adjacent_pages() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    rt.click("data-next-page");
    rt.frame(DT);
    assert_eq!(active_data_tab(&rt).offset, 500);
    wait_until_idle_fetch(&mut rt);
    assert_eq!(active_data_tab(&rt).range_label(), "rows 501–1,000+");
    assert_eq!(active_data_tab(&rt).page.as_ref().unwrap().offset, 500);

    rt.click("data-prev-page");
    rt.frame(DT);
    assert_eq!(active_data_tab(&rt).offset, 0);
    wait_until_idle_fetch(&mut rt);
    assert_eq!(active_data_tab(&rt).range_label(), "rows 1–500+");
}

#[test]
fn export_menu_cancel_shows_notice() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    rt.click("data-export-button");
    rt.frame(DT);
    assert!(rt.find("data-export-csv").is_some(), "export menu opened");
    rt.click("data-export-csv");
    rt.frame(DT);
    rt.resolve_save_file_dialog(None)
        .expect("save dialog pending");
    rt.frame(DT);
    rt.frame(DT);
    let state = active_data_tab(&rt);
    assert!(!state.exporting);
    let notice = state.export_notice.as_ref().expect("cancelled notice");
    assert_eq!(notice.text, "Export cancelled.");
    assert!(rt.find("data-export-notice").is_some());
}

#[test]
fn clicking_a_boolean_switch_cell_toggles_it_directly() {
    let mut state = test_support::demo_data_state();
    if let Some(session) = state.conn.sessions.first_mut() {
        session.access_mode = db_core::AccessMode::ReadWrite;
        session.server_info.access_mode = db_core::AccessMode::ReadWrite;
    }
    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.frame(DT);
    // Column 6 is the boolean `is_paid`; find an editable boolean row with a
    // non-null value.
    let row = {
        let state = active_data_tab(&rt);
        assert!(state.can_edit_boolean(0, 6), "boolean column is editable");
        let page = state.page.as_ref().unwrap();
        (0..page.page_rows().min(20))
            .find(|&row| {
                state.can_edit_boolean(row, 6)
                    && page
                        .raw(row, 6)
                        .and_then(nullpunkt_app::grid::boolean_cell_value)
                        .is_some()
            })
            .expect("editable boolean cell")
    };
    let initial = active_data_tab(&rt)
        .page
        .as_ref()
        .unwrap()
        .raw(row, 6)
        .and_then(nullpunkt_app::grid::boolean_cell_value)
        .expect("boolean cell value");
    let key = nullpunkt_app::grid::cell_key(row, 6);
    let switch_key = format!("boolean-switch-{row}-6");
    assert!(rt.find(&switch_key).is_some(), "switch mounted");
    rt.click(&switch_key);
    rt.frame(DT);
    for _ in 0..400 {
        let state = active_data_tab(&rt);
        if !state.pending_cells.contains(&key) && state.cell_overrides.contains_key(&key) {
            break;
        }
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    let state = active_data_tab(&rt);
    assert!(!state.pending_cells.contains(&key), "inline toggle settled");
    assert_eq!(
        state.cell_overrides.get(&key),
        Some(&Some(if !initial { "true" } else { "false" }.to_string())),
        "clicking the switch toggles the boolean cell"
    );
}

#[test]
fn statusbar_shows_data_page_elapsed_and_rows() {
    let mut state = test_support::fixture();
    test_support::seed_demo(&mut state);
    let session = test_support::demo_session_id();
    let table = db_core::TableRef {
        schema: "public".into(),
        name: "orders".into(),
    };
    let tab_id = state
        .tabs
        .open_table_tab(session, TabKind::Data, table, Some(48_210));
    let mut rt = runtime(state);
    rt.frame(DT);
    for _ in 0..400 {
        let done = rt
            .state
            .data_tabs
            .get(&tab_id)
            .is_some_and(|state| !state.loading && state.page.is_some());
        if done {
            break;
        }
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    for _ in 0..3 {
        rt.frame(DT);
    }
    let tab = rt.state.active_tab().expect("active tab");
    let stats = tab.stats.expect("data stats");
    assert_eq!(stats.rows, Some(500));
    assert!(stats.has_more);
    assert!(stats.elapsed_ms.is_some());
    let elements = rt.elements();
    let query_text = elements
        .iter()
        .find(|e| e.key.as_deref() == Some("statusbar-query"))
        .and_then(|e| e.text.clone())
        .unwrap_or_default();
    let rows_text = elements
        .iter()
        .find(|e| e.key.as_deref() == Some("statusbar-rows"))
        .and_then(|e| e.text.clone())
        .unwrap_or_default();
    assert!(
        query_text.starts_with("query ") && query_text != "query —",
        "{query_text:?}"
    );
    assert_eq!(rows_text, "rows 500+");
}

fn read_write_demo_data_state() -> AppState {
    let mut state = test_support::demo_data_state();
    let session_id = test_support::demo_session_id();
    if let Some(session) = state
        .conn
        .sessions
        .iter_mut()
        .find(|session| session.session_id == session_id)
    {
        session.access_mode = db_core::AccessMode::ReadWrite;
        session.server_info.access_mode = db_core::AccessMode::ReadWrite;
    }
    state
}

fn double_click(rt: &mut Runtime<AppState>, x: f32, y: f32) {
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.05);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(DT);
}

fn select_and_reveal(rt: &mut Runtime<AppState>, row: usize, col: usize) {
    let tab_id = rt.state.active_tab_id().expect("tab id").to_string();
    rt.update(|s, tx| {
        let Some(state) = s.data_tabs.get(&tab_id) else {
            return;
        };
        let Some(page) = state.page.as_ref() else {
            return;
        };
        let row_id = page.row_id(row).to_string();
        let grid_key = state.grid_key.clone();
        tx.scroll_into_view_in(grid_key, format!("{row_id}/c{col}/active-cell"));
        if let Some(state) = s.data_tabs.get_mut(&tab_id) {
            state.selection = Some(GridCoordinate::new(row, col));
        }
    });
    for _ in 0..60 {
        rt.frame(DT);
    }
}

fn cell_center(rt: &Runtime<AppState>, row: usize, col: usize) -> (f32, f32) {
    let tab_id = rt.state.active_tab_id().expect("tab id");
    let row_id = rt
        .state
        .data_tabs
        .get(tab_id)
        .and_then(|state| state.page.as_ref())
        .map(|page| page.row_id(row).to_string())
        .expect("page row id");
    let suffix = format!("/{row_id}/c{col}");
    let element = rt
        .elements()
        .into_iter()
        .find(|element| {
            !element.exiting && element.role == "gridcell" && element.path.ends_with(&suffix)
        })
        .unwrap_or_else(|| panic!("gridcell {row}:{col} mounted (suffix {suffix})"));
    let [x, y, w, h] = element.rect;
    (x + w * 0.5, y + h * 0.5)
}

fn wait_until_edit_settles(rt: &mut Runtime<AppState>, key: u64) {
    for _ in 0..400 {
        let settled = {
            let state = active_data_tab(rt);
            !state.pending_cells.contains(&key) && state.cell_overrides.contains_key(&key)
        };
        if settled {
            break;
        }
        rt.frame(DT);
        std::thread::sleep(Duration::from_millis(2));
    }
    let state = active_data_tab(rt);
    assert!(!state.pending_cells.contains(&key), "inline edit settled");
}

fn type_text(rt: &mut Runtime<AppState>, text: &str) {
    for ch in text.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(DT);
    }
}

#[test]
fn double_clicking_an_editable_text_cell_opens_the_inline_editor() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    assert_eq!(
        active_data_tab(&rt).selection,
        Some(GridCoordinate::new(2, 2))
    );
    let raw = active_data_tab(&rt)
        .page
        .as_ref()
        .unwrap()
        .raw(2, 2)
        .unwrap()
        .to_string();
    let (x, y) = rt.find("active-cell").expect("selected cell");
    double_click(&mut rt, x, y);

    let state = active_data_tab(&rt);
    let editor = state.editing.as_ref().expect("inline editor open");
    assert_eq!((editor.row, editor.col), (2, 2));
    match &editor.kind {
        nullpunkt_app::data::CellEditorKind::Text(edit) => {
            assert_eq!(edit.text, raw);
            assert_eq!(edit.range(), (0, raw.len()), "all text selected");
            assert!(edit.focused, "editor focused");
        }
        _ => panic!("expected text editor"),
    }
    assert!(
        rt.find("cell-editor-2-2").is_some(),
        "editor element mounted"
    );
}

#[test]
fn typing_in_the_inline_editor_and_pressing_enter_updates_the_cell() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    let (x, y) = rt.find("active-cell").expect("selected cell");
    double_click(&mut rt, x, y);
    assert!(active_data_tab(&rt).editing.is_some(), "editing started");
    type_text(&mut rt, "Edited");
    press(&mut rt, Key::Enter);

    let key = nullpunkt_app::grid::cell_key(2, 2);
    wait_until_edit_settles(&mut rt, key);
    let state = active_data_tab(&rt);
    assert!(state.editing.is_none(), "editor closed after Enter");
    assert_eq!(
        state.cell_overrides.get(&key),
        Some(&Some("Edited".to_string()))
    );
    assert_eq!(state.current_cell_text(2, 2).as_deref(), Some("Edited"));
    assert!(state.cell_edit_error.is_none());
}

#[test]
fn escape_cancels_the_inline_edit_without_saving() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    let original = active_data_tab(&rt).current_cell_text(2, 2).unwrap();
    let (x, y) = rt.find("active-cell").expect("selected cell");
    double_click(&mut rt, x, y);
    assert!(active_data_tab(&rt).editing.is_some(), "editing started");
    type_text(&mut rt, "Discarded");
    press(&mut rt, Key::Escape);

    let key = nullpunkt_app::grid::cell_key(2, 2);
    let state = active_data_tab(&rt);
    assert!(state.editing.is_none(), "editor closed after Escape");
    assert!(!state.cell_overrides.contains_key(&key));
    assert_eq!(state.current_cell_text(2, 2), Some(original));
    assert!(
        !rt.presented_focus_key()
            .unwrap_or_default()
            .contains("cell-editor"),
        "focus returned to the grid"
    );
}

#[test]
fn clicking_another_cell_commits_the_inline_edit_and_selects_it() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    let (x, y) = rt.find("active-cell").expect("selected cell");
    double_click(&mut rt, x, y);
    assert!(active_data_tab(&rt).editing.is_some(), "editing started");
    type_text(&mut rt, "Moved");
    let key = nullpunkt_app::grid::cell_key(2, 2);

    let (cx, cy) = cell_center(&rt, 2, 0);
    rt.pointer_move(cx, cy);
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(DT);

    wait_until_edit_settles(&mut rt, key);
    let state = active_data_tab(&rt);
    assert!(state.editing.is_none(), "editor closed on cell click");
    assert_eq!(
        state.selection,
        Some(GridCoordinate::new(2, 0)),
        "clicked cell selected"
    );
    assert_eq!(
        state.cell_overrides.get(&key),
        Some(&Some("Moved".to_string()))
    );
    assert_eq!(state.current_cell_text(2, 2).as_deref(), Some("Moved"));
}

#[test]
fn read_only_double_click_opens_the_inspector_instead_of_editing() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    let (x, y) = rt.find("active-cell").expect("selected cell");
    double_click(&mut rt, x, y);

    let state = active_data_tab(&rt);
    assert!(state.editing.is_none(), "read-only session does not edit");
    assert_eq!(state.inspect, Some(GridCoordinate::new(2, 2)));
    assert!(rt.find("grid-inspector").is_some(), "inspector mounted");
}

#[test]
fn double_clicking_a_date_column_opens_a_date_editor() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    select_and_reveal(&mut rt, 2, 9);
    let (x, y) = rt.find("active-cell").expect("selected date cell");
    double_click(&mut rt, x, y);

    let state = active_data_tab(&rt);
    let editor = state.editing.as_ref().expect("date editor open");
    assert_eq!((editor.row, editor.col), (2, 9));
    assert!(
        matches!(editor.kind, nullpunkt_app::data::CellEditorKind::Date(_)),
        "date column opens the DateField editor"
    );
    assert!(
        rt.find("cell-editor-2-9").is_some(),
        "date editor element mounted"
    );
    // The first date segment (year) has focus; stepping it changes the date
    // and Enter commits the serialized ISO value.
    assert_eq!(
        rt.presented_focus_key(),
        Some("cell-editor-2-9-year"),
        "date year segment focused"
    );
    press(&mut rt, Key::Up);
    press(&mut rt, Key::Enter);
    let key = nullpunkt_app::grid::cell_key(2, 9);
    wait_until_edit_settles(&mut rt, key);
    let state = active_data_tab(&rt);
    assert!(state.editing.is_none(), "date editor closed after Enter");
    assert_eq!(
        state.cell_overrides.get(&key),
        Some(&Some("2027-12-03".to_string())),
        "stepped date committed as ISO"
    );
}

#[test]
fn picking_a_day_from_the_date_calendar_updates_and_commits() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    select_and_reveal(&mut rt, 2, 9);
    let (x, y) = rt.find("active-cell").expect("selected date cell");
    double_click(&mut rt, x, y);
    assert!(
        !active_data_tab(&rt).editing_picker_open(),
        "picker starts closed"
    );

    rt.click("cell-editor-2-9-picker");
    rt.frame(DT);
    let day_key = "cell-editor-2-9-calendar-day-2026-12-15";
    assert!(
        rt.find(day_key).is_some(),
        "calendar popover mounted through the overlay host"
    );
    assert!(
        active_data_tab(&rt).editing_picker_open(),
        "calendar popover open"
    );

    rt.click(day_key);
    rt.frame(DT);
    rt.frame(DT);
    {
        let state = active_data_tab(&rt);
        assert!(
            state.editing.is_some(),
            "picking a day does not commit the edit yet"
        );
        assert!(
            !state
                .cell_overrides
                .contains_key(&nullpunkt_app::grid::cell_key(2, 9))
        );
        let editor = state.editing.as_ref().unwrap();
        match &editor.kind {
            nullpunkt_app::data::CellEditorKind::Date(date) => {
                assert_eq!(
                    date.value()
                        .map(|value| value.format(rune_kit::DateOrder::Ymd)),
                    Some("2026-12-15".to_string()),
                    "calendar pick updates the date field"
                );
                assert!(editor.dirty);
            }
            _ => panic!("expected date editor"),
        }
    }

    press(&mut rt, Key::Enter);
    let key = nullpunkt_app::grid::cell_key(2, 9);
    wait_until_edit_settles(&mut rt, key);
    let state = active_data_tab(&rt);
    assert!(state.editing.is_none());
    assert_eq!(
        state.cell_overrides.get(&key),
        Some(&Some("2026-12-15".to_string()))
    );
}

#[test]
fn f2_on_the_selected_editable_cell_starts_editing() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    focus_grid(&mut rt);
    press(&mut rt, Key::Function(2));
    let state = active_data_tab(&rt);
    let editor = state.editing.as_ref().expect("F2 opened the editor");
    assert_eq!((editor.row, editor.col), (2, 2));
    assert!(rt.find("cell-editor-2-2").is_some());
}

#[test]
fn clicking_a_non_focusable_toolbar_label_commits_the_edit() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    let (x, y) = rt.find("active-cell").expect("selected cell");
    double_click(&mut rt, x, y);
    assert!(active_data_tab(&rt).editing.is_some(), "editing started");
    type_text(&mut rt, "Toolbar");
    rt.click("data-table-name");
    rt.frame(DT);

    let key = nullpunkt_app::grid::cell_key(2, 2);
    wait_until_edit_settles(&mut rt, key);
    let state = active_data_tab(&rt);
    assert!(state.editing.is_none(), "click outside committed the edit");
    assert_eq!(
        state.cell_overrides.get(&key),
        Some(&Some("Toolbar".to_string()))
    );
}

#[test]
fn double_clicking_a_timestamp_column_opens_a_datetime_editor_with_offset() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    select_and_reveal(&mut rt, 2, 7);
    let (x, y) = rt.find("active-cell").expect("selected timestamp cell");
    double_click(&mut rt, x, y);

    let state = active_data_tab(&rt);
    let editor = state.editing.as_ref().expect("datetime editor open");
    assert_eq!((editor.row, editor.col), (2, 7));
    match &editor.kind {
        nullpunkt_app::data::CellEditorKind::DateTime(_, suffix) => {
            assert_eq!(suffix.as_deref(), Some("+00"));
        }
        _ => panic!("expected datetime editor"),
    }
    assert!(rt.find("cell-editor-2-7").is_some());
}

fn set_column_width(rt: &mut Runtime<AppState>, col: usize, width: f32) {
    rt.update(|s, _| {
        let tab_id = s.active_tab_id().expect("tab id").to_string();
        if let Some(state) = s.data_tabs.get_mut(&tab_id) {
            state.grid.set_column_width(format!("c{col}"), width);
        }
    });
    for _ in 0..10 {
        rt.frame(DT);
    }
}

fn assert_editor_text_never_under_picker(rt: &Runtime<AppState>, editor_key: &str) {
    let elements = rt.elements();
    let picker_key = format!("{editor_key}-picker");
    let picker = elements
        .iter()
        .find(|element| !element.exiting && element.key.as_deref() == Some(picker_key.as_str()))
        .expect("picker button mounted");
    let picker_left = picker.rect[0];
    assert!(
        picker.visible[2] > 0.0,
        "picker icon stays inside the cell bounds"
    );
    let mut saw_text = false;
    for element in elements {
        if element.exiting || element.role != "text" || element.text.is_none() {
            continue;
        }
        if !element.path.contains(editor_key) {
            continue;
        }
        if element.visible[2] <= 0.0 || element.visible[3] <= 0.0 {
            continue;
        }
        saw_text = true;
        let text_right = element.visible[0] + element.visible[2];
        assert!(
            text_right <= picker_left + 0.05,
            "editor text {:?} at {:.1}..{:.1} paints under the picker icon at {:.1}",
            element.text,
            element.visible[0],
            text_right,
            picker_left
        );
    }
    assert!(saw_text, "editor text present");
}

#[test]
fn date_and_datetime_icons_never_overlap_text_even_in_narrow_columns() {
    for (col, editor_key) in [(9usize, "cell-editor-2-9"), (7, "cell-editor-2-7")] {
        let mut rt = runtime(read_write_demo_data_state());
        rt.frame(0.0);
        rt.frame(DT);
        set_column_width(&mut rt, col, nullpunkt_app::grid::GRID_MIN_COLUMN_WIDTH);
        select_and_reveal(&mut rt, 2, col);
        let (x, y) = rt.find("active-cell").expect("selected cell");
        double_click(&mut rt, x, y);
        assert!(
            active_data_tab(&rt).editing.is_some(),
            "editor opens in narrow column {col}"
        );
        assert_editor_text_never_under_picker(&rt, editor_key);
        // The trailing picker still works at the minimum column width.
        rt.click(&format!("{editor_key}-picker"));
        rt.frame(DT);
        assert!(
            active_data_tab(&rt).editing_picker_open(),
            "picker opens from a narrow column"
        );
    }
}

#[test]
fn date_and_datetime_segments_are_compact() {
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    select_and_reveal(&mut rt, 2, 9);
    let (x, y) = rt.find("active-cell").expect("selected date cell");
    double_click(&mut rt, x, y);
    rt.frame(DT);
    let elements = rt.elements();
    let rect_of = |key: &str| {
        elements
            .iter()
            .find(|element| !element.exiting && element.key.as_deref() == Some(key))
            .map(|element| element.rect)
            .unwrap_or_else(|| panic!("missing {key}"))
    };
    let year = rect_of("cell-editor-2-9-year");
    let month = rect_of("cell-editor-2-9-month");
    let day = rect_of("cell-editor-2-9-day");
    assert!(
        month[0] - (year[0] + year[2]) <= 10.0,
        "year-month gap is compact: {} -> {}",
        year[0] + year[2],
        month[0]
    );
    assert!(
        day[0] - (month[0] + month[2]) <= 10.0,
        "month-day gap is compact"
    );

    press(&mut rt, Key::Escape);
    let mut rt = runtime(read_write_demo_data_state());
    rt.frame(0.0);
    rt.frame(DT);
    select_and_reveal(&mut rt, 2, 7);
    let (x, y) = rt.find("active-cell").expect("selected timestamp cell");
    double_click(&mut rt, x, y);
    rt.frame(DT);
    let elements = rt.elements();
    let rect_of = |key: &str| {
        elements
            .iter()
            .find(|element| !element.exiting && element.key.as_deref() == Some(key))
            .map(|element| element.rect)
            .unwrap_or_else(|| panic!("missing {key}"))
    };
    let month = rect_of("cell-editor-2-7-month");
    let day = rect_of("cell-editor-2-7-day");
    let hour = rect_of("cell-editor-2-7-hour");
    let minute = rect_of("cell-editor-2-7-minute");
    assert!(
        day[0] - (month[0] + month[2]) <= 10.0,
        "datetime date compact"
    );
    assert!(
        hour[0] - (day[0] + day[2]) <= 10.0,
        "single compact date/time gap: {:.1}",
        hour[0] - (day[0] + day[2])
    );
    assert!(
        minute[0] - (hour[0] + hour[2]) <= 10.0,
        "time colon is compact"
    );
}

#[test]
fn page_size_select_opens_listbox_and_applies_choice() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    assert_eq!(active_data_tab(&rt).page_size, 500);

    rt.click("data-page-size-select-trigger");
    rt.frame(DT);
    assert!(
        rt.find("data-page-size-select-content").is_some(),
        "page-size listbox content mounted"
    );
    let option = "data-page-size-select-option-100";
    assert!(rt.find(option).is_some(), "100 rows option mounted");

    rt.click(option);
    rt.frame(DT);
    assert_eq!(active_data_tab(&rt).page_size, 100);
}

fn assert_opened_query_tab(rt: &mut Runtime<AppState>, data_tab: &str) -> String {
    let session = test_support::demo_session_id();
    let before = rt.state.tabs.tabs(session).len();
    rt.click("data-open-query");
    for _ in 0..5 {
        rt.frame(DT);
    }
    let tabs = rt.state.tabs.tabs(session);
    assert_eq!(tabs.len(), before + 1, "one new tab in the same session");
    assert!(
        tabs.iter().any(|tab| tab.id == data_tab),
        "the data tab stays open"
    );
    let tab = rt.state.active_tab().expect("active tab");
    assert_eq!(tab.kind, TabKind::Sql);
    let number = tab.title.strip_prefix("Query ").expect("query title");
    assert!(number.parse::<u32>().is_ok(), "{:?}", tab.title);
    let sql = tab.sql.clone().expect("tab sql");
    let state = rt.state.sql_tab(&tab.id).expect("sql tab state");
    assert_eq!(state.edit.text, sql);
    assert!(!state.running);
    assert!(state.outcome.is_none());
    assert!(state.edit.focused, "editor focused");
    sql
}

#[test]
fn open_query_button_opens_the_filtered_and_sorted_view_in_a_sql_tab() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    let data_tab = rt.state.active_tab_id().expect("data tab").to_string();
    rt.click("data-filter");
    rt.frame(DT);
    type_text(&mut rt, "pending");
    press(&mut rt, Key::Enter);
    wait_until_idle_fetch(&mut rt);
    for _ in 0..2 {
        rt.click("c3");
        rt.frame(DT);
        wait_until_idle_fetch(&mut rt);
    }

    let sql = assert_opened_query_tab(&mut rt, &data_tab);
    for part in ["pending", "ORDER BY", "status", "DESC", "LIMIT 500"] {
        assert!(sql.contains(part), "missing {part}: {sql}");
    }
}

#[test]
fn open_query_on_the_next_page_includes_the_offset() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    let data_tab = rt.state.active_tab_id().expect("data tab").to_string();
    rt.click("data-next-page");
    rt.frame(DT);
    wait_until_idle_fetch(&mut rt);

    let sql = assert_opened_query_tab(&mut rt, &data_tab);
    assert!(sql.contains("OFFSET 500"), "{sql}");
}

fn grid_rect(rt: &Runtime<AppState>) -> [f32; 4] {
    rt.elements()
        .iter()
        .find(|e| e.key.as_deref() == Some("data-grid-wrap") && !e.exiting)
        .expect("grid")
        .rect
}

/// Strongest `(top, bottom)` edge fade on any text painted inside the grid.
fn grid_edge_fades(rt: &Runtime<AppState>) -> (f32, f32) {
    let [x, y, w, h] = grid_rect(rt);
    rt.instances()
        .iter()
        .filter(|i| i.params[1] == rune::render::KIND_GLYPH)
        .filter(|i| {
            let (cx, cy) = (i.rect[0] + i.rect[2] * 0.5, i.rect[1] + i.rect[3] * 0.5);
            cx >= x && cx <= x + w && cy >= y && cy <= y + h
        })
        .map(|i| rune::render::unpack_fade(i.fade).0)
        .fold((0.0, 0.0), |(top, bottom), fade| {
            (f32::max(top, fade[1]), f32::max(bottom, fade[3]))
        })
}

#[test]
fn grid_fades_only_the_edges_that_hide_more_rows() {
    let mut state = test_support::demo_data_state();
    // Keep the last loaded row the real end of the list.
    for tab in state.data_tabs.values_mut() {
        if let Some(page) = tab.page.as_mut() {
            page.has_more = false;
        }
    }
    let mut rt = runtime(state);
    for _ in 0..4 {
        rt.frame(DT);
    }
    let viewport = format!(
        "{}/viewport-scroll-area/viewport",
        active_data_tab(&rt).grid_key
    );
    let scroll_to = |rt: &mut Runtime<AppState>, y: f32| {
        let viewport = viewport.clone();
        rt.update(move |_, tx| tx.scroll_to_instant(viewport, 0.0, y));
        for _ in 0..4 {
            rt.frame(DT);
        }
    };

    scroll_to(&mut rt, 0.0);
    let (top, bottom) = grid_edge_fades(&rt);
    assert!(top == 0.0 && bottom > 0.0, "at the top: {top} / {bottom}");

    scroll_to(&mut rt, 1000.0);
    let (top, bottom) = grid_edge_fades(&rt);
    assert!(top > 0.0 && bottom > 0.0, "in between: {top} / {bottom}");

    scroll_to(&mut rt, 1.0e6);
    let (top, bottom) = grid_edge_fades(&rt);
    assert!(top > 0.0 && bottom == 0.0, "at the end: {top} / {bottom}");
}

#[test]
fn keyboard_selection_stops_clear_of_the_edge_fade() {
    let mut rt = runtime(test_support::demo_data_state());
    rt.frame(0.0);
    focus_grid(&mut rt);
    let active_cell = |rt: &Runtime<AppState>| {
        rt.elements()
            .iter()
            .find(|e| e.key.as_deref() == Some("active-cell") && !e.exiting)
            .expect("active cell")
            .rect
    };
    let [_, y, _, h] = grid_rect(&rt);
    let fade = nullpunkt_app::grid::GRID_ROW_HEIGHT;

    for _ in 0..60 {
        press(&mut rt, Key::Down);
    }
    for _ in 0..60 {
        rt.frame(DT);
    }
    let cell = active_cell(&rt);
    assert!(
        cell[1] + cell[3] <= y + h - fade + 1.0,
        "selection above the bottom fade: {cell:?}, grid ends at {}",
        y + h
    );

    for _ in 0..40 {
        press(&mut rt, Key::Up);
    }
    for _ in 0..60 {
        rt.frame(DT);
    }
    let cell = active_cell(&rt);
    let rows_top = y + nullpunkt_app::grid::GRID_HEADER_HEIGHT;
    assert!(
        cell[1] >= rows_top + fade - 1.0,
        "selection below the top fade: {cell:?}, rows start at {rows_top}"
    );
}

#[test]
fn toolbar_groups_do_not_overlap_at_minimum_and_default_window_sizes() {
    for size in [(900.0, 560.0), SIZE] {
        let state = test_support::demo_data_state();
        let mut rt = nullpunkt_app::build_app_with(move || state)
            .headless_runtime(size, Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(DT);
        let elements = rt.elements();
        let rect = |key: &str| {
            elements
                .iter()
                .find(|e| !e.exiting && e.key.as_deref() == Some(key))
                .map(|e| e.rect)
                .unwrap_or_else(|| panic!("missing {key}"))
        };
        let assert_in_order = |keys: &[&str]| {
            for pair in keys.windows(2) {
                let (a, b) = (rect(pair[0]), rect(pair[1]));
                assert!(
                    a[0] + a[2] <= b[0] + 0.5,
                    "{size:?}: {} {a:?} overlaps {} {b:?}",
                    pair[0],
                    pair[1]
                );
            }
        };
        assert_in_order(&[
            "data-toolbar-left",
            "data-toolbar-info",
            "data-toolbar-right",
        ]);
        assert_in_order(&["data-table-name", "data-filter"]);
        assert_in_order(&[
            "data-prev-page",
            "data-next-page",
            "data-page-size",
            "data-refresh",
            "data-open-query",
            "data-export-button",
        ]);
        let (left, filter) = (rect("data-toolbar-left"), rect("data-filter"));
        assert!(filter[0] + filter[2] <= left[0] + left[2] + 0.5);
        assert!(filter[2] >= 100.0 - 0.5, "{size:?}: filter {filter:?}");
        // The info texts are clipped to their group.
        let info = rect("data-toolbar-info");
        for element in &elements {
            let key = element.key.as_deref();
            if key == Some("data-range-label") || key == Some("data-row-estimate") {
                let [x, _, w, _] = element.visible;
                assert!(w <= 0.0 || x + w <= info[0] + info[2] + 0.5, "{size:?}");
            }
        }
        let (bar, export) = (rect("data-toolbar"), rect("data-export-button"));
        assert!(
            export[0] + export[2] <= bar[0] + bar[2] + 0.5,
            "{size:?}: export {export:?} ends outside {bar:?}"
        );
    }
}
