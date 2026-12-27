//! Guards for the message catalog and the sources that feed it.
//!
//! Key and placeholder parity between the languages is checked next to the
//! catalog (`src/i18n_tests.rs`). The source checks here are plain text scans:
//! they see literals written at the call site, not values built elsewhere.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn app_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `(key, message)` of one language, over all layers.
fn catalog(language: &str) -> BTreeMap<String, String> {
    let root = app_dir().join("i18n");
    let read = |path: PathBuf| std::fs::read_to_string(path).expect("catalog file is readable");
    let manifest: serde_json::Value =
        serde_json::from_str(&read(root.join("locales.json"))).expect("locales.json");
    let mut messages = BTreeMap::new();
    for layer in manifest["layers"].as_array().expect("layers") {
        let layer = layer.as_str().expect("layer name");
        let file = root.join(layer).join(format!("{language}.json"));
        let entries: BTreeMap<String, String> =
            serde_json::from_str(&read(file)).expect("flat string object");
        for (key, message) in entries {
            assert!(
                messages.insert(key.clone(), message).is_none(),
                "{key} is defined in two layers"
            );
        }
    }
    messages
}

/// The `.rs` files below `dir` as `(path below dir, code without test modules)`.
fn sources(dir: &Path) -> Vec<(String, String)> {
    fn visit(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).expect("source directory") {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                visit(root, &path, out);
                continue;
            }
            let name = path
                .strip_prefix(root)
                .expect("below root")
                .to_string_lossy()
                .replace('\\', "/");
            let test_file = name.ends_with("tests.rs") || name.ends_with("test_support.rs");
            if name.ends_with(".rs") && !test_file {
                let code = std::fs::read_to_string(&path)
                    .expect("source file")
                    .replace("\r\n", "\n");
                out.push((name, without_test_module(&code).to_owned()));
            }
        }
    }
    let mut out = Vec::new();
    visit(dir, dir, &mut out);
    assert!(!out.is_empty(), "no sources below {}", dir.display());
    out
}

/// Cuts the trailing `#[cfg(test)] mod ...` off a source file.
fn without_test_module(code: &str) -> &str {
    const MARK: &str = "\n#[cfg(test)]\n";
    for (at, _) in code.match_indices(MARK) {
        let item = code[at + MARK.len()..]
            .lines()
            .find(|line| !line.starts_with("#["));
        if item.is_some_and(|line| line.starts_with("mod ")) {
            return &code[..at];
        }
    }
    code
}

/// The offsets just behind each occurrence of `call` in `code`. A `call` that
/// starts with a letter does not match the tail of a longer name.
fn call_sites<'a>(code: &'a str, call: &'a str) -> impl Iterator<Item = usize> + 'a {
    let whole_word = call.starts_with(char::is_alphabetic);
    code.match_indices(call).filter_map(move |(at, _)| {
        let inside_name = code[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        (!(whole_word && inside_name)).then_some(at + call.len())
    })
}

/// The string literal at the start of `code` (after whitespace), unescaped as
/// far as messages need it.
fn literal(code: &str) -> Option<String> {
    let mut chars = code.trim_start().strip_prefix('"')?.chars().peekable();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                // A line continuation swallows the following indentation.
                '\n' => while chars.next_if(|c| c.is_whitespace()).is_some() {},
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
}

/// `format!` / catalog text with every `{..}` / `{{..}}` replaced by `\u{1}`.
fn shape(template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let inner = rest[open..].trim_start_matches('{');
        let Some(close) = inner.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        out.push('\u{1}');
        rest = inner[close..].trim_start_matches('}');
    }
    out.push_str(rest);
    out
}

