//! Headless shell tests driving the real Rune app off-screen with
//! `App::headless_runtime` (global hotkeys, dialogs and async slot polling wired
//! exactly as in the windowed app).

#![forbid(unsafe_code)]

use db_core::TabColor;
use nullpunkt_app::manager::SshAuthKind;
use nullpunkt_app::state::{AppState, DialogId};
use nullpunkt_app::tabs::TabKind;
use nullpunkt_app::test_support;
use nullpunkt_app::theme::ThemeMode;
use nullpunkt_app::tokens::tab_color_style;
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

fn type_text(rt: &mut Runtime<AppState>, text: &str) {
    for ch in text.chars() {
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(DT);
    }
}

fn table_row(schema: &str, name: &str) -> String {
    format!("table-{}-{schema}.{name}", test_support::demo_session_id())
}

fn table_filter() -> String {
    format!("table-filter-{}", test_support::demo_session_id())
}

#[test]
fn shell_renders_chrome_sidebar_panel_and_statusbar() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);

    // Window chrome: custom titlebar with leading actions and the document strip.
    assert!(rt.find("titlebar").is_some(), "titlebar band");
    assert!(
        rt.find("titlebar-leading").is_some(),
        "titlebar leading actions"
    );
    assert!(rt.find("toggle-sidebar").is_some(), "sidebar toggle");
    assert!(rt.find("open-connections").is_some(), "connections button");
    assert!(rt.find("open-palette").is_some(), "palette button");
    assert!(rt.find("doc-tabs").is_some(), "tab strip");
    assert!(rt.find("new-tab").is_some(), "+ new SQL tab button");

    // Left sidebar in the chrome with connection/schema/filter and virtual rows.
    assert!(rt.find("sidebar-pane").is_some(), "sidebar pane");
    assert!(
        rt.find("manage-connections").is_some(),
        "connections menu trigger"
    );
    assert!(
        rt.find("connection-select-trigger").is_none(),
        "connection selector removed"
    );
    assert!(rt.find(&table_filter()).is_some(), "table filter input");
    assert!(
        rt.find(&table_row("public", "users")).is_some(),
        "users row"
    );
    assert!(
        rt.find(&table_row("public", "orders")).is_some(),
        "orders row"
    );
    assert!(
        rt.find(&table_row("public", "monthly_revenue")).is_some(),
        "materialized view row"
    );

    // Inset content panel shows the Welcome tab when no document tab is open.
    assert!(rt.find("panel").is_some(), "content panel");
    assert!(rt.find("welcome-view").is_some(), "welcome view");
    assert!(
        rt.find("shortcut-table").is_some(),
        "welcome shortcut table"
    );
    assert!(
        rt.find("welcome-new-sql").is_some(),
        "welcome new SQL action"
    );
    assert!(
        rt.find("welcome-version").is_some(),
        "welcome version/update status"
    );

    // Status bar at the bottom of the chrome.
    assert!(rt.find("statusbar").is_some(), "status bar");
    assert!(rt.find("statusbar-session").is_some(), "session info");
    assert!(rt.find("statusbar-access").is_some(), "access mode badge");
    assert!(rt.find("statusbar-settings").is_some(), "settings gear");
    assert!(rt.find("statusbar-theme").is_some(), "theme toggle");

    // Theme toggle cycles System -> Dark -> Light and persists in ui.json.
    rt.click("statusbar-theme");
    rt.frame(DT);
    assert_eq!(rt.state.prefs.theme, nullpunkt_app::theme::ThemeMode::Dark);
    rt.click("statusbar-theme");
    rt.frame(DT);
    assert_eq!(rt.state.prefs.theme, nullpunkt_app::theme::ThemeMode::Light);
    rt.click("statusbar-theme");
    rt.frame(DT);
    assert_eq!(
        rt.state.prefs.theme,
        nullpunkt_app::theme::ThemeMode::System
    );
}

#[test]
fn mod_k_opens_command_palette_and_escape_closes_it() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    assert!(rt.find("palette-body").is_none(), "palette starts closed");

    rt.key(command('k'));
    rt.frame(DT);
    assert!(rt.find("palette-body").is_some(), "Mod+K opens the palette");
    assert!(
        rt.find("palette-search-field").is_some(),
        "palette search input"
    );

    // Escape closes the palette (top-most dialog on the stack).
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(
        rt.find("palette-body").is_none(),
        "Escape closes the palette"
    );

    // Mod+K toggles: open again, then close with Mod+K.
    rt.key(command('k'));
    rt.frame(DT);
    assert!(rt.find("palette-body").is_some());
    rt.key(command('k'));
    rt.frame(DT);
    assert!(
        rt.find("palette-body").is_none(),
        "Mod+K toggles the palette closed"
    );
}

