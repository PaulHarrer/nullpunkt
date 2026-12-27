//! Message catalog and startup language.
//!
//! The catalogs live in `i18n/<layer>/{en,de}.json`; `build.rs` turns them into
//! `KEYS`, `PLURALS` and `CATALOG`. English is the source locale. Keys are
//! resolved in a `const`, so a misspelled one fails the build:
//!
//! * `t!("key") -> &'static str`
//! * `tf!("key", name = expr) -> String` fills `{{name}}`
//! * `tn!("base", count, name = expr) -> String` picks `base.one` /
//!   `base.other` and fills `{{count}}`
//! * `tkey!("key") -> rune_i18n::Key` for `I18N.text_in` (locale-taking
//!   helpers and tests; tests never switch the global locale)
//!
//! The language is the saved [`Language`] choice, read by [`init`] at startup
//! and switched at runtime by [`apply_language`]. The switch is global, so every
//! memoised view that shows text has to hash `I18N.locale()` into its version.

use db_core::TabColor;
use rune::Label;
use rune_i18n::{I18n, Key};
use serde::{Deserialize, Deserializer, Serialize};

include!(concat!(env!("OUT_DIR"), "/i18n.rs"));

/// Index of English, the source and fallback locale.
pub const EN: usize = 0;
/// Index of German.
pub const DE: usize = 1;

/// The app-wide translator.
pub static I18N: I18n = I18n::new(&CATALOG);

/// The key of a message, checked at compile time.
macro_rules! tkey {
    ($key:literal) => {{
        const KEY: ::rune_i18n::Key = ::rune_i18n::Key::named($crate::i18n::KEYS, $key);
        KEY
    }};
}

/// The message for a key in the current language.
#[allow(unused_macros)] // until the views use it
macro_rules! t {
    ($key:literal) => {
        $crate::i18n::I18N.text(tkey!($key))
    };
}

/// The message for a key with its `{{name}}` placeholders filled.
#[allow(unused_macros)] // until the views use it
macro_rules! tf {
    ($key:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::i18n::I18N.format(
            tkey!($key),
            &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),*],
        )
    };
}

/// The plural message of a base key for `count`, with `{{count}}` and the
/// other placeholders filled.
#[allow(unused_macros)] // until the views use it
macro_rules! tn {
    ($base:literal, $count:expr $(, $name:ident = $value:expr)* $(,)?) => {{
        const BASE: ::rune_i18n::PluralKey =
            ::rune_i18n::PluralKey::named($crate::i18n::PLURALS, $base);
        $crate::i18n::I18N.plural_format(
            BASE,
            $crate::i18n::plural_count($count),
            &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),*],
        )
    }};
}

mod errors;
pub use errors::{localize_error, localize_error_in};

/// The count of a `tn!` message from any integer type; a negative count takes
/// the "other" form.
#[doc(hidden)]
pub fn plural_count(count: impl TryInto<u64>) -> u64 {
    count.try_into().unwrap_or(u64::MAX)
}

/// The locale for the system's preferred languages (BCP 47 or POSIX forms,
/// most wanted first). Only the first one counts: German for any well-formed
/// `de` tag, otherwise English.
pub fn select_locale(preferred: &[String]) -> usize {
    let Some(first) = preferred.first() else {
        return EN;
    };
    // Drop a POSIX encoding or modifier (`de_DE.UTF-8`, `de_DE@euro`).
    let tag = first.trim().split(['.', '@']).next().unwrap_or_default();
    let well_formed = tag.split(['-', '_']).all(|part| {
        (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
    });
    let language = tag.split(['-', '_']).next().unwrap_or_default();
    if well_formed && language.eq_ignore_ascii_case("de") {
        DE
    } else {
        EN
    }
}

/// The language chosen in Settings, persisted in `ui.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Language {
    /// Follow the operating system language.
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "en")]
    English,
    #[serde(rename = "de")]
    German,
}

impl Language {
    /// The name shown in Settings. Languages are named in their own language.
    pub fn label(self) -> &'static str {
        match self {
            Language::System => t!("settings.appearance.language_system"),
            Language::English => "English",
            Language::German => "Deutsch",
        }
    }

    /// The locale of this choice, given the system's preferred languages.
    pub fn locale(self, system: &[String]) -> usize {
        match self {
            Language::System => select_locale(system),
            Language::English => EN,
            Language::German => DE,
        }
    }
}

/// Lenient on purpose: any other value, of any type, means [`Language::System`].
/// A serde error would make `UiPrefs::load` discard the whole `ui.json`, and the
/// next save would overwrite the user's settings.
impl<'de> Deserialize<'de> for Language {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(match value.as_str() {
            Some("en") => Language::English,
            Some("de") => Language::German,
            _ => Language::System,
        })
    }
}

