//! Translation of error messages at display time.
//!
//! The core crates report errors in English. The `errors.prefix.*` and
//! `errors.message.*` entries of the catalog are the English forms of those
//! messages; a raw message is matched against them and rebuilt in the target
//! language. Unmatched text (server, driver and OS messages) stays as it is.

use std::borrow::Cow;
use std::fmt::Display;

use rune_i18n::{Key, Part};

use super::{EN, I18N, KEYS};

/// Raw server text follows this prefix; such a message is never translated.
const DATABASE_PREFIX: &str = "database error: ";

/// Placeholders whose captured text is itself an error message.
const NESTED: [&str; 2] = ["cause", "reason"];

/// `raw` in the current language; English returns the input unchanged.
pub fn localize_error(raw: &str) -> Cow<'_, str> {
    localize_error_in(I18N.locale(), raw)
}

/// [`localize_error`] in `locale`.
pub fn localize_error_in(locale: usize, raw: &str) -> Cow<'_, str> {
    if locale == EN {
        return Cow::Borrowed(raw);
    }
    match translate(locale, raw) {
        Some(text) => Cow::Owned(text),
        None => Cow::Borrowed(raw),
    }
}

/// The keys of one group of the `errors` layer.
fn keys_of(group: &'static str) -> impl Iterator<Item = Key> {
    KEYS.iter()
        .filter(move |name| name.starts_with(group))
        .map(|name| Key::named(KEYS, name))
}

/// The translation of `raw`; `None` when nothing of it is known.
fn translate(locale: usize, raw: &str) -> Option<String> {
    if raw.starts_with(DATABASE_PREFIX) {
        return None;
    }
    // Prefixes first: a message template starting with a placeholder would
    // otherwise swallow them.
    for key in keys_of("errors.prefix.") {
        let Some(prefix) = I18N.text_in(EN, key).strip_suffix("{{cause}}") else {
            continue;
        };
        if let Some(rest) = raw.strip_prefix(prefix) {
            let rest = localize_error_in(locale, rest);
            let template = I18N.text_in(locale, key);
            return Some(rune_i18n::render(template, &[("cause", &rest)]));
        }
    }
    // The matching template with the most literal characters wins.
    let (_, key, captures) = keys_of("errors.message.")
        .filter_map(|key| {
            let parts: Vec<Part<'static>> = rune_i18n::parts(I18N.text_in(EN, key)).collect();
            let mut captures = Vec::new();
            capture(&parts, raw, &mut captures).then(|| (literal_len(&parts), key, captures))
        })
        .max_by_key(|(literal, _, _)| *literal)?;
    let values: Vec<(&str, Cow<'_, str>)> = captures
        .into_iter()
        .map(|(name, value)| {
            let value = if NESTED.contains(&name) {
                localize_error_in(locale, value)
            } else {
                Cow::Borrowed(value)
            };
            (name, value)
        })
        .collect();
    let args: Vec<(&str, &dyn Display)> = values
        .iter()
        .map(|(name, value)| (*name, value as &dyn Display))
        .collect();
    Some(rune_i18n::render(I18N.text_in(locale, key), &args))
}

/// The number of fixed characters of a template.
fn literal_len(parts: &[Part<'_>]) -> usize {
    parts
        .iter()
        .map(|part| match part {
            Part::Text(text) => text.len(),
            Part::Arg(_) => 0,
        })
        .sum()
}

/// Whether the whole of `raw` has the form of `parts`; collects the text of
/// each placeholder, preferring the shortest.
fn capture<'t, 'r>(
    parts: &[Part<'t>],
    raw: &'r str,
    captures: &mut Vec<(&'t str, &'r str)>,
) -> bool {
    match parts {
        [] => raw.is_empty(),
        [Part::Text(text), rest @ ..] => raw
            .strip_prefix(text)
            .is_some_and(|raw| capture(rest, raw, captures)),
        [Part::Arg(name), rest @ ..] => {
            let ends = raw.char_indices().map(|(end, _)| end).chain([raw.len()]);
            for end in ends {
                let mark = captures.len();
                captures.push((name, &raw[..end]));
                if capture(rest, &raw[end..], captures) {
                    return true;
                }
                captures.truncate(mark);
            }
            false
        }
    }
}

#[cfg(test)]
#[path = "errors_tests.rs"]
mod tests;