#[test]
fn sidebar_filter_narrows_the_virtual_table_list() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    assert!(rt.find(&table_row("public", "users")).is_some());
    assert!(rt.find(&table_row("public", "orders")).is_some());
    assert!(rt.find(&table_row("public", "monthly_revenue")).is_some());

    // Type into the filter field: only "users" matches.
    rt.click(&table_filter());
    rt.frame(DT);
    type_text(&mut rt, "users");

    assert_eq!(rt.state.explorer.filter.text, "users");
    assert_eq!(rt.state.explorer.visible_rows().len(), 1);
    assert!(
        rt.find(&table_row("public", "users")).is_some(),
        "matching row remains"
    );
    assert!(
        rt.find(&table_row("public", "orders")).is_none(),
        "non-matching row is filtered out"
    );
    assert!(
        rt.find(&table_row("public", "monthly_revenue")).is_none(),
        "non-matching view is filtered out"
    );

    // Clearing the filter restores the full list.
    rt.update(|s, _tx| s.explorer.clear_filter());
    rt.frame(DT);
    assert!(rt.find(&table_row("public", "orders")).is_some());
    assert!(rt.find(&table_row("public", "monthly_revenue")).is_some());
}

#[test]
fn palette_query_filters_commands_and_enter_runs_a_command() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.key(command('k'));
    rt.frame(DT);
    type_text(&mut rt, "new sql");
    assert!(rt.find("palette-body").is_some());
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(DT);
    // Runs "New SQL tab" and closes the palette.
    assert!(
        rt.find("palette-body").is_none(),
        "palette closes after running"
    );
    assert_eq!(rt.state.active_tabs().len(), 1);
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.kind),
        Some(TabKind::Sql)
    );
}

#[test]
fn escape_closes_settings_dialog_top_most() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("statusbar-settings");
    rt.frame(DT);
    assert!(
        rt.find("settings-body").is_some(),
        "gear opens settings stub"
    );
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(rt.find("settings-body").is_none(), "Escape closes settings");
}

#[test]
fn enter_opens_data_shift_enter_opens_structure_and_hotkeys_drive_tabs() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);

    rt.update(|s, tx| {
        s.explorer.selected_table_key = Some("public.orders".into());
        tx.focus(table_row("public", "orders"), true);
    });
    rt.frame(DT);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(DT);
    assert_eq!(rt.state.active_tabs().len(), 1);
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.kind),
        Some(TabKind::Data)
    );
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.title.as_str()),
        Some("public.orders")
    );
    assert!(rt.find("data-tab").is_some(), "Data tab view");

    // Shift+Enter opens the Structure tab for the selected table.
    rt.update(|_s, tx| tx.focus(table_row("public", "orders"), true));
    rt.frame(DT);
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            shift: true,
            ..Mods::default()
        },
    });
    rt.frame(DT);
    assert_eq!(rt.state.active_tabs().len(), 2);
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.kind),
        Some(TabKind::Structure)
    );

    // Mod+W closes the active tab, Mod+T opens a SQL tab.
    rt.key(command('w'));
    rt.frame(DT);
    assert_eq!(rt.state.active_tabs().len(), 1);
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.kind),
        Some(TabKind::Data)
    );
    rt.key(command('t'));
    rt.frame(DT);
    assert_eq!(rt.state.active_tabs().len(), 2);
    assert_eq!(
        rt.state.active_tab().map(|tab| tab.kind),
        Some(TabKind::Sql)
    );
    // Ctrl+Tab cycles to the previous/next tab.
    let before = rt.state.active_tab().map(|tab| tab.id.clone());
    rt.key(KeyEvent {
        key: Key::Tab,
        mods: Mods {
            ctrl: true,
            ..Mods::default()
        },
    });
    rt.frame(DT);
    assert_ne!(rt.state.active_tab().map(|tab| tab.id.clone()), before);
}

#[test]
fn connection_manager_opens_from_hotkey_sidebar_plus_and_welcome() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);

    // Mod+Shift+C opens the manager on the active session's profile.
    rt.key(KeyEvent {
        key: Key::Command('c'),
        mods: Mods {
            cmd: true,
            shift: true,
            ..Mods::default()
        },
    });
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
    assert!(rt.find("manager-body").is_some(), "manager dialog body");
    assert!(rt.find("pf-name").is_some(), "profile form");
    assert!(rt.find("pf-tab-label").is_some(), "tab label field");
    assert!(rt.find("pf-tab-color").is_some(), "tab color field");
    assert!(rt.find("manager-profile-list").is_some(), "profile list");
    assert_eq!(
        rt.state.manager.selected_id,
        Some(rt.state.conn.profiles[0].id)
    );

    // Escape closes a clean manager.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::ConnectionManager));
    assert!(!rt.state.dialogs.is_open());

    // The sidebar "+" menu lists saved connections that are not open yet and
    // opens the manager on a new profile.
    rt.click("manage-connections");
    rt.frame(DT);
    let staging = format!(
        "connect-profile-{}",
        test_support::demo_staging_profile_id()
    );
    assert!(
        rt.find(&staging).is_some(),
        "unconnected saved profile in connections menu"
    );
    assert!(
        rt.find(&format!("connect-profile-{}", rt.state.conn.profiles[0].id))
            .is_none(),
        "already connected profile not listed"
    );
    rt.click("connections-new");
    rt.frame(DT);
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
    assert!(rt.state.manager.draft.is_new());
    assert!(rt.state.manager.draft.name.text.is_empty());
    assert!(rt.find("pf-name").is_some());
    // An untouched new draft closes immediately on Escape.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(!rt.state.dialogs.is_open());
    assert!(rt.find("confirm-discard-body").is_none());

    // Welcome's Connections button also opens on a new profile.
    rt.click("welcome-connections");
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
    assert!(rt.state.manager.draft.is_new());
}

