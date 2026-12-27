//! Headless tests for Phase 6b: multi-session sidebar, filter highlight,
//! double-click Data, focus ping, backup log follow, panic recovery and the
//! MCP activity refresh loading state.

#![forbid(unsafe_code)]

use std::time::Duration;

use app_core::dto::BackupEvent;
use nullpunkt_app::backup::{JobKind, JobPhase};
use nullpunkt_app::settings::SettingsSection;
use nullpunkt_app::state::AppState;
use nullpunkt_app::tabs::TabKind;
use nullpunkt_app::test_support;
use rune::{Cx, El, Env, Key, KeyEvent, Runtime};
use uuid::Uuid;

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

fn runtime(state: AppState) -> Runtime<AppState> {
    nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0))
}

fn settle(rt: &mut Runtime<AppState>, frames: usize) {
    for _ in 0..frames {
        rt.frame(DT);
    }
}

fn all_texts(rt: &Runtime<AppState>) -> Vec<String> {
    rt.elements().into_iter().filter_map(|e| e.text).collect()
}

/// Text of a sidebar row detail element (`detail-rows` / `detail-size`) inside `row_key`.
fn detail_text(rt: &Runtime<AppState>, row_key: &str, detail_key: &str) -> Option<String> {
    rt.elements().into_iter().find_map(|element| {
        (element.key.as_deref() == Some(detail_key) && element.path.contains(row_key))
            .then_some(element.text)
            .flatten()
    })
}

fn local_row(schema: &str, name: &str) -> String {
    format!("table-{}-{schema}.{name}", test_support::demo_session_id())
}

fn staging_row(schema: &str, name: &str) -> String {
    format!(
        "table-{}-{schema}.{name}",
        test_support::demo_staging_session_id()
    )
}

#[test]
fn two_sessions_render_own_sections_and_collapse_independently() {
    let mut rt = runtime(test_support::demo_two_sessions_state());
    rt.frame(0.0);

    // Two session headers and both session explorers are rendered.
    let local_header = format!("session-header-{}", test_support::demo_session_id());
    let staging_header = format!("session-header-{}", test_support::demo_staging_session_id());
    assert!(rt.find(&local_header).is_some(), "local section header");
    assert!(rt.find(&staging_header).is_some(), "staging section header");
    assert!(rt.find(&local_row("public", "users")).is_some());
    assert!(rt.find(&staging_row("public", "invoices")).is_some());
    assert!(
        rt.find(&format!("table-filter-{}", test_support::demo_session_id()))
            .is_some()
    );
    assert!(
        rt.find(&format!(
            "table-filter-{}",
            test_support::demo_staging_session_id()
        ))
        .is_some()
    );

    // Collapse staging: its tables disappear, local stays open.
    rt.click(&format!(
        "session-toggle-{}",
        test_support::demo_staging_session_id()
    ));
    rt.frame(DT);
    assert!(
        !rt.state
            .explorer(test_support::demo_staging_session_id())
            .unwrap()
            .expanded
    );
    assert!(rt.find(&staging_row("public", "invoices")).is_none());
    assert!(rt.find(&local_row("public", "users")).is_some());
    assert!(rt.find(&staging_header).is_some());

    // Expand staging again: its tables return.
    rt.click(&format!(
        "session-toggle-{}",
        test_support::demo_staging_session_id()
    ));
    rt.frame(DT);
    assert!(rt.find(&staging_row("public", "invoices")).is_some());
}

