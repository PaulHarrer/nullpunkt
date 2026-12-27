//! SQL dialect-aware quoting and literal helpers.
//!
//! PostgreSQL and MySQL differ in how identifiers, string literals and comments
//! are delimited. Everything that builds SQL or parses user SQL goes through
//! this dialect so the PostgreSQL behaviour stays byte-for-byte identical while
//! MySQL gets its own rules (backtick identifiers, backslash-escaped strings).

use crate::error::DbError;
use crate::ident;
use crate::kind::DbKind;

/// The SQL dialect of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SqlDialect {
    Postgres,
    MySql,
}

impl DbKind {
    /// The SQL dialect used for quoting, literals and guardrails.
    ///
    /// `Sqlite` and `Mssql` are placeholders for now and use the PostgreSQL
    /// dialect until their own SQL layers exist.
    pub const fn dialect(self) -> SqlDialect {
        match self {
            DbKind::Postgres => SqlDialect::Postgres,
            DbKind::MySql => SqlDialect::MySql,
            // Placeholders: no SQLite / SQL Server support yet.
            DbKind::Sqlite | DbKind::Mssql => SqlDialect::Postgres,
        }
    }
}

impl SqlDialect {
    /// Quote an SQL identifier for safe interpolation.
    ///
    /// PostgreSQL wraps the identifier in `"` and doubles embedded `"`; MySQL
    /// wraps it in backticks and doubles embedded backticks. Both reject NUL
    /// bytes with [`DbError::InvalidInput`].
    pub fn quote_ident(&self, ident: &str) -> Result<String, DbError> {
        match self {
            SqlDialect::Postgres => ident::quote_ident(ident),
            SqlDialect::MySql => {
                if ident.contains('\0') {
                    return Err(DbError::InvalidInput(
                        "identifier must not contain NUL bytes".into(),
                    ));
                }
                let mut out = String::with_capacity(ident.len() + 2);
                out.push('`');
                for ch in ident.chars() {
                    if ch == '`' {
                        out.push('`');
                    }
                    out.push(ch);
                }
                out.push('`');
                Ok(out)
            }
        }
    }

    /// Quote a `schema.name` reference for use in generated SQL.
    pub fn quote_qualified(&self, schema: &str, name: &str) -> Result<String, DbError> {
        Ok(format!(
            "{}.{}",
            self.quote_ident(schema)?,
            self.quote_ident(name)?
        ))
    }

    /// Format `value` as an SQL string literal.
    ///
    /// PostgreSQL doubles `'` only. MySQL additionally treats `\` as an escape
    /// character by default, so `'`, `\` and NUL are escaped to prevent
    /// injection.
    pub fn string_literal(&self, value: &str) -> String {
        match self {
            SqlDialect::Postgres => format!("'{}'", value.replace('\'', "''")),
            SqlDialect::MySql => {
                let mut out = String::with_capacity(value.len() + 2);
                out.push('\'');
                for ch in value.chars() {
                    match ch {
                        '\'' => out.push_str("''"),
                        '\\' => out.push_str("\\\\"),
                        '\0' => out.push_str("\\0"),
                        other => out.push(other),
                    }
                }
                out.push('\'');
                out
            }
        }
    }

