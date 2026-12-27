//! Switching the language at runtime. The language is global, so this is the
//! only test of a binary (process) of its own.

#![forbid(unsafe_code)]

use std::sync::Arc;

use app_core::mcp::McpState;
use db_core::MemorySecretStore;
use nullpunkt_app::i18n::{DE, EN, I18N, Language, apply_locale};
use nullpunkt_app::state::AppState;
use nullpunkt_app::test_support;
use rune::{Env, Runtime};
use tempfile::TempDir;

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

/// An SQL tab with an empty editor (placeholder) and no result (idle hint).
fn seed_empty_sql(s: &mut AppState) {
    test_support::seed_demo(s);
    test_support::open_demo_sql_tab(s, "");
}

type Seed = (&'static str, fn(&mut AppState), &'static [&'static str]);

/// Seeds with German strings each of them must show after the switch.
const SEEDS: &[Seed] = &[
    ("welcome", test_support::seed_demo, &["Neuer SQL-Tab"]),
    ("sql", test_support::seed_demo_sql_dark, &["SQL-Editor"]),
    (
        "data inspector",
        test_support::seed_demo_data_inspector_dark,
        &["Zeilen"],
    ),
    (
        "structure",
        test_support::seed_demo_structure_dark,
        &["Spalten"],
    ),
    (
        "mcp",
        test_support::seed_demo_mcp_dark,
        &["Editor ersetzen"],
    ),
    (
        "sql without result",
        seed_empty_sql,
        &["SQL-Editor", "SQL oben schreiben"],
    ),
];

/// A runtime over an empty temporary config directory, removed with the returned
/// guard. Not `test_support::fixture`: its directory is named after the process
/// id, so it can hold the preferences of an earlier run.
fn runtime(seed: fn(&mut AppState)) -> (Runtime<AppState>, TempDir) {
    let dir = tempfile::tempdir().expect("temporary config dir");
    let core = app_core::state::AppState::new(dir.path(), Arc::new(MemorySecretStore::new()))
        .expect("temporary core state");
    let mcp = McpState::new(dir.path()).expect("temporary MCP state");
    let mut state = AppState::new(Arc::new(core), mcp, dir.path().to_path_buf());
    seed(&mut state);
    let mut rt =
        nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0));
    settle(&mut rt);
    (rt, dir)
}

fn settle(rt: &mut Runtime<AppState>) {
    for _ in 0..60 {
        rt.frame(DT);
    }
}

fn click(rt: &mut Runtime<AppState>, key: &str) {
    rt.click(key);
    settle(rt);
}

/// Everything the view shows or reads out.
fn shown_strings(rt: &Runtime<AppState>) -> Vec<String> {
    rt.elements()
        .into_iter()
        .flat_map(|e| [e.text, e.label, e.accessible_name])
        .flatten()
        .collect()
}

fn editor_texts(state: &AppState) -> Vec<String> {
    let mut texts: Vec<String> = state
        .sql_tabs
        .values()
        .map(|tab| tab.edit.text.clone())
        .collect();
    texts.sort();
    texts
}

fn ui_json(state: &AppState) -> String {
    std::fs::read_to_string(state.config_dir.join("ui.json")).expect("ui.json")
}

#[test]
fn language_switches_at_runtime() {
    for &(name, seed, german) in SEEDS {
        apply_locale(EN);
        let (mut switched, _dir) = runtime(seed);
        let english = shown_strings(&switched);
        let editors = editor_texts(&switched.state);
        click(&mut switched, "statusbar-settings");
        click(&mut switched, "settings-language-de");
        assert_eq!(I18N.locale(), DE, "{name}");
        assert_eq!(switched.state.prefs.language, Language::German, "{name}");
        assert!(
            ui_json(&switched.state).contains("\"language\": \"de\""),
            "{name}: {}",
            ui_json(&switched.state)
        );
        click(&mut switched, "settings-close");
        let after = shown_strings(&switched);
        assert_eq!(editor_texts(&switched.state), editors, "{name}");

        // The same steps in a runtime that was German from the start: any
        // difference is a cached subtree or stored text.
        let (mut fresh, _fresh_dir) = runtime(seed);
        click(&mut fresh, "statusbar-settings");
        click(&mut fresh, "settings-close");
        assert_eq!(after, shown_strings(&fresh), "{name}");
        for text in german {
            assert!(
                after.iter().any(|s| s.contains(text)),
                "{name}: missing {text:?} in {after:#?}"
            );
        }

        click(&mut switched, "statusbar-settings");
        click(&mut switched, "settings-language-en");
        assert_eq!(I18N.locale(), EN, "{name}");
        click(&mut switched, "settings-close");
        assert_eq!(shown_strings(&switched), english, "{name}");
        assert_eq!(editor_texts(&switched.state), editors, "{name}");

        click(&mut switched, "statusbar-settings");
        click(&mut switched, "settings-language-system");
        assert_eq!(switched.state.prefs.language, Language::System, "{name}");
        assert!(
            ui_json(&switched.state).contains("\"language\": \"system\""),
            "{name}"
        );
        assert_eq!(
            I18N.locale(),
            Language::System.locale(&rune_i18n::system_languages()),
            "{name}"
        );
    }
}
