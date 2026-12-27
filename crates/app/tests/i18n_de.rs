//! The main views rendered in German. The language is global, so these tests
//! have a binary (process) of their own.

#![forbid(unsafe_code)]

use std::sync::Once;

use nullpunkt_app::backup::BackupDialogTab;
use nullpunkt_app::i18n::{DE, apply_locale};
use nullpunkt_app::settings::SettingsSection;
use nullpunkt_app::state::{AppState, DialogId};
use nullpunkt_app::test_support;
use rune::{Env, Runtime};

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

/// Common English UI words that German never uses.
const ENGLISH: &[&str] = &[
    "Appearance",
    "Cancel",
    "Close",
    "Columns",
    "Connect",
    "Connection",
    "Connections",
    "Copy",
    "Delete",
    "Dismiss",
    "Enable",
    "Open",
    "Refresh",
    "Restore",
    "Rows",
    "Run",
    "Save",
    "Saved",
    "Search",
    "Settings",
    "Tables",
];

/// Names of seeded demo data, which stay as they are.
const DEMO_DATA: &[&str] = &["Open invoices"];

/// Everything the view shows or reads out.
fn shown_strings(state: AppState) -> Vec<String> {
    static GERMAN: Once = Once::new();
    GERMAN.call_once(|| apply_locale(DE));
    let mut rt: Runtime<AppState> =
        nullpunkt_app::build_app_with(move || state).headless_runtime(SIZE, Env::new(true, 1.0));
    for _ in 0..8 {
        rt.frame(DT);
    }
    rt.elements()
        .into_iter()
        .flat_map(|e| [e.text, e.label, e.accessible_name])
        .flatten()
        .collect()
}

#[track_caller]
fn assert_german(state: AppState, expected: &[&str]) {
    let shown = shown_strings(state);
    for text in expected {
        assert!(
            shown.iter().any(|s| s.contains(text)),
            "missing {text:?} in {shown:#?}"
        );
    }
    let english: Vec<&String> = shown
        .iter()
        .filter(|s| {
            let text = DEMO_DATA
                .iter()
                .fold((*s).clone(), |text, name| text.replace(name, ""));
            text.split(|c: char| !c.is_alphanumeric())
                .any(|word| ENGLISH.contains(&word))
        })
        .collect();
    assert!(english.is_empty(), "English left over: {english:#?}");
}

fn seeded(seed: fn(&mut AppState)) -> AppState {
    let mut state = test_support::fixture();
    seed(&mut state);
    state
}

#[test]
fn welcome_and_shell() {
    assert_german(
        seeded(test_support::seed_demo),
        &["Verbindungen", "Neuer SQL-Tab", "TASTENKÜRZEL", "NUR LESEN"],
    );
}

#[test]
fn command_palette() {
    let mut state = test_support::demo_state();
    state.open_dialog(DialogId::Palette);
    assert_german(state, &["Datenbank sichern…"]);
}

#[test]
fn connection_manager() {
    let mut state = test_support::demo_state();
    state.open_manager();
    assert_german(state, &["Verbindungen", "Speichern", "Verbinden"]);
}

#[test]
fn data_tab() {
    assert_german(
        seeded(test_support::seed_demo_data_inspector_dark),
        &["Zeilen"],
    );
}

#[test]
fn structure_tab() {
    assert_german(seeded(test_support::seed_demo_structure_dark), &["Spalten"]);
}

#[test]
fn sql_tab_with_mcp_proposal() {
    assert_german(
        seeded(test_support::seed_demo_mcp_dark),
        &["Ausführen", "Abbrechen", "Exportieren", "Editor ersetzen"],
    );
}

#[test]
fn danger_dialog() {
    assert_german(seeded(test_support::seed_demo_danger_dark), &["Abbrechen"]);
}

#[test]
fn saved_queries_and_query_name() {
    assert_german(
        seeded(test_support::seed_demo_saved_queries_dark),
        &["Gespeicherte Abfragen"],
    );
    assert_german(
        seeded(test_support::seed_demo_query_name_dark),
        &["Abbrechen"],
    );
}

#[test]
fn settings_sections() {
    for section in SettingsSection::ALL {
        let mut state = test_support::demo_state();
        state.open_settings(Some(section));
        assert_german(state, &["Einstellungen"]);
    }
}

#[test]
fn backup_dialog() {
    for tab in [BackupDialogTab::Backup, BackupDialogTab::Restore] {
        let mut state = test_support::demo_state();
        state.open_backup_dialog(tab);
        assert_german(state, &["Sicherung", "Wiederherstellen"]);
    }
}