#[test]
fn connection_manager_delete_is_leftmost_and_asks_for_confirmation() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("open-connections");
    rt.frame(DT);
    let profiles = rt.state.conn.profiles.len();

    let delete = rt.find("pf-delete").expect("delete button");
    for other in ["pf-test", "pf-save", "pf-connect"] {
        let other_at = rt.find(other).expect("footer button");
        assert!(delete.0 < other_at.0, "Delete sits left of {other}");
    }

    // Delete only asks; Cancel keeps the profile.
    rt.click("pf-delete");
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::ConfirmDelete));
    assert!(rt.find("confirm-delete-body").is_some());
    assert!(rt.find("confirm-delete-confirm").is_some());
    assert!(rt.state.manager.busy.is_none(), "nothing deleted yet");
    rt.click("confirm-delete-cancel");
    rt.frame(DT);
    assert!(rt.find("confirm-delete-body").is_none());
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
    assert_eq!(rt.state.conn.profiles.len(), profiles);

    // A new, unsaved draft has nothing to delete.
    rt.click("manager-new");
    rt.frame(DT);
    assert!(rt.find("pf-delete").is_none());
}

#[test]
fn connection_manager_confirms_before_closing_with_unsaved_changes() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("open-connections");
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));

    // Edit the name field.
    rt.click("pf-name");
    rt.frame(DT);
    type_text(&mut rt, "x");
    assert_ne!(rt.state.manager.draft.name.text, "local");
    assert!(rt.state.manager.draft.dirty());

    // Escape prompts instead of closing the manager.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::ConfirmDiscard));
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
    assert!(rt.find("confirm-discard-body").is_some());

    // Escape closes only the confirmation dialog, not the manager.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::ConfirmDiscard));
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
    assert!(rt.find("confirm-discard-body").is_none());

    // The dialog close button prompts again; Keep editing leaves it open.
    rt.click("close");
    rt.frame(DT);
    assert!(rt.find("confirm-discard-body").is_some());
    rt.click("confirm-keep-editing");
    rt.frame(DT);
    assert!(rt.find("confirm-discard-body").is_none());
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));

    // Discard closes the manager.
    rt.click("close");
    rt.frame(DT);
    rt.click("confirm-discard");
    rt.frame(DT);
    assert!(!rt.state.dialogs.is_open());
    assert!(rt.find("manager-body").is_none());
}

#[test]
fn connection_manager_prompts_after_editing_a_new_draft_and_ssh_fields() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("open-connections");
    rt.frame(DT);
    rt.click("manager-new");
    rt.frame(DT);
    assert!(rt.state.manager.draft.is_new());
    assert!(!rt.state.manager.draft.dirty());
    rt.click("pf-name");
    rt.frame(DT);
    type_text(&mut rt, "Draft DB");
    assert!(rt.state.manager.draft.dirty());

    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(rt.find("confirm-discard-body").is_some());
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::ConfirmDiscard));

    // Editing SSH tunnel fields also marks the form dirty.
    rt.click("manager-new");
    rt.frame(DT);
    rt.update(|s, _tx| {
        s.manager.draft.ssh_enabled = true;
        s.manager.draft.ssh_host.replace_text("jump.example.test");
    });
    rt.frame(DT);
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(DT);
    assert!(rt.find("confirm-discard-body").is_some());
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
}

#[test]
fn connection_manager_read_write_switch_confirms_before_enabling_writes() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("open-connections");
    rt.frame(DT);
    assert!(rt.state.manager.draft.read_only);
    rt.click("pf-allow-writes");
    rt.frame(DT);
    assert!(rt.find("confirm-writes-body").is_some());
    assert!(rt.state.manager.draft.read_only);
    rt.click("confirm-writes-cancel");
    rt.frame(DT);
    assert!(rt.find("confirm-writes-body").is_none());
    assert!(rt.state.manager.draft.read_only);

    rt.click("pf-allow-writes");
    rt.frame(DT);
    rt.click("confirm-writes-allow");
    rt.frame(DT);
    assert!(rt.find("confirm-writes-body").is_none());
    assert!(!rt.state.manager.draft.read_only);
    assert!(rt.state.manager.draft.dirty());
}