fn has_letter(shape: &str) -> bool {
    shape.chars().any(char::is_alphabetic)
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

#[test]
fn plural_messages_come_in_pairs() {
    let english = catalog("en");
    for key in english.keys() {
        for (form, other) in [(".one", ".other"), (".other", ".one")] {
            if let Some(base) = key.strip_suffix(form) {
                assert!(
                    english.contains_key(&format!("{base}{other}")),
                    "{key} has no {other} form"
                );
            }
        }
    }
}

#[test]
fn only_known_messages_are_empty() {
    // German ends this sentence with the keys, English too.
    const EMPTY: [&str; 1] = ["sql.idle.intro_after"];
    for language in ["en", "de"] {
        for (key, message) in catalog(language) {
            assert!(
                !message.is_empty() || EMPTY.contains(&key.as_str()),
                "{language}: {key} is empty"
            );
        }
    }
}

#[test]
fn every_key_is_used() {
    let mut used = BTreeSet::new();
    for (_, code) in sources(&app_dir().join("src")) {
        for call in ["t!(", "tf!(", "tkey!("] {
            used.extend(call_sites(&code, call).filter_map(|at| literal(&code[at..])));
        }
        for base in call_sites(&code, "tn!(").filter_map(|at| literal(&code[at..])) {
            used.insert(format!("{base}.one"));
            used.insert(format!("{base}.other"));
        }
    }
    let unused: Vec<String> = catalog("en")
        .into_keys()
        // Matched against raw error text at run time.
        .filter(|key| !key.starts_with("errors.prefix.") && !key.starts_with("errors.message."))
        .filter(|key| !used.contains(key))
        .collect();
    assert!(unused.is_empty(), "unused keys: {unused:#?}");
}

// ---------------------------------------------------------------------------
// Hardcoded UI text
// ---------------------------------------------------------------------------

/// Calls whose first argument is shown (or read out) to the user.
const UI_CALLS: [&str; 11] = [
    "text(",
    ".label(",
    ".help(",
    ".placeholder(",
    ".description(",
    ".title(",
    "Button::new(",
    "MenuItem::new(",
    "Badge::new(",
    "Dialog::new(",
    "micro(",
];

/// Literals that read the same in every language.
const SAME_EVERYWHERE: &[&str] = &[
    // Product and format names.
    "Nullpunkt",
    "PostgreSQL",
    "MySQL",
    "MCP",
    "CSV",
    "JSON",
    // Default export file names.
    "export.csv",
    "export.json",
    // SQL badges and keywords.
    "SQL",
    "NOT NULL",
    "PRIMARY KEY",
    "UNIQUE",
    "IDENTITY",
    "GENERATED",
    "NULL",
    // READ/WRITE style badges and keycaps.
    "RO",
    "RW",
    "PRIMARY",
    "Esc",
    // Units, version numbers and `user@host` summaries.
    "v{}",
    "{}@{} · v{}",
    "{} ms",
];

#[test]
fn ui_calls_take_no_hardcoded_text() {
    let mut found = Vec::new();
    for (file, code) in sources(&app_dir().join("src")) {
        for call in UI_CALLS {
            for mut at in call_sites(&code, call) {
                // `Dialog::new(id, title)`: the title is the second argument.
                if call == "Dialog::new(" {
                    let Some(comma) = code[at..].find(',') else {
                        continue;
                    };
                    at += comma + 1;
                }
                let argument = code[at..].trim_start();
                let argument = argument.strip_prefix("format!(").unwrap_or(argument);
                let Some(value) = literal(argument) else {
                    continue;
                };
                if has_letter(&shape(&value)) && !SAME_EVERYWHERE.contains(&value.as_str()) {
                    let line = code[..at].lines().count();
                    found.push(format!("src/{file}:{line}: {call}{value:?}"));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "untranslated UI text (use t!/tf!, or extend SAME_EVERYWHERE): {found:#?}"
    );
}

// ---------------------------------------------------------------------------
// Error messages of the core crates
// ---------------------------------------------------------------------------

/// Messages that stay English on purpose, as written in the source.
const NEVER_TRANSLATED: &[&str] = &[
    // The server's own message.
    "database error: {message}",
];

/// The message templates the core crates write literally: `#[error("..")]`
/// attributes and `DbError::Variant("..")` / `DbError::Variant(format!(".."))`.
fn core_messages() -> Vec<(String, String)> {
    let mut found = Vec::new();
    for krate in ["db-core", "app-core"] {
        for (file, code) in sources(&app_dir().join("..").join(krate).join("src")) {
            let attributes = call_sites(&code, "#[error(");
            let constructors = call_sites(&code, "DbError::").filter_map(|at| {
                let rest = &code[at..];
                let open = rest.find(|c: char| !c.is_ascii_alphanumeric())?;
                rest[open..].starts_with('(').then_some(at + open + 1)
            });
            // `reason` of a read-only violation.
            let reasons = call_sites(&code, "reason: ");
            for at in attributes.chain(constructors).chain(reasons) {
                let argument = code[at..].trim_start();
                let argument = argument.strip_prefix("format!(").unwrap_or(argument);
                if let Some(message) = literal(argument) {
                    let line = code[..at].lines().count();
                    found.push((format!("{krate}/src/{file}:{line}"), message));
                }
            }
        }
    }
    found
}

/// Whether `message` has the form of `template`; both are shapes.
fn fits(template: &str, message: &str) -> bool {
    match template.split_once('\u{1}') {
        None => template == message,
        Some((head, tail)) => message.strip_prefix(head).is_some_and(|rest| {
            rest.char_indices()
                .map(|(at, _)| at)
                .chain([rest.len()])
                .any(|at| fits(tail, &rest[at..]))
        }),
    }
}

#[test]
fn core_error_messages_are_in_the_catalog() {
    let templates: Vec<String> = catalog("en")
        .into_iter()
        .filter(|(key, _)| key.starts_with("errors.prefix.") || key.starts_with("errors.message."))
        .map(|(_, message)| shape(&message))
        .collect();
    let messages = core_messages();
    // A changed coding style must not silently empty the scan.
    assert!(messages.len() > 100, "only {} messages", messages.len());

    let missing: Vec<String> = messages
        .into_iter()
        .filter(|(_, message)| !NEVER_TRANSLATED.contains(&message.as_str()))
        .filter(|(_, message)| {
            let message = shape(message);
            // Pure pass-through (`{0}`, `{e}: {cause}`) has nothing to translate.
            has_letter(&message) && !templates.iter().any(|t| fits(t, &message))
        })
        .map(|(at, message)| format!("{at}: {message:?}"))
        .collect();
    assert!(
        missing.is_empty(),
        "add to i18n/errors (or NEVER_TRANSLATED): {missing:#?}"
    );
}
