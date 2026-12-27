use app_core::error::CommandError;
use db_core::DbError;

use super::*;
use crate::i18n::DE;
use crate::sql::parse_read_only_violation;

fn german(raw: &str) -> String {
    localize_error_in(DE, raw).into_owned()
}

#[test]
fn a_plain_message_is_translated() {
    assert_eq!(german("query cancelled"), "Abfrage abgebrochen");
    let error = CommandError::SessionNotFound.to_string();
    assert_eq!(german(&error), "Sitzung nicht gefunden");
}

#[test]
fn nested_prefixes_are_translated() {
    let error = DbError::Config("host must not be empty".into()).to_string();
    assert_eq!(
        german(&error),
        "Konfigurationsfehler: Der Host darf nicht leer sein"
    );
    assert_eq!(
        german(&format!("failed to load application state: {error}")),
        "Anwendungszustand konnte nicht geladen werden: \
         Konfigurationsfehler: Der Host darf nicht leer sein"
    );
}

#[test]
fn captured_values_may_contain_the_separator() {
    let error = DbError::Io(
        "cannot read known hosts file `C:\\a: b\\known_hosts`: os error: denied".into(),
    );
    assert_eq!(
        german(&error.to_string()),
        "E/A-Fehler: Datei bekannter Hosts `C:\\a: b\\known_hosts` kann nicht gelesen werden: \
         os error: denied"
    );
}

#[test]
fn the_most_specific_template_wins() {
    let plain = "cannot open SSH channel to db:5432 via jump:22: refused";
    let hinted = format!(
        "{plain}. SSH login succeeded, but the SSH server could not reach the database. \
         Check the database host and port as seen from the SSH server"
    );
    assert!(german(plain).ends_with("kann nicht geöffnet werden: refused"));
    assert!(german(&hinted).contains("refused. Die SSH-Anmeldung war erfolgreich"));
    assert_eq!(
        german("pg_dump exited with status terminated by signal:\npg_dump: error: x"),
        "pg_dump beendet mit Status: durch Signal abgebrochen\npg_dump: error: x"
    );
}

#[test]
fn unknown_and_database_text_passes_through() {
    for raw in [
        "",
        "relation \"x\" does not exist",
        "database error: connection closed",
    ] {
        assert!(matches!(localize_error_in(DE, raw), Cow::Borrowed(text) if text == raw));
    }
    assert_eq!(
        german("connection error: db error: FATAL: nein"),
        "Verbindungsfehler: db error: FATAL: nein"
    );
    assert_eq!(
        german("connection error: authentication failed: query cancelled"),
        "Verbindungsfehler: Authentifizierung fehlgeschlagen: query cancelled"
    );
}

#[test]
fn english_is_unchanged() {
    let raw = "configuration error: host must not be empty";
    assert!(matches!(localize_error_in(EN, raw), Cow::Borrowed(text) if text == raw));
    assert_eq!(localize_error(raw), raw);
}

#[test]
fn every_template_matches_itself() {
    let mut count = 0;
    for key in keys_of("errors.prefix.").chain(keys_of("errors.message.")) {
        let english = I18N.text_in(EN, key);
        assert_eq!(german(english), I18N.text_in(DE, key), "{english}");
        count += 1;
    }
    assert!(count > 100);
}

#[test]
fn a_read_only_violation_keeps_parsing_and_has_a_german_reason() {
    let raw = DbError::ReadOnlyViolation {
        statement_index: 1,
        reason: "write statement `DELETE` is not allowed in read-only mode".into(),
    }
    .to_string();
    let info = parse_read_only_violation(&raw).expect("raw message parses");
    assert_eq!(info.statement_index, 1);
    assert_eq!(
        german(&info.reason),
        "Schreibende Anweisung `DELETE` ist im Modus „Nur Lesen“ nicht erlaubt"
    );
}