#[test]
fn connection_manager_ssh_fields_toggle_with_the_tunnel_and_auth_method() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("open-connections");
    rt.frame(DT);
    assert!(rt.find("pf-ssh-host").is_none());
    assert!(rt.find("pf-ssh-key-path").is_none());

    rt.update(|s, _tx| s.manager.draft.ssh_enabled = true);
    rt.frame(DT);
    assert!(rt.find("pf-ssh-host").is_some());
    assert!(rt.find("pf-ssh-port").is_some());
    assert!(rt.find("pf-ssh-user").is_some());
    assert!(rt.find("pf-ssh-auth-password").is_some());
    assert!(rt.find("pf-ssh-auth-privateKey").is_some());
    assert!(rt.find("pf-ssh-secret").is_some());

    // A private key is the default; the password is opt-in.
    assert_eq!(rt.state.manager.draft.ssh_auth, SshAuthKind::PrivateKey);
    assert!(rt.find("pf-ssh-key-path").is_some());
    // Scroll the form until the radio button is visible.
    rt.wheel(760.0, 420.0, -400.0);
    rt.frame(DT);
    rt.click("pf-ssh-auth-password");
    rt.frame(DT);
    assert_eq!(rt.state.manager.draft.ssh_auth, SshAuthKind::Password);
    assert!(rt.find("pf-ssh-key-path").is_none());

    rt.update(|s, _tx| s.manager.draft.ssh_auth = SshAuthKind::PrivateKey);
    rt.frame(DT);
    assert!(rt.find("pf-ssh-key-path").is_some());
    assert!(
        rt.elements()
            .into_iter()
            .filter_map(|e| e.text)
            .any(|text| text.contains("PuTTY (.ppk)"))
    );
    assert!(rt.find("pf-ssh-secret").is_some());

    // The demo state has an open session for the selected profile.
    assert!(rt.find("pf-connected-session").is_some());
    assert!(rt.find("session-timeout").is_some());
    assert!(rt.find("session-timeout-apply").is_some());
}

#[test]
fn startup_is_deferred_to_on_ready() {
    let state = test_support::fixture();
    let mut rt = nullpunkt_app::build_app_with(move || state)
        .headless_runtime_with_on_ready(SIZE, Env::new(true, 1.0));
    // Frame 0 renders before `on_ready` does any file/network work.
    rt.frame(0.0);
    assert!(!rt.state.startup_started);
    assert!(rt.state.app_info.is_none());
    assert!(rt.find("shell").is_some());

    // After the first frame, `on_ready` starts deferred startup off the UI thread.
    for _ in 0..200 {
        rt.frame(DT);
        if rt.state.conn.profiles_loaded {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(rt.state.startup_started);
    assert!(rt.state.app_info.is_some());
    assert!(rt.state.conn.profiles_loaded);
}

#[test]
fn titlebar_update_button_is_shown_only_for_a_staged_update() {
    use nullpunkt_app::updates::UpdateStatus;

    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    let update_element = |rt: &Runtime<AppState>| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("update-button"))
    };
    let by_key = |rt: &Runtime<AppState>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
    };

    assert!(update_element(&rt).is_none(), "hidden when idle");

    for status in [
        UpdateStatus::Checking,
        UpdateStatus::Downloading {
            version: "0.2.0".into(),
            downloaded: 10,
            total: 100,
        },
        UpdateStatus::Error("boom".into()),
        UpdateStatus::Idle,
    ] {
        rt.update(|s, _tx| s.update = status);
        rt.frame(DT);
        assert!(
            update_element(&rt).is_none(),
            "hidden unless Ready/Installing: {:?}",
            rt.state.update
        );
    }

    rt.update(|s, _tx| {
        s.update = UpdateStatus::Ready {
            version: "0.2.0".into(),
        };
    });
    rt.frame(DT);
    let button = update_element(&rt).expect("update button when Ready");
    assert!(!button.disabled);
    assert_eq!(
        button.accessible_name.as_deref(),
        Some("Restart to install v0.2.0")
    );
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(
        texts.iter().any(|t| t == "Update"),
        "visible label: {texts:?}"
    );
    // Trailing end of the titlebar, clear of the native caption buttons and the window edge.
    let [x, y, w, h] = button.rect;
    assert!(x > 0.0 && x + w <= SIZE.0);
    assert!(y + h <= 44.0 + 0.5, "inside titlebar: {:?}", button.rect);
    let strip = by_key(&rt, "doc-tabs").expect("tab strip");
    assert!(x >= strip.rect[0], "button sits right of the tabs");

    // Installing: disabled with "Restarting…" text.
    rt.update(|s, _tx| {
        s.update = UpdateStatus::Installing {
            version: "0.2.0".into(),
        };
    });
    rt.frame(DT);
    let button = update_element(&rt).expect("update button when Installing");
    assert!(button.disabled);
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(
        texts.iter().any(|t| t == "Restarting…"),
        "installing label: {texts:?}"
    );

    // Ready again: clicking asks for the restart (no-op with the debug updater disabled).
    rt.update(|s, _tx| {
        s.update = UpdateStatus::Ready {
            version: "0.2.0".into(),
        };
    });
    rt.frame(DT);
    let button = update_element(&rt).expect("update button when Ready again");
    let (cx, cy) = (
        button.rect[0] + button.rect[2] * 0.5,
        button.rect[1] + button.rect[3] * 0.5,
    );
    rt.pointer_move(cx, cy);
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(DT);
    assert!(update_element(&rt).is_some());
}

fn element(rt: &Runtime<AppState>, key: &str) -> Option<rune::ElementInfo> {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key))
}