/// The locale to start with: a valid `forced` value (`en` / `de`) wins,
/// headless runs are English, otherwise the saved `language` decides.
fn startup_locale(
    forced: Option<&str>,
    headless: bool,
    language: Language,
    system: &[String],
) -> usize {
    match forced {
        Some("en") => EN,
        Some("de") => DE,
        _ if headless => EN,
        _ => language.locale(system),
    }
}

/// Whether the arguments ask for one of Rune's headless runs.
fn is_headless(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    args.into_iter().any(|arg| {
        let arg = arg.to_string_lossy();
        let flag = arg.split('=').next().unwrap_or_default();
        matches!(flag, "--scene" | "--snap" | "--tree" | "--list-scenes")
    })
}

/// Picks the startup language from the saved choice and applies it to the app
/// and to Rune's own labels. Debug builds honour `NULLPUNKT_LANG=en|de`.
pub fn init(language: Language) {
    #[cfg(debug_assertions)]
    let forced = std::env::var("NULLPUNKT_LANG").ok();
    #[cfg(not(debug_assertions))]
    let forced: Option<String> = None;
    let locale = startup_locale(
        forced.as_deref(),
        is_headless(std::env::args_os().skip(1)),
        language,
        &rune_i18n::system_languages(),
    );
    apply_locale(locale);
}

/// Switches the app and Rune's own labels to the locale of `language`.
pub fn apply_language(language: Language) {
    apply_locale(language.locale(&rune_i18n::system_languages()));
}

/// Switches the app and Rune's own labels to `locale`. The switch is global:
/// apart from startup and the Settings language choice only a test binary of
/// its own may call it.
#[doc(hidden)]
pub fn apply_locale(locale: usize) {
    I18N.set_locale(locale);
    rune::labels::set_locale(I18N.locales()[locale].tag());
    rune::set_labels(move |label| rune_label(locale, label));
}

/// The display name of a tab colour (English equals [`TabColor::label`]).
pub fn tab_color_label(color: TabColor) -> &'static str {
    tab_color_label_in(I18N.locale(), color)
}

/// [`tab_color_label`] in `locale`.
pub fn tab_color_label_in(locale: usize, color: TabColor) -> &'static str {
    let key = match color {
        TabColor::Red => tkey!("common.color.red"),
        TabColor::Orange => tkey!("common.color.orange"),
        TabColor::Yellow => tkey!("common.color.yellow"),
        TabColor::Green => tkey!("common.color.green"),
        TabColor::Cyan => tkey!("common.color.cyan"),
        TabColor::Blue => tkey!("common.color.blue"),
        TabColor::Purple => tkey!("common.color.purple"),
        TabColor::Pink => tkey!("common.color.pink"),
    };
    I18N.text_in(locale, key)
}

