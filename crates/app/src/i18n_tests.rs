use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;

fn select(tags: &[&str]) -> usize {
    let tags: Vec<String> = tags.iter().map(|tag| (*tag).to_owned()).collect();
    select_locale(&tags)
}

#[test]
fn german_tags_select_german() {
    for tag in [
        "de",
        "de-DE",
        "de-AT",
        "de-CH",
        "de-LI",
        "DE-de",
        "de_DE",
        "de_DE.UTF-8",
        "de_AT@euro",
        "de.UTF-8",
        "de-Latn-DE",
    ] {
        assert_eq!(select(&[tag]), DE, "{tag}");
    }
}

#[test]
fn everything_else_selects_english() {
    for tag in [
        "en",
        "en-US",
        "en-GB",
        "en_US.UTF-8",
        "fr",
        "fr-CH",
        "den",
        "deu-DE",
        "C",
        "POSIX",
        "C.UTF-8",
        "",
        " ",
        "-de",
        "de-",
        "de--DE",
        "de DE",
        ".de",
        "*",
    ] {
        assert_eq!(select(&[tag]), EN, "{tag:?}");
    }
    assert_eq!(select(&[]), EN);
}

#[test]
fn only_the_first_language_counts() {
    assert_eq!(select(&["fr", "de"]), EN);
    assert_eq!(select(&["en-US", "de-DE"]), EN);
    assert_eq!(select(&["de-DE", "en-US"]), DE);
}

#[test]
fn override_and_headless_runs() {
    let german = ["de-DE".to_owned()];
    let english = ["en-US".to_owned()];
    let system = Language::System;
    assert_eq!(startup_locale(None, false, system, &german), DE);
    assert_eq!(startup_locale(None, false, system, &english), EN);
    assert_eq!(startup_locale(None, true, system, &german), EN);
    assert_eq!(startup_locale(Some("de"), true, system, &[]), DE);
    assert_eq!(startup_locale(Some("en"), false, system, &german), EN);
    assert_eq!(startup_locale(Some("fr"), false, system, &german), DE);

    // The saved choice beats the system; headless runs and the override beat it.
    let chosen = |language, system| startup_locale(None, false, language, system);
    assert_eq!(chosen(Language::German, &english), DE);
    assert_eq!(chosen(Language::English, &german), EN);
    assert_eq!(startup_locale(None, true, Language::German, &german), EN);
    assert_eq!(
        startup_locale(Some("en"), false, Language::German, &german),
        EN
    );
    assert_eq!(
        startup_locale(Some("de"), true, Language::English, &english),
        DE
    );

    let headless = |args: &[&str]| is_headless(args.iter().map(Into::into));
    for flag in [
        "--scene",
        "--scene=demo",
        "--snap",
        "--tree",
        "--list-scenes",
    ] {
        assert!(headless(&[flag]), "{flag}");
    }
    assert!(!headless(&[]));
    assert!(!headless(&["--mcp", "demo"]));
}

#[test]
fn language_choice_resolves_to_a_locale() {
    let german = ["de-AT".to_owned()];
    let french = ["fr-FR".to_owned()];
    assert_eq!(Language::System.locale(&german), DE);
    assert_eq!(Language::System.locale(&french), EN);
    assert_eq!(Language::System.locale(&[]), EN);
    assert_eq!(Language::English.locale(&german), EN);
    assert_eq!(Language::German.locale(&french), DE);
    assert_eq!(Language::default(), Language::System);
}

#[test]
fn catalog_locales_match_the_indices() {
    let tags: Vec<&str> = I18N.locales().iter().map(|info| info.tag()).collect();
    assert_eq!(tags, ["en", "de"]);
    assert_eq!((tags[EN], tags[DE]), ("en", "de"));
}

#[test]
fn rune_labels_are_german_only_in_german() {
    let cases = [
        (Label::Cancel, "Abbrechen"),
        (Label::Key("Ctrl"), "Strg"),
        (Label::Key("Shift"), "Umschalt"),
        (Label::Key("Enter"), "Eingabe"),
        (Label::Search(None), "Suchen"),
        (Label::Search(Some("Tabellen")), "Tabellen durchsuchen"),
        (Label::MatchCount(3, 12), "3 von 12"),
        (Label::ResizeColumn("id"), "Breite von id ändern"),
        (Label::MoreNestedLines(1), "1 weitere verschachtelte Zeile"),
        (Label::MoreNestedLines(2), "2 weitere verschachtelte Zeilen"),
    ];
    for (label, german) in cases {
        assert_eq!(rune_label(DE, label).as_deref(), Some(german), "{label:?}");
        assert_eq!(rune_label(EN, label), None, "{label:?}");
    }
    assert!(rune_label(DE, Label::ResizeColumnHint).is_some());
    assert_eq!(rune_label(DE, Label::Key("Alt")), None);
    assert_eq!(rune_label(DE, Label::Language("en-US")), None);
}

#[test]
fn tab_colors_are_named_in_both_locales() {
    for color in TabColor::ALL {
        assert_eq!(tab_color_label_in(EN, color), color.label());
    }
    assert_eq!(tab_color_label_in(DE, TabColor::Purple), "Violett");
}

#[test]
fn plural_counts_accept_any_integer() {
    assert_eq!(plural_count(3_usize), 3);
    assert_eq!(plural_count(1), 1);
    assert_eq!(plural_count(-1_i64), u64::MAX);
}

/// The sorted `{{name}}` placeholders of a message.
fn placeholders(message: &str) -> Vec<&str> {
    let mut names: Vec<&str> = rune_i18n::parts(message)
        .filter_map(|part| match part {
            rune_i18n::Part::Arg(name) => Some(name),
            rune_i18n::Part::Text(_) => None,
        })
        .collect();
    names.sort_unstable();
    names
}

fn read_layer(path: PathBuf) -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(path).expect("catalog file is readable");
    serde_json::from_str(&text).expect("catalog file is a flat string object")
}

/// A missing German message would silently fall back to English.
#[test]
fn every_layer_is_complete_in_german() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("i18n");
    let manifest = std::fs::read_to_string(root.join("locales.json")).expect("locales.json");
    let manifest: serde_json::Value = serde_json::from_str(&manifest).expect("JSON");
    for layer in manifest["layers"].as_array().expect("layers") {
        let layer = layer.as_str().expect("layer name");
        let en = read_layer(root.join(layer).join("en.json"));
        let de = read_layer(root.join(layer).join("de.json"));
        assert_eq!(
            en.keys().collect::<Vec<_>>(),
            de.keys().collect::<Vec<_>>(),
            "{layer}: en and de keys differ"
        );
        for (key, english) in &en {
            assert!(
                key.starts_with(&format!("{layer}.")),
                "{key} does not belong to {layer}"
            );
            assert_eq!(
                placeholders(english),
                placeholders(&de[key]),
                "{key}: placeholders differ"
            );
        }
    }
}

// The global locale stays English in tests.
#[test]
fn macros_read_the_current_locale() {
    assert_eq!(t!("common.action.save"), "Save");
    assert_eq!(tf!("common.rune.quit", app = "Nullpunkt"), "Quit Nullpunkt");
    assert_eq!(
        tn!("common.rune.more_nested_lines", 1),
        "1 more nested line"
    );
    assert_eq!(
        tn!("common.rune.more_nested_lines", 2_usize),
        "2 more nested lines"
    );
    assert_eq!(I18N.text_in(DE, tkey!("common.action.save")), "Speichern");
}