#[test]
fn titlebar_shows_a_decorative_logo_before_the_leading_actions() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    let check = |rt: &Runtime<AppState>| {
        let logo = element(rt, "titlebar-logo").expect("titlebar logo");
        let [x, y, w, h] = logo.rect;
        assert!(
            (w - 20.0).abs() < 0.5 && (h - 20.0).abs() < 0.5,
            "logo size: {:?}",
            logo.rect
        );
        let toggle = element(rt, "toggle-sidebar").expect("sidebar toggle");
        assert!(x + w <= toggle.rect[0], "left of the sidebar toggle");
        assert!(x >= 0.0 && y >= 0.0 && y + h <= 44.5, "inside titlebar");
        assert!(!logo.focusable);
    };
    check(&rt);

    rt.key(command('t'));
    rt.frame(DT);
    assert!(!rt.state.active_tabs().is_empty(), "a tab is open");
    check(&rt);
}

#[test]
fn welcome_shows_a_centred_logo_only_when_the_window_is_tall_enough() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    let logo = element(&rt, "welcome-logo").expect("welcome logo");
    let title = rt
        .elements()
        .into_iter()
        .find(|e| e.text.as_deref() == Some("Mission control for your databases"))
        .expect("welcome title");
    let panel = element(&rt, "panel").expect("panel");
    let version = element(&rt, "welcome-version").expect("version line");
    let [x, y, w, h] = logo.rect;
    assert!((w - 64.0).abs() < 0.5 && (h - 64.0).abs() < 0.5);
    assert!(y + h <= title.rect[1], "above the title");
    let panel_centre = panel.rect[0] + panel.rect[2] * 0.5;
    assert!((x + w * 0.5 - panel_centre).abs() <= 1.0, "centred");
    assert!(y >= panel.rect[1], "logo inside the panel");
    assert!(
        version.rect[1] + version.rect[3] <= panel.rect[1] + panel.rect[3],
        "version line inside the panel: {:?} in {:?}",
        version.rect,
        panel.rect
    );
    let view = element(&rt, "welcome-view").expect("welcome view");
    assert!(
        view.rect[3] + 48.0 <= panel.rect[3],
        "content and padding fit the panel"
    );

    let mut small = nullpunkt_app::build_app_with(test_support::demo_state)
        .headless_runtime((900.0, 560.0), Env::new(true, 1.0));
    small.frame(0.0);
    assert!(element(&small, "welcome-view").is_some());
    assert!(element(&small, "welcome-logo").is_none(), "no room");
}

#[test]
fn session_header_shows_the_database_logo_instead_of_a_text_abbreviation() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    let session_id = test_support::demo_session_id();

    let logo = element(&rt, &format!("session-kind-logo-{session_id}")).expect("session logo");
    assert_eq!(logo.accessible_name.as_deref(), Some("PostgreSQL"));
    assert!(
        rt.elements()
            .iter()
            .all(|e| e.text.as_deref() != Some("PG")),
        "no text abbreviation"
    );
}

/// Text drawn by the element keyed `key` or inside it.
fn text_within(rt: &Runtime<AppState>, key: &str) -> Option<String> {
    let outer = element(rt, key)?;
    rt.elements()
        .into_iter()
        .find(|e| e.text.is_some() && e.path.starts_with(&outer.path))
        .and_then(|e| e.text)
}

fn tab_ids(rt: &Runtime<AppState>) -> Vec<String> {
    rt.state
        .active_tabs()
        .iter()
        .map(|t| t.id.clone())
        .collect()
}