/// Rune's own label in `locale`; `None` keeps Rune's English.
fn rune_label(locale: usize, label: Label<'_>) -> Option<String> {
    if locale == EN {
        return None;
    }
    let text = |key: Key| I18N.text_in(locale, key).to_owned();
    let fill = |key: Key, args: &[(&str, &dyn std::fmt::Display)]| {
        rune_i18n::render(I18N.text_in(locale, key), args)
    };
    Some(match label {
        Label::Cut => text(tkey!("common.rune.cut")),
        Label::Copy => text(tkey!("common.rune.copy")),
        Label::Paste => text(tkey!("common.rune.paste")),
        Label::SelectAll => text(tkey!("common.rune.select_all")),
        Label::Undo => text(tkey!("common.rune.undo")),
        Label::Redo => text(tkey!("common.rune.redo")),
        Label::LearnSpelling => text(tkey!("common.rune.learn_spelling")),
        Label::NoGuesses => text(tkey!("common.rune.no_guesses")),
        Label::Spellcheck => text(tkey!("common.rune.spellcheck")),
        Label::SpellcheckLanguages => text(tkey!("common.rune.spellcheck_languages")),
        Label::Menu("Edit") => text(tkey!("common.rune.menu_edit")),
        Label::Menu("Window") => text(tkey!("common.rune.menu_window")),
        Label::Minimize => text(tkey!("common.rune.minimize")),
        Label::Maximize => text(tkey!("common.rune.maximize")),
        Label::Restore => text(tkey!("common.rune.restore")),
        Label::Zoom => text(tkey!("common.rune.zoom")),
        Label::Close => text(tkey!("common.rune.close")),
        Label::BringAllToFront => text(tkey!("common.rune.bring_all_to_front")),
        Label::StartDictation => text(tkey!("common.rune.start_dictation")),
        Label::EmojiAndSymbols => text(tkey!("common.rune.emoji_and_symbols")),
        Label::SpellingAndGrammar => text(tkey!("common.rune.spelling_and_grammar")),
        Label::CheckSpellingWhileTyping => text(tkey!("common.rune.check_spelling_while_typing")),
        Label::Substitutions => text(tkey!("common.rune.substitutions")),
        Label::SmartQuotes => text(tkey!("common.rune.smart_quotes")),
        Label::SmartDashes => text(tkey!("common.rune.smart_dashes")),
        Label::TextReplacement => text(tkey!("common.rune.text_replacement")),
        Label::About(app) => fill(tkey!("common.rune.about"), &[("app", &app)]),
        Label::Services => text(tkey!("common.rune.services")),
        Label::Hide(app) => fill(tkey!("common.rune.hide"), &[("app", &app)]),
        Label::HideOthers => text(tkey!("common.rune.hide_others")),
        Label::ShowAll => text(tkey!("common.rune.show_all")),
        Label::Quit(app) => fill(tkey!("common.rune.quit"), &[("app", &app)]),
        Label::MoreNestedLines(count) => {
            let key = if count == 1 {
                tkey!("common.rune.more_nested_lines.one")
            } else {
                tkey!("common.rune.more_nested_lines.other")
            };
            fill(key, &[("count", &count)])
        }
        Label::OpenLink => text(tkey!("common.rune.open_link")),
        Label::CopyLink => text(tkey!("common.rune.copy_link")),
        Label::SaveImageAs => text(tkey!("common.rune.save_image_as")),
        Label::CopyImage => text(tkey!("common.rune.copy_image")),
        Label::CopyImageAddress => text(tkey!("common.rune.copy_image_address")),
        // Keycap words. Those a German keyboard prints as in English (Alt,
        // Tab, Esc, F1, ...) keep Rune's.
        Label::Key(word) => match word {
            "Ctrl" => text(tkey!("common.key.ctrl")),
            "Shift" => text(tkey!("common.key.shift")),
            "Enter" => text(tkey!("common.key.enter")),
            "Return" => text(tkey!("common.key.return")),
            "Backspace" => text(tkey!("common.key.backspace")),
            "Delete" => text(tkey!("common.key.delete")),
            "Insert" => text(tkey!("common.key.insert")),
            "Home" => text(tkey!("common.key.home")),
            "End" => text(tkey!("common.key.end")),
            "Page Up" => text(tkey!("common.key.page_up")),
            "Page Down" => text(tkey!("common.key.page_down")),
            "Space" => text(tkey!("common.key.space")),
            "Menu" => text(tkey!("common.key.menu")),
            "Print Screen" => text(tkey!("common.key.print_screen")),
            "Caps Lock" => text(tkey!("common.key.caps_lock")),
            "Num Lock" => text(tkey!("common.key.num_lock")),
            "Scroll Lock" => text(tkey!("common.key.scroll_lock")),
            "Back" => text(tkey!("common.key.back")),
            "Forward" => text(tkey!("common.key.forward")),
            _ => return None,
        },
        Label::Clear => text(tkey!("common.rune.clear")),
        Label::CloseTab => text(tkey!("common.rune.close_tab")),
        Label::Working => text(tkey!("common.rune.working")),
        Label::NeedsAttention => text(tkey!("common.rune.needs_attention")),
        Label::Unread => text(tkey!("common.rune.unread")),
        Label::Failed => text(tkey!("common.rune.failed")),
        Label::Saved => text(tkey!("common.rune.saved")),
        Label::Loading => text(tkey!("common.rune.loading")),
        Label::Search(Some(name)) if !name.is_empty() => {
            fill(tkey!("common.rune.search_in"), &[("name", &name)])
        }
        Label::Search(_) => text(tkey!("common.rune.search")),
        Label::ZoomIn => text(tkey!("common.rune.zoom_in")),
        Label::ZoomOut => text(tkey!("common.rune.zoom_out")),
        Label::ZoomToFit => text(tkey!("common.rune.zoom_to_fit")),
        Label::ContextMenu => text(tkey!("common.rune.context_menu")),
        Label::MoveUp => text(tkey!("common.rune.move_up")),
        Label::MoveDown => text(tkey!("common.rune.move_down")),
        Label::PreviousMatch => text(tkey!("common.rune.previous_match")),
        Label::NextMatch => text(tkey!("common.rune.next_match")),
        Label::NoMatches => text(tkey!("common.rune.no_matches")),
        Label::MatchCount(current, total) => fill(
            tkey!("common.rune.match_count"),
            &[("current", &current), ("total", &total)],
        ),
        Label::ExpandFold(line) => fill(tkey!("common.rune.expand_fold"), &[("line", &line)]),
        Label::CollapseFold(line) => fill(tkey!("common.rune.collapse_fold"), &[("line", &line)]),
        Label::TextInput => text(tkey!("common.rune.text_input")),
        Label::PasswordInput => text(tkey!("common.rune.password_input")),
        Label::ResizeColumn(column) => {
            fill(tkey!("common.rune.resize_column"), &[("column", &column)])
        }
        Label::ResizeColumnHint => text(tkey!("common.rune.resize_column_hint")),
        Label::Cancel => text(tkey!("common.rune.cancel")),
        // Dictionary names (`Language`), other menus and future labels.
        _ => return None,
    })
}

#[cfg(test)]
#[path = "i18n_tests.rs"]
mod tests;
