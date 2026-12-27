//! Identifier quoting and LIKE-pattern escaping helpers.

use crate::error::DbError;

/// Quote an SQL identifier for safe interpolation (standard SQL / PostgreSQL
/// double-quote style): wraps it in `"` and doubles embedded `"`.
///
/// Returns [`DbError::InvalidInput`] if the identifier contains a NUL byte,
/// which PostgreSQL cannot represent in identifiers.
///
/// Deviation from the original sketch: returns `Result` instead of `String`
/// so NUL rejection is an error instead of a panic.
pub fn quote_ident(ident: &str) -> Result<String, DbError> {
    if ident.contains('\0') {
        return Err(DbError::InvalidInput(
            "identifier must not contain NUL bytes".into(),
        ));
    }
    let mut out = String::with_capacity(ident.len() + 2);
    out.push('"');
    for ch in ident.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}

/// Escape a literal string for use inside a `LIKE` / `ILIKE` pattern when the
/// pattern uses `ESCAPE '\'`. Escapes `\`, `%` and `_` with a backslash.
pub fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_simple_identifier() {
        assert_eq!(quote_ident("users").unwrap(), "\"users\"");
    }

    #[test]
    fn doubles_embedded_quotes() {
        assert_eq!(quote_ident("we\"ird").unwrap(), "\"we\"\"ird\"");
        assert_eq!(quote_ident("\"").unwrap(), "\"\"\"\"");
        assert_eq!(quote_ident("a\"\"b").unwrap(), "\"a\"\"\"\"b\"");
    }

    #[test]
    fn keeps_case_and_special_characters() {
        assert_eq!(quote_ident("MixedCase").unwrap(), "\"MixedCase\"");
        assert_eq!(quote_ident("a b;--").unwrap(), "\"a b;--\"");
        assert_eq!(quote_ident("tabelle_äöü").unwrap(), "\"tabelle_äöü\"");
    }

    #[test]
    fn empty_identifier_is_quoted_but_rejected_by_the_server() {
        assert_eq!(quote_ident("").unwrap(), "\"\"");
    }

    #[test]
    fn rejects_nul_bytes() {
        assert!(matches!(quote_ident("a\0b"), Err(DbError::InvalidInput(_))));
    }

    #[test]
    fn escape_like_escapes_wildcards_and_backslash() {
        assert_eq!(escape_like("plain"), "plain");
        assert_eq!(escape_like("100%"), "100\\%");
        assert_eq!(escape_like("a_b"), "a\\_b");
        assert_eq!(escape_like("c:\\temp"), "c:\\\\temp");
        assert_eq!(escape_like("%_\\"), "\\%\\_\\\\");
    }

    #[test]
    fn escape_like_handles_unicode() {
        assert_eq!(escape_like("ä%ö"), "ä\\%ö");
    }
}