fn centre(rect: [f32; 4]) -> (f32, f32) {
    (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
}

/// Settle the strip's open/close/reorder springs.
fn settle(rt: &mut Runtime<AppState>) {
    for _ in 0..90 {
        rt.frame(DT);
    }
}

fn set_tab_label(rt: &mut Runtime<AppState>, label: &'static str) {
    rt.update(move |s, _tx| {
        let profile_id = s.conn.active().expect("active session").profile_id;
        let mut profile = s.conn.profile(profile_id).expect("profile").clone();
        profile.tab_label = Some(label.into());
        s.conn.upsert_profile(profile);
    });
    settle(rt);
}

#[test]
fn tab_chip_shows_only_a_custom_label_before_the_title() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.key(command('t'));
    settle(&mut rt);
    let id = tab_ids(&rt).remove(0);
    let title = rt.state.active_tabs()[0].title.clone();
    let chip_key = format!("tab-label-{id}");
    let title_key = format!("tab-title-{id}");

    let title_x = |rt: &Runtime<AppState>| {
        assert!(element(rt, &chip_key).is_none(), "no chip");
        let tab = element(rt, &format!("t-{id}")).expect("tab");
        assert_eq!(tab.accessible_name.as_deref(), Some(title.as_str()));
        let text = element(rt, &title_key).expect("title").rect;
        // Pill padding, icon and gap: nothing sits between icon and title.
        assert!(
            (text[0] - (tab.rect[0] + 28.0)).abs() <= 1.0,
            "title right after the icon: {text:?} in {:?}",
            tab.rect
        );
        text[0]
    };
    title_x(&rt);
    set_tab_label(&mut rt, "   ");
    let unlabelled_x = title_x(&rt);
    set_tab_label(&mut rt, "PRODUCTION12");
    assert_eq!(text_within(&rt, &chip_key).as_deref(), Some("PRODUCTION12"));
    assert_eq!(
        text_within(&rt, &title_key).as_deref(),
        Some(title.as_str())
    );

    let chip = element(&rt, &chip_key).expect("chip").rect;
    let text = element(&rt, &title_key).expect("title").rect;
    let tab = element(&rt, &format!("t-{id}")).expect("tab");
    let close = rt
        .elements()
        .into_iter()
        .find(|e| e.path.starts_with(&tab.path) && e.role == "button" && e.path != tab.path)
        .expect("close button");
    assert!(chip[2] <= 72.5, "chip is capped: {chip:?}");
    assert!(chip[0] >= tab.rect[0] + 28.0 - 0.5, "clear of the icon");
    assert!(chip[0] + chip[2] <= text[0], "chip left of the title");
    assert!(text[0] > unlabelled_x, "the chip pushes the title right");
    assert!(text[2] > 0.0, "title keeps room: {text:?}");
    assert!(
        text[0] + text[2] <= close.rect[0] + 0.5,
        "title ends before the close button: {text:?} vs {:?}",
        close.rect
    );
    let name = tab.accessible_name.expect("tab name");
    assert!(
        name.contains(&title) && name.contains("PRODUCTION12"),
        "{name}"
    );

    // The tooltip names the connection, not the chip text.
    let (x, y) = centre(tab.rect);
    rt.pointer_move(x, y);
    rt.frame(DT);
    rt.frame(DT);
    rt.frame(rt.help_delay + 0.05);
    let tooltip = rt.help_tooltip().map(|(text, _)| text.to_owned());
    assert_eq!(tooltip, Some(format!("{title} · local")));
}

#[test]
fn tab_chip_follows_the_active_session() {
    let mut state = test_support::demo_state();
    test_support::seed_demo_two_sessions(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let chip = |rt: &Runtime<AppState>| {
        let id = tab_ids(rt).remove(0);
        text_within(rt, &format!("tab-label-{id}"))
    };
    rt.key(command('t'));
    settle(&mut rt);
    set_tab_label(&mut rt, "LOCAL");
    assert_eq!(chip(&rt).as_deref(), Some("LOCAL"));

    rt.update(|s, _tx| {
        s.conn.active_session = Some(test_support::demo_staging_session_id());
        s.new_sql_tab_active();
    });
    settle(&mut rt);
    assert_eq!(chip(&rt), None);
    set_tab_label(&mut rt, "STAGE");
    assert_eq!(chip(&rt).as_deref(), Some("STAGE"));
}

#[test]
fn tab_chip_lets_clicks_close_and_drag_reorder_through() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.key(command('t'));
    rt.key(command('t'));
    settle(&mut rt);
    set_tab_label(&mut rt, "PROD");
    let ids = tab_ids(&rt);

    let (x, y) = centre(
        element(&rt, &format!("tab-label-{}", ids[0]))
            .expect("chip")
            .rect,
    );
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(&mut rt);
    assert_eq!(rt.state.active_tab_id(), Some(ids[0].as_str()));

    // Drag the first tab by its chip past the second.
    let (to_x, _) = centre(element(&rt, &format!("t-{}", ids[1])).expect("tab").rect);
    rt.pointer_down(x, y);
    for step in 1..=10 {
        rt.pointer_move(x + (to_x + 40.0 - x) * step as f32 / 10.0, y);
        rt.frame(DT);
    }
    rt.pointer_up(to_x + 40.0, y);
    settle(&mut rt);
    assert_eq!(tab_ids(&rt), [ids[1].clone(), ids[0].clone()]);

    // The close button, shown under the pointer, still closes its tab.
    let tab = element(&rt, &format!("t-{}", ids[0])).expect("tab").rect;
    let (x, y) = (tab[0] + tab[2] - 14.0, tab[1] + tab[3] * 0.5);
    rt.pointer_move(x, y);
    settle(&mut rt);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(&mut rt);
    assert_eq!(tab_ids(&rt), [ids[1].clone()]);
}

#[test]
fn crowded_tabs_drop_the_chip_and_do_not_overlap() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    for _ in 0..30 {
        rt.update(|s, _tx| {
            s.new_sql_tab_active();
        });
        rt.frame(DT);
    }
    set_tab_label(&mut rt, "PROD");
    let ids = tab_ids(&rt);
    assert_eq!(ids.len(), 30);
    for id in &ids {
        assert!(
            element(&rt, &format!("tab-label-{id}")).is_none(),
            "no chip"
        );
        assert!(
            element(&rt, &format!("tab-title-{id}")).is_none(),
            "no title"
        );
    }
    let mut tabs: Vec<[f32; 4]> = ids
        .iter()
        .filter_map(|id| element(&rt, &format!("t-{id}")))
        .map(|e| e.rect)
        .collect();
    assert!(tabs.len() > 1);
    tabs.sort_by(|a, b| a[0].total_cmp(&b[0]));
    for pair in tabs.windows(2) {
        assert!(pair[0][0] + pair[0][2] <= pair[1][0] + 0.5, "{pair:?}");
    }
}