    /// Boolean literal keyword (`TRUE` / `FALSE`) for both dialects.
    pub fn bool_literal(&self, value: bool) -> &'static str {
        if value { "TRUE" } else { "FALSE" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_kind_maps_to_dialect() {
        assert_eq!(DbKind::Postgres.dialect(), SqlDialect::Postgres);
        assert_eq!(DbKind::MySql.dialect(), SqlDialect::MySql);
        assert_eq!(DbKind::Sqlite.dialect(), SqlDialect::Postgres);
        assert_eq!(DbKind::Mssql.dialect(), SqlDialect::Postgres);
    }

    #[test]
    fn postgres_quote_ident_matches_ident_helper() {
        for ident in ["users", "we\"ird", "a\"\"b", "a b;--", "tabelle_äöü", ""] {
            assert_eq!(
                SqlDialect::Postgres.quote_ident(ident).unwrap(),
                ident::quote_ident(ident).unwrap()
            );
        }
        assert_eq!(
            SqlDialect::Postgres.quote_ident("users").unwrap(),
            "\"users\""
        );
        assert_eq!(
            SqlDialect::Postgres
                .quote_ident("a\"; DROP TABLE x; --")
                .unwrap(),
            "\"a\"\"; DROP TABLE x; --\""
        );
    }

    #[test]
    fn mysql_quote_ident_uses_backticks_and_doubles_embedded_backticks() {
        assert_eq!(SqlDialect::MySql.quote_ident("users").unwrap(), "`users`");
        assert_eq!(
            SqlDialect::MySql.quote_ident("we`ird").unwrap(),
            "`we``ird`"
        );
        assert_eq!(SqlDialect::MySql.quote_ident("`").unwrap(), "````");
        assert_eq!(
            SqlDialect::MySql
                .quote_ident("a`; DROP TABLE x; --")
                .unwrap(),
            "`a``; DROP TABLE x; --`"
        );
        // Double quotes are ordinary characters inside backticks.
        assert_eq!(
            SqlDialect::MySql.quote_ident("we\"ird").unwrap(),
            "`we\"ird`"
        );
        assert_eq!(
            SqlDialect::MySql.quote_ident("tabelle_äöü").unwrap(),
            "`tabelle_äöü`"
        );
        assert_eq!(SqlDialect::MySql.quote_ident("").unwrap(), "``");
    }

    #[test]
    fn quote_ident_rejects_nul_bytes_in_both_dialects() {
        for dialect in [SqlDialect::Postgres, SqlDialect::MySql] {
            assert!(matches!(
                dialect.quote_ident("a\0b"),
                Err(DbError::InvalidInput(_))
            ));
        }
    }

    #[test]
    fn quote_qualified_uses_each_dialects_identifier_style() {
        assert_eq!(
            SqlDialect::Postgres
                .quote_qualified("my\"schema", "order items")
                .unwrap(),
            "\"my\"\"schema\".\"order items\""
        );
        assert_eq!(
            SqlDialect::MySql
                .quote_qualified("my`schema", "order items")
                .unwrap(),
            "`my``schema`.`order items`"
        );
        assert!(matches!(
            SqlDialect::MySql.quote_qualified("a", "b\0c"),
            Err(DbError::InvalidInput(_))
        ));
    }

    #[test]
    fn postgres_string_literal_doubles_quotes_only() {
        assert_eq!(SqlDialect::Postgres.string_literal("plain"), "'plain'");
        assert_eq!(SqlDialect::Postgres.string_literal("O'Brien"), "'O''Brien'");
        assert_eq!(SqlDialect::Postgres.string_literal("''"), "''''''");
        // PostgreSQL standard strings treat backslash literally.
        assert_eq!(SqlDialect::Postgres.string_literal("a\\b"), "'a\\b'");
        assert_eq!(
            SqlDialect::Postgres.string_literal("a\\'; DROP TABLE x; --"),
            "'a\\''; DROP TABLE x; --'"
        );
        assert_eq!(SqlDialect::Postgres.string_literal("äöü"), "'äöü'");
    }

    #[test]
    fn mysql_string_literal_escapes_quotes_backslash_and_nul() {
        assert_eq!(SqlDialect::MySql.string_literal("plain"), "'plain'");
        assert_eq!(SqlDialect::MySql.string_literal("O'Brien"), "'O''Brien'");
        assert_eq!(SqlDialect::MySql.string_literal("''"), "''''''");
        assert_eq!(SqlDialect::MySql.string_literal("a\\b"), "'a\\\\b'");
        // The classic MySQL bypass: backslash escapes the closing quote.
        assert_eq!(
            SqlDialect::MySql.string_literal("a\\'; DROP TABLE x; --"),
            "'a\\\\''; DROP TABLE x; --'"
        );
        assert_eq!(SqlDialect::MySql.string_literal("a\0b"), "'a\\0b'");
        assert_eq!(SqlDialect::MySql.string_literal("äöü"), "'äöü'");
        assert_eq!(SqlDialect::MySql.string_literal("we\"ird"), "'we\"ird'");
    }

    #[test]
    fn bool_literal_is_true_or_false_for_both_dialects() {
        for dialect in [SqlDialect::Postgres, SqlDialect::MySql] {
            assert_eq!(dialect.bool_literal(true), "TRUE");
            assert_eq!(dialect.bool_literal(false), "FALSE");
        }
    }
}