#[test]
fn sidebar_row_count_and_size_toggles_are_independent() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    let users = local_row("public", "users");
    let orders = local_row("public", "orders");
    let view = local_row("public", "active_orders");

    // Defaults: row estimates on, table sizes off.
    assert!(rt.state.prefs.sidebar_show_rows);
    assert!(!rt.state.prefs.sidebar_show_size);
    assert_eq!(
        detail_text(&rt, &users, "detail-rows").as_deref(),
        Some("12.8k")
    );
    assert_eq!(detail_text(&rt, &users, "detail-size"), None);
    assert_eq!(
        detail_text(&rt, &view, "detail-rows").as_deref(),
        Some("1.2k")
    );
    assert_eq!(detail_text(&rt, &view, "detail-size"), None);

    // Size on, rows off: only the size text appears (views have no size).
    rt.update(|s, _tx| {
        s.prefs.sidebar_show_rows = false;
        s.prefs.sidebar_show_size = true;
    });
    rt.frame(DT);
    assert_eq!(detail_text(&rt, &users, "detail-rows"), None);
    assert_eq!(
        detail_text(&rt, &users, "detail-size").as_deref(),
        Some("24 KB")
    );
    assert_eq!(detail_text(&rt, &orders, "detail-rows"), None);
    assert_eq!(
        detail_text(&rt, &orders, "detail-size").as_deref(),
        Some("1.5 MB")
    );
    assert_eq!(detail_text(&rt, &view, "detail-rows"), None);
    assert_eq!(detail_text(&rt, &view, "detail-size"), None);

    // Both on: rows come first, then size.
    rt.update(|s, _tx| s.prefs.sidebar_show_rows = true);
    rt.frame(DT);
    assert_eq!(
        detail_text(&rt, &users, "detail-rows").as_deref(),
        Some("12.8k")
    );
    assert_eq!(
        detail_text(&rt, &users, "detail-size").as_deref(),
        Some("24 KB")
    );
    assert_eq!(
        detail_text(&rt, &orders, "detail-rows").as_deref(),
        Some("48.2k")
    );
    assert_eq!(
        detail_text(&rt, &orders, "detail-size").as_deref(),
        Some("1.5 MB")
    );

    // Neither on: no detail text at all.
    rt.update(|s, _tx| {
        s.prefs.sidebar_show_rows = false;
        s.prefs.sidebar_show_size = false;
    });
    rt.frame(DT);
    assert_eq!(detail_text(&rt, &users, "detail-rows"), None);
    assert_eq!(detail_text(&rt, &users, "detail-size"), None);
    assert_eq!(detail_text(&rt, &orders, "detail-rows"), None);
    assert_eq!(detail_text(&rt, &orders, "detail-size"), None);
}

#[test]
fn sidebar_filter_highlights_matches_and_narrows_rows() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    let filter_key = format!("table-filter-{}", test_support::demo_session_id());
    rt.click(&filter_key);
    rt.frame(DT);
    for ch in "order".chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(DT);
    }
    assert_eq!(rt.state.explorer.filter.text, "order");
    assert_eq!(rt.state.explorer.visible_rows().len(), 3);
    assert!(rt.find(&local_row("public", "orders")).is_some());
    assert!(rt.find(&local_row("public", "order_items")).is_some());
    assert!(rt.find(&local_row("public", "active_orders")).is_some());
    assert!(rt.find(&local_row("public", "users")).is_none());

    // The rows render the full table name (with the match painted as a span);
    // the highlight range itself is verified on the model.
    assert_eq!(
        nullpunkt_app::explorer::highlight_range("order_items", "order"),
        Some((0, 5))
    );
    assert_eq!(
        nullpunkt_app::explorer::highlight_range("active_orders", "order"),
        Some((7, 12))
    );
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|text| text == "order_items"));
    assert!(texts.iter().any(|text| text == "active_orders"));
    assert!(texts.iter().any(|text| text == "3/7"));
}

#[test]
fn double_click_on_table_row_opens_data_tab_and_activates_its_session() {
    let mut rt = runtime(test_support::demo_two_sessions_state());
    rt.frame(0.0);
    let row_key = staging_row("public", "invoices");
    let (x, y) = rt.find(&row_key).expect("staging invoices row");
    // Two clicks inside the double-press interval.
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.05);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(DT);
    settle(&mut rt, 3);

    assert_eq!(
        rt.state.active_session_id(),
        Some(test_support::demo_staging_session_id()),
        "double-clicked section becomes active"
    );
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.kind),
        Some(TabKind::Data),
        "double-click opens the Data tab"
    );
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.title.as_str()),
        Some("public.invoices")
    );
    assert!(rt.find("data-tab").is_some());
}

thread_local! {
    static SIDEBAR_VIEW_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn counted_sidebar_view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    SIDEBAR_VIEW_BUILDS.with(|count| count.set(count.get() + 1));
    nullpunkt_app::view(s, cx)
}

#[test]
fn sidebar_scrolling_is_virtualized_and_does_not_rebuild_the_view() {
    let mut state = test_support::demo_state();
    let tables: Vec<db_core::TableInfo> = (0..500)
        .map(|index| db_core::TableInfo {
            schema: "public".into(),
            name: format!("table_{index:03}"),
            kind: db_core::TableKind::Table,
            estimated_rows: Some(index as i64 * 10),
            size_bytes: Some(index as i64 * 1_024),
            comment: None,
        })
        .collect();
    state.explorer.set_tables(tables);
    SIDEBAR_VIEW_BUILDS.with(|count| count.set(0));
    let mut rt = Runtime::new(state, counted_sidebar_view, SIZE, Env::new(true, 1.0));
    rt.frame(0.0);
    settle(&mut rt, 4);
    let before = SIDEBAR_VIEW_BUILDS.with(|count| count.get());
    assert!(rt.find(&local_row("public", "table_000")).is_some());
    for _ in 0..12 {
        rt.wheel(140.0, 500.0, -160.0);
        rt.frame(DT);
    }
    let after = SIDEBAR_VIEW_BUILDS.with(|count| count.get());
    assert_eq!(after, before, "sidebar scroll must not rebuild the view");
}