fn right_click_row(rt: &mut Runtime<AppState>, key: &str) {
    let (x, y) = centre(element(rt, key).expect("table row").rect);
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    settle(rt);
}

#[test]
fn right_click_on_a_table_row_copies_its_name_without_opening_it() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    let row = table_row("public", "users");

    for (item, expected) in [
        ("table-copy-name", "users"),
        ("table-copy-qualified-name", "public.users"),
    ] {
        right_click_row(&mut rt, &row);
        assert_eq!(
            rt.state.explorer.selected_table_key.as_deref(),
            Some("public.users")
        );
        assert!(rt.find(item).is_some(), "menu is open");
        assert!(rt.take_copy_request().is_none(), "nothing copied yet");

        rt.click(item);
        settle(&mut rt);
        assert_eq!(rt.take_copy_request().as_deref(), Some(expected));
        assert!(rt.state.table_menu.is_none(), "menu closes after copying");
        assert!(rt.find(item).is_none());
    }

    // Escape and an outside click close the menu without copying.
    right_click_row(&mut rt, &row);
    rt.key(KeyEvent::from(Key::Escape));
    settle(&mut rt);
    assert!(rt.state.table_menu.is_none());

    right_click_row(&mut rt, &row);
    let (x, y) = (SIZE.0 - 40.0, SIZE.1 / 2.0);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(&mut rt);
    assert!(rt.state.table_menu.is_none());

    assert!(rt.take_copy_request().is_none());
    assert!(rt.state.active_tabs().is_empty(), "no tab opened");
}

#[test]
fn right_click_in_another_session_activates_it_and_disconnect_drops_the_menu() {
    let mut state = test_support::demo_state();
    test_support::seed_demo_two_sessions(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.0);
    let staging = test_support::demo_staging_session_id();
    let row = format!("table-{staging}-public.pending_invoices");

    right_click_row(&mut rt, &row);
    assert_eq!(rt.state.conn.active_session, Some(staging));
    assert!(rt.find("table-copy-name").is_some(), "menu is open");
    assert!(rt.state.active_tabs().is_empty(), "no tab opened");

    rt.update(move |s, _tx| s.disconnect_session(staging));
    for _ in 0..300 {
        rt.frame(DT);
        if rt.state.conn.session(staging).is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    settle(&mut rt);
    assert!(rt.state.conn.session(staging).is_none(), "disconnected");
    assert!(rt.state.table_menu.is_none());
    assert!(rt.find("table-copy-name").is_none());
}

#[test]
fn narrow_tabs_keep_the_title_and_drop_the_chip() {
    let mut state = test_support::demo_state();
    for _ in 0..9 {
        state.new_sql_tab_active();
    }
    let mut rt = runtime(state);
    set_tab_label(&mut rt, "PROD");
    let ids = tab_ids(&rt);
    assert!(ids.len() >= 9);
    for id in ids {
        assert!(
            element(&rt, &format!("tab-label-{id}")).is_none(),
            "no chip"
        );
        let title = element(&rt, &format!("tab-title-{id}")).expect("title");
        assert!(title.rect[2] > 30.0, "readable title: {:?}", title.rect);
    }
}

#[test]
fn tab_color_picker_needs_a_label_and_works_by_keyboard() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.click("open-connections");
    settle(&mut rt);
    let trigger = |rt: &Runtime<AppState>| element(rt, "pf-tab-color-trigger").expect("trigger");
    assert!(trigger(&rt).disabled, "no label yet");

    rt.click("pf-tab-label");
    rt.frame(DT);
    type_text(&mut rt, "PROD");
    settle(&mut rt);
    assert!(!trigger(&rt).disabled);

    rt.key(KeyEvent::from(Key::Tab));
    settle(&mut rt);
    assert!(trigger(&rt).focused, "Tab reaches the picker");

    // Escape with the list open closes only the list.
    rt.key(KeyEvent::from(Key::Down));
    settle(&mut rt);
    assert!(rt.state.manager.tab_color_select.is_open());
    rt.key(KeyEvent::from(Key::Escape));
    settle(&mut rt);
    assert!(!rt.state.manager.tab_color_select.is_open());
    assert!(rt.state.dialogs.contains(DialogId::ConnectionManager));
    assert!(!rt.state.dialogs.contains(DialogId::ConfirmDiscard));
    assert_eq!(rt.state.manager.draft.tab_color, None);

    // Start from a clean draft that only differs by the colour.
    rt.update(|s, _tx| {
        let id = s.manager.selected_id.expect("selected profile");
        let mut profile = s.conn.profile(id).expect("profile").clone();
        profile.tab_label = Some("PROD".into());
        s.conn.upsert_profile(profile);
        s.select_manager_profile(id);
    });
    settle(&mut rt);
    assert!(!rt.state.manager.draft.dirty());
    rt.click("pf-tab-label");
    rt.frame(DT);
    rt.key(KeyEvent::from(Key::Tab));
    settle(&mut rt);
    for key in [Key::Down, Key::Down, Key::Enter] {
        rt.key(KeyEvent::from(key));
        settle(&mut rt);
    }
    assert!(!rt.state.manager.tab_color_select.is_open());
    assert_eq!(rt.state.manager.draft.tab_color, Some(TabColor::Red));
    assert!(rt.state.manager.draft.dirty());
}

