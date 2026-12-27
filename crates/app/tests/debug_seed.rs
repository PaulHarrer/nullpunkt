//! Headless tests for the debug-build Settings › Debug seed tool.

#![cfg(debug_assertions)]
#![forbid(unsafe_code)]

use nullpunkt_app::state::{AppState, DialogId};
use nullpunkt_app::test_support;
use rune::{Env, Runtime};

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

fn runtime(state: AppState) -> Runtime<AppState> {
    nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0))
}

fn all_texts(rt: &Runtime<AppState>) -> Vec<String> {
    rt.elements().into_iter().filter_map(|e| e.text).collect()
}

fn scroll_to(rt: &mut Runtime<AppState>, key: &str) {
    rt.update(|_, tx| tx.scroll_into_view(key));
    rt.frame(DT);
}

#[test]
fn settings_debug_seeds_a_profile_in_demo_mode_with_confirmation() {
    let mut state = test_support::demo_state();
    let staging_id = test_support::demo_staging_profile_id();
    let staging = state
        .conn
        .profiles
        .iter_mut()
        .find(|profile| profile.id == staging_id)
        .expect("demo staging profile");
    staging.read_only = false;

    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("statusbar-settings");
    rt.frame(DT);
    rt.click("settings-nav-debug");
    rt.frame(DT);

    assert!(rt.find("settings-pane-debug").is_some());
    assert!(rt.find("settings-debug-seed").is_some());
    assert_eq!(
        rt.state.settings.debug_schema.text, "nullpunkt_test",
        "schema default"
    );
    assert_eq!(rt.state.settings.debug_rows.text, "1000", "rows default");
    // The active session's profile is selected by default; it is read-only.
    assert_eq!(
        rt.state.settings.debug_profile_id,
        Some(test_support::demo_profile_id())
    );
    assert!(rt.find("debug-seed-readonly-hint").is_some());
    assert!(
        all_texts(&rt)
            .iter()
            .any(|text| text == "Read-only profiles cannot be seeded")
    );

    // Pick the read-write staging profile from the connection select.
    rt.click("debug-seed-profile-select-trigger");
    rt.frame(DT);
    let option = format!("debug-seed-profile-select-option-{staging_id}");
    assert!(rt.find(&option).is_some(), "staging option: {option}");
    rt.click(&option);
    rt.frame(DT);
    assert_eq!(rt.state.settings.debug_profile_id, Some(staging_id));
    assert!(rt.find("debug-seed-readonly-hint").is_none());

    // Presets fill the rows field.
    scroll_to(&mut rt, "debug-seed-preset-10k");
    rt.click("debug-seed-preset-10k");
    rt.frame(DT);
    assert_eq!(rt.state.settings.debug_rows.text, "10000");

    // Drop toggles on and the confirmation shows the danger line.
    scroll_to(&mut rt, "debug-seed-drop");
    rt.click("debug-seed-drop");
    rt.frame(DT);
    assert!(rt.state.settings.debug_drop);

    scroll_to(&mut rt, "debug-seed-run");
    rt.click("debug-seed-run");
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::DebugSeedConfirm));
    assert!(rt.find("debug-seed-confirm-body").is_some());
    let texts = all_texts(&rt);
    assert!(texts.iter().any(|text| text == "staging"));
    assert!(
        texts
            .iter()
            .any(|text| text == "Schema nullpunkt_test will be dropped with CASCADE")
    );
    assert!(texts.iter().any(|text| text == "10,000"));

    // Cancel closes only the confirmation.
    rt.click("debug-seed-confirm-cancel");
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::DebugSeedConfirm));
    assert!(rt.state.dialogs.contains(DialogId::Settings));
    assert!(rt.state.settings.debug_result.is_none());
    assert!(rt.state.settings.debug_pending.is_none());

    // Turn drop off and seed again.
    scroll_to(&mut rt, "debug-seed-drop");
    rt.click("debug-seed-drop");
    rt.frame(DT);
    assert!(!rt.state.settings.debug_drop);

    scroll_to(&mut rt, "debug-seed-run");
    rt.click("debug-seed-run");
    rt.frame(DT);
    assert!(rt.find("debug-seed-confirm-body").is_some());
    assert!(rt.find("debug-seed-confirm-danger").is_none());

    rt.click("debug-seed-confirm-accept");
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::DebugSeedConfirm));
    let result = rt
        .state
        .settings
        .debug_result
        .as_ref()
        .expect("demo seed result");
    assert_eq!(result.schema, "nullpunkt_test");
    assert_eq!(
        result
            .counts
            .iter()
            .find(|(name, _)| name == "orders")
            .map(|(_, count)| *count),
        Some(10_000)
    );
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|text| text == "Seeded nullpunkt_test in 1250 ms"),
        "success status: {texts:?}"
    );
    assert!(rt.find("debug-seed-counts").is_some());
    assert!(texts.iter().any(|text| text == "10,000"));
}

#[test]
fn settings_debug_seeds_mysql_profiles_with_database_wording() {
    let mut state = test_support::demo_state();
    let staging_id = test_support::demo_staging_profile_id();
    let staging = state
        .conn
        .profiles
        .iter_mut()
        .find(|profile| profile.id == staging_id)
        .expect("demo staging profile");
    staging.kind = db_core::DbKind::MySql;
    staging.port = 3306;
    staging.read_only = false;
    state.settings.debug_profile_id = Some(staging_id);
    state.settings.debug_drop = true;

    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("statusbar-settings");
    rt.frame(DT);
    rt.click("settings-nav-debug");
    rt.frame(DT);

    assert!(rt.find("settings-debug-seed").is_some());
    assert!(rt.find("debug-seed-kind-hint").is_none());
    assert!(rt.find("debug-seed-readonly-hint").is_none());
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("database on MySQL/MariaDB")),
        "MySQL-aware description: {texts:?}"
    );
    assert!(texts.iter().any(|text| text == "Drop & recreate database"));
    assert!(
        texts
            .iter()
            .any(|text| text == "DROP DATABASE … before seeding")
    );

    scroll_to(&mut rt, "debug-seed-run");
    rt.click("debug-seed-run");
    rt.frame(DT);
    assert!(rt.state.dialogs.contains(DialogId::DebugSeedConfirm));
    assert!(rt.find("debug-seed-confirm-body").is_some());
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|text| text == "Database nullpunkt_test will be dropped"),
        "MySQL drop warning: {texts:?}"
    );
    assert!(!texts.iter().any(|text| text.contains("CASCADE")));
}

#[test]
fn settings_debug_validates_the_form_inline() {
    let mut state = test_support::demo_state();
    let staging_id = test_support::demo_staging_profile_id();
    let staging = state
        .conn
        .profiles
        .iter_mut()
        .find(|profile| profile.id == staging_id)
        .expect("demo staging profile");
    staging.read_only = false;
    state.settings.debug_profile_id = Some(staging_id);
    state.settings.debug_rows.replace_text("not-a-number");

    let mut rt = runtime(state);
    rt.frame(0.0);
    rt.click("statusbar-settings");
    rt.frame(DT);
    rt.click("settings-nav-debug");
    rt.frame(DT);
    scroll_to(&mut rt, "debug-seed-run");
    rt.click("debug-seed-run");
    rt.frame(DT);
    assert!(!rt.state.dialogs.contains(DialogId::DebugSeedConfirm));
    assert!(rt.find("debug-seed-form-error").is_some());
    let texts = all_texts(&rt);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("whole number between 1 and 10,000,000"))
    );
}