#[test]
fn focusing_a_section_activates_it_and_arrows_cross_sections() {
    let mut rt = runtime(test_support::demo_two_sessions_state());
    rt.frame(0.0);

    // Focusing the second section's filter makes staging active (its filter
    // key stays stable across activation so focus is preserved).
    let staging_filter = format!("table-filter-{}", test_support::demo_staging_session_id());
    rt.click(&staging_filter);
    rt.frame(DT);
    assert_eq!(
        rt.state.active_session_id(),
        Some(test_support::demo_staging_session_id())
    );
    assert_eq!(rt.state.active_tab(), None);

    // Back to local: focus its last table and press Down to cross into staging.
    let local_header = format!("session-header-{}", test_support::demo_session_id());
    rt.click(&local_header);
    rt.frame(DT);
    assert_eq!(
        rt.state.active_session_id(),
        Some(test_support::demo_session_id())
    );
    let last_local = local_row("public", "monthly_revenue");
    rt.update(|s, tx| {
        s.explorer.selected_table_key = Some("public.monthly_revenue".into());
        tx.focus(&last_local, true);
    });
    rt.frame(DT);
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(DT);
    assert_eq!(
        rt.state.active_session_id(),
        Some(test_support::demo_staging_session_id()),
        "Down at the end of a section crosses to the next session"
    );
    assert_eq!(
        rt.state
            .explorer(test_support::demo_staging_session_id())
            .and_then(|explorer| explorer.selected_table_key.clone()),
        Some("public.customers".into())
    );
}

#[test]
fn window_focus_pings_the_active_session() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.state.ping_pending = false;
    rt.window_focus(false);
    rt.frame(DT);
    assert!(!rt.state.ping_pending);
    rt.window_focus(true);
    assert!(
        rt.state.ping_pending,
        "focus triggers session_ping like the periodic ping"
    );
}

#[test]
fn latency_ping_settles_without_continuous_commits() {
    let mut rt = runtime(test_support::demo_state());
    rt.check_live_only(false);
    rt.frame(0.0);
    settle(&mut rt, 3);

    // A ping (here triggered by window focus, like the periodic ping) lands and
    // updates the latency dot/text once.
    rt.window_focus(true);
    assert!(rt.state.ping_pending, "focus ping started");

    // The demo session is not in the core, so the ping result (an error) lands
    // quickly.
    for _ in 0..400 {
        if !rt.state.ping_pending {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
        rt.frame(DT);
    }
    assert!(!rt.state.ping_pending, "ping result landed");
    settle(&mut rt, 4);
    let commits = rt.stats.commits;
    for _ in 0..30 {
        rt.frame(DT);
    }
    assert_eq!(
        rt.stats.commits, commits,
        "idle frames after a latency ping must not keep redrawing"
    );
}

fn backup_running_state(lines: usize) -> AppState {
    let mut s = test_support::demo_state();
    s.backup.tools_status = Some(test_support::demo_tools_status());
    s.backup.tools_loading = false;
    s.backup.phase = JobPhase::Running {
        kind: JobKind::Backup,
        picked: app_core::dto::PickedFile {
            token: Uuid::from_u128(0x9999),
            file_name: "nullpunkt.dump".into(),
            format: app_core::dto::BackupFormat::Custom,
            size_bytes: None,
            compressed: false,
        },
    };
    s.backup.tab = nullpunkt_app::backup::BackupDialogTab::Backup;
    s.backup.log_open = true;
    s.backup.logs = (0..lines)
        .map(|index| format!("log line {index}"))
        .collect();
    s.dialogs.open(nullpunkt_app::state::DialogId::Backup);
    s
}

fn mounted_log_lines(rt: &Runtime<AppState>) -> Vec<usize> {
    rt.elements()
        .into_iter()
        .filter_map(|element| element.key)
        .filter_map(|key| key.strip_prefix("backup-log-line-")?.parse::<usize>().ok())
        .collect()
}

#[test]
fn backup_log_follows_new_lines_until_the_user_scrolls_up() {
    let mut rt = runtime(backup_running_state(80));
    rt.frame(0.0);
    settle(&mut rt, 4);

    // Bottom follows on open: the last line is mounted.
    let lines = mounted_log_lines(&rt);
    assert!(!lines.is_empty(), "log rows mounted");
    assert_eq!(lines.iter().copied().max(), Some(79));
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|line| line == "log line 79"));

    // New lines keep following while pinned to the bottom.
    rt.state.backup_bridge.push(BackupEvent::Log {
        line: "log line 80".into(),
    });
    rt.frame(DT);
    settle(&mut rt, 2);
    assert_eq!(
        mounted_log_lines(&rt).iter().copied().max(),
        Some(80),
        "new line is followed at the bottom"
    );

    // Scroll up: bottom-following detaches.
    let (log_x, log_y) = rt.find("backup-log").expect("log viewport");
    let _ = log_y;
    for _ in 0..8 {
        rt.wheel(log_x, 350.0, 180.0);
        rt.frame(DT);
    }
    settle(&mut rt, 4);
    let after_scroll = mounted_log_lines(&rt);
    let top_before = after_scroll.iter().copied().min();
    assert!(top_before.is_some());
    assert!(
        !after_scroll.contains(&80),
        "scrolling up moves the window off the last line"
    );
    let max_before = after_scroll.iter().copied().max().unwrap();

    // A new line must not yank the viewport back to the bottom.
    rt.state.backup_bridge.push(BackupEvent::Log {
        line: "log line 81".into(),
    });
    rt.frame(DT);
    settle(&mut rt, 2);
    let after_append = mounted_log_lines(&rt);
    assert!(
        !after_append.contains(&81),
        "append while scrolled up does not follow to the bottom"
    );
    assert_eq!(
        after_append.iter().copied().min(),
        top_before,
        "the scrolled-up reading position is preserved"
    );
    assert!(after_append.iter().copied().max().unwrap() <= max_before + 2);
}