#[test]
fn tab_chip_takes_the_profile_color_in_both_themes() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.key(command('t'));
    settle(&mut rt);
    set_tab_label(&mut rt, "PROD");
    let chip_key = format!("tab-label-{}", tab_ids(&rt)[0]);
    rt.update(|s, _tx| {
        let profile_id = s.conn.active().expect("active session").profile_id;
        let mut profile = s.conn.profile(profile_id).expect("profile").clone();
        profile.tab_color = Some(TabColor::Red);
        s.conn.upsert_profile(profile);
    });
    for (theme, dark) in [(ThemeMode::Dark, true), (ThemeMode::Light, false)] {
        rt.update(move |s, _tx| s.prefs.theme = theme);
        settle(&mut rt);
        let chip = element(&rt, &chip_key).expect("chip");
        assert_eq!(chip.fill, tab_color_style(TabColor::Red, dark).fill);
        assert_eq!(text_within(&rt, &chip_key).as_deref(), Some("PROD"));
    }
}

#[test]
fn table_list_keyboard_selection_stops_clear_of_the_edge_fade() {
    let mut state = test_support::demo_state();
    let template = state.explorer.tables[0].clone();
    for i in 0..60 {
        let mut table = template.clone();
        table.name = format!("zz_table_{i:02}");
        state.explorer.tables.push(table);
    }
    let mut rt = runtime(state);
    rt.frame(0.0);
    let list = format!("table-list-{}", test_support::demo_session_id());
    let [_, top, _, height] = element(&rt, &list).expect("table list").rect;
    let fade = nullpunkt_app::tokens::SIDEBAR_ROW_HEIGHT;
    let selected_row = |rt: &Runtime<AppState>| {
        let key = rt.state.explorer.selected_table_key.clone().expect("key");
        let name = &rt.state.explorer.table_by_key(&key).expect("table").name;
        element(rt, &table_row("public", name)).expect("row").rect
    };

    rt.click(&table_row("public", "orders"));
    settle(&mut rt);
    for _ in 0..40 {
        rt.key(KeyEvent::from(Key::Down));
        rt.frame(DT);
    }
    settle(&mut rt);
    let row = selected_row(&rt);
    assert!(
        row[1] + row[3] <= top + height - fade + 1.0,
        "selection above the bottom fade: {row:?}"
    );

    for _ in 0..25 {
        rt.key(KeyEvent::from(Key::Up));
        rt.frame(DT);
    }
    settle(&mut rt);
    let row = selected_row(&rt);
    assert!(
        row[1] >= top + fade - 1.0,
        "selection below the top fade: {row:?}, list starts at {top}"
    );
}

fn clear_rect(rt: &Runtime<AppState>, field: &str) -> Option<[f32; 4]> {
    let suffix = format!("{field}/action");
    rt.elements()
        .into_iter()
        .find(|element| element.path.ends_with(&suffix))
        .map(|element| element.rect)
}

/// Press the clear button inside the input keyed `field`.
fn press_clear(rt: &mut Runtime<AppState>, field: &str) {
    let [x, y, w, h] = clear_rect(rt, field).expect("clear button");
    let (x, y) = (x + w / 2.0, y + h / 2.0);
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

#[test]
fn table_filter_clear_button_appears_with_text_and_empties_the_filter() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    let filter = table_filter();
    assert!(clear_rect(&rt, &filter).is_none(), "hidden while empty");
    rt.click(&filter);
    rt.frame(DT);
    type_text(&mut rt, "users");
    assert_eq!(rt.state.explorer.visible_rows().len(), 1);

    press_clear(&mut rt, &filter);
    assert_eq!(rt.state.explorer.filter.text, "");
    assert!(
        rt.state.explorer.visible_rows().len() > 1,
        "all rows return"
    );
    assert!(clear_rect(&rt, &filter).is_none(), "hidden again");
    type_text(&mut rt, "o");
    assert_eq!(rt.state.explorer.filter.text, "o", "the field keeps focus");
}

#[test]
fn palette_clear_button_appears_with_text_and_empties_the_search() {
    let mut rt = runtime(test_support::demo_state());
    rt.frame(0.0);
    rt.key(command('k'));
    settle(&mut rt);
    let field = "palette-search-field";
    assert!(clear_rect(&rt, field).is_none(), "hidden while empty");
    type_text(&mut rt, "view");
    // Highlighted labels and details still render their full text.
    let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    assert!(
        texts
            .iter()
            .any(|text| text == "Open data: public.active_orders"),
        "{texts:?}"
    );

    press_clear(&mut rt, field);
    assert!(rt.find("palette-body").is_some(), "the palette stays open");
    assert_eq!(rt.state.palette.query.text, "");
    assert!(clear_rect(&rt, field).is_none(), "hidden again");
    type_text(&mut rt, "o");
    assert_eq!(rt.state.palette.query.text, "o", "the field keeps focus");
}