#[test]
fn panic_in_view_shows_fatal_panel_and_writes_crash_log() {
    let mut state = test_support::demo_state();
    state.test_view_panic = Some("boom from view".into());
    let config_dir = state.config_dir.clone();
    let mut rt = runtime(state);
    rt.frame(0.0);

    assert!(rt.find("fatal-error").is_some(), "fatal error panel shown");
    assert!(rt.find("fatal-error-title").is_some());
    assert!(rt.find("fatal-error-message").is_some());
    assert!(rt.find("fatal-reload").is_some());
    assert!(rt.find("shell").is_none());
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("Nullpunkt hit an unexpected error"))
    );
    assert!(texts.iter().any(|text| text.contains("boom from view")));
    let crash = std::fs::read_to_string(config_dir.join("crash.log"))
        .expect("crash.log written next to config");
    assert!(crash.contains("boom from view"), "crash log: {crash}");
    assert!(crash.contains("[ui:view]"), "crash log: {crash}");

    // Reload clears the failed state and returns to the shell.
    rt.update(|s, _| s.test_view_panic = None);
    rt.click("fatal-reload");
    rt.frame(DT);
    assert!(rt.find("fatal-error").is_none());
    assert!(rt.find("shell").is_some());
}

#[test]
fn mcp_activity_refresh_shows_loading_state_and_delivers_activity() {
    let mut state = test_support::demo_state();
    state.settings.section = SettingsSection::Mcp;
    state.dialogs.open(nullpunkt_app::state::DialogId::Settings);
    let mut rt = runtime(state);
    rt.frame(0.0);

    // Loading state is visible while the refresh is in flight.
    rt.update(|s, _| s.settings.mcp_activity_loading = true);
    rt.frame(DT);
    assert!(rt.find("settings-mcp-refreshing").is_some());
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|text| text == "Refreshing…"));

    // Finishing the request updates the list and clears the spinner.
    rt.state.settings.mcp_activity_loading = false;
    rt.update(|s, _| {
        s.mcp.record_activity(
            "run_read_only_query",
            Some("local".into()),
            Some("SELECT 1".into()),
            true,
            None,
        );
    });
    rt.update(|_, tx| tx.scroll_into_view("settings-mcp-refresh"));
    rt.frame(DT);
    rt.click("settings-mcp-refresh");
    rt.frame(DT);
    for _ in 0..80 {
        rt.frame(DT);
        if !rt.state.settings.mcp_activity_loading {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    rt.frame(DT);
    assert!(!rt.state.settings.mcp_activity_loading);
    assert!(
        rt.state
            .mcp_ui
            .activity
            .iter()
            .any(|entry| entry.sql.as_deref() == Some("SELECT 1"))
    );
    assert!(rt.find("settings-mcp-refresh").is_some());
}
