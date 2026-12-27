//! Pure SQL and result helpers (port of `src/lib/sql.ts`): identifier quoting,
//! error position mapping, danger labels, result labels and read-only
//! diagnostics. No DOM or async access here.

use db_core::{DangerKind, StatementResult};

use crate::i18n::I18N;
use crate::tokens::format_integer_in;

pub use crate::grid::{
    BooleanUpdateKey, build_boolean_update_sql, build_boolean_update_sql_with,
    build_cell_update_sql_with, quote_ident, quote_ident_with, quote_qualified,
    quote_qualified_with, select_all_sql, select_all_sql_with, sql_string_literal,
    sql_string_literal_with,
};

/// 1-based line/column plus 0-based character offset into the scanned text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineCol {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number in characters.
    pub col: usize,
    /// 0-based character offset into the scanned text.
    pub offset: usize,
}

/// Map a 0-based character offset to a 1-based line/column pair.
pub fn line_col_at_offset(text: &str, offset: usize) -> LineCol {
    let char_count = text.chars().count();
    let clamped = offset.min(char_count);
    let mut line = 1usize;
    let mut line_start = 0usize;
    for (index, ch) in text.chars().take(clamped).enumerate() {
        if ch == '\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    LineCol {
        line,
        col: clamped - line_start + 1,
        offset: clamped,
    }
}

/// Map a 1-based `position` reported by the backend for the executed SQL (the
/// selection when non-empty, otherwise the whole editor document) to a line and
/// column plus a 0-based character offset in the full editor document.
///
/// With a selection (`base_offset > 0`), line/column are computed in `full_sql`
/// so they match the editor gutter; otherwise in `executed_sql` itself.
pub fn resolve_executed_position(
    full_sql: &str,
    executed_sql: &str,
    base_offset: usize,
    position: i64,
) -> Option<LineCol> {
    if position < 1 {
        return None;
    }
    let position = position as usize;
    let executed_len = executed_sql.chars().count();
    let executed_offset = (position - 1).min(executed_len);
    if base_offset == 0 {
        return Some(line_col_at_offset(executed_sql, executed_offset));
    }
    let start = base_offset.min(full_sql.chars().count());
    Some(line_col_at_offset(full_sql, start + executed_offset))
}

/// Resolve a backend character position to a byte offset in `full_sql`, along
/// with its line/column. Editor selections and carets are byte-offset based.
pub fn resolve_executed_position_bytes(
    full_sql: &str,
    executed_sql: &str,
    base_offset_bytes: usize,
    position: i64,
) -> Option<(LineCol, usize)> {
    if position < 1 {
        return None;
    }
    let executed_chars = executed_sql.chars().count();
    let executed_char = (position as usize - 1).min(executed_chars);
    let executed_byte = char_to_byte_offset(executed_sql, executed_char);
    let absolute_byte = if base_offset_bytes == 0 {
        executed_byte.min(full_sql.len())
    } else {
        (base_offset_bytes + executed_byte).min(full_sql.len())
    };
    let (line, col) = line_col_at_byte(full_sql, absolute_byte);
    Some((
        LineCol {
            line,
            col,
            offset: absolute_byte,
        },
        absolute_byte,
    ))
}

/// 1-based line/column for a byte offset in `text`.
pub fn line_col_at_byte(text: &str, byte_offset: usize) -> (usize, usize) {
    let mut clamped = byte_offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    let mut line = 1usize;
    let mut line_start = 0usize;
    for (index, ch) in text[..clamped].char_indices() {
        if ch == '\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    let col = text[line_start..clamped].chars().count() + 1;
    (line, col)
}

/// Byte offset of a 0-based character offset in `text`.
pub fn char_to_byte_offset(text: &str, char_offset: usize) -> usize {
    text.char_indices()
        .nth(char_offset)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

/// Human label for a dangerous-statement kind.
pub fn danger_kind_label(kind: DangerKind) -> &'static str {
    danger_kind_label_in(I18N.locale(), kind)
}

/// [`danger_kind_label`] in `locale`.
pub fn danger_kind_label_in(locale: usize, kind: DangerKind) -> &'static str {
    let key = match kind {
        DangerKind::Drop => return "DROP",
        DangerKind::Truncate => return "TRUNCATE",
        DangerKind::DeleteWithoutWhere => tkey!("common.statement.delete_without_where"),
        DangerKind::UpdateWithoutWhere => tkey!("common.statement.update_without_where"),
    };
    I18N.text_in(locale, key)
}

/// Sub-tab label for one statement result: `Result 2 (UPDATE 3)`.
pub fn statement_result_label(result: &StatementResult, index: usize) -> String {
    statement_result_label_in(I18N.locale(), result, index)
}

/// [`statement_result_label`] in `locale`.
pub fn statement_result_label_in(locale: usize, result: &StatementResult, index: usize) -> String {
    let n = index + 1;
    match result {
        StatementResult::Rows {
            statement_index: _,
            result,
        } => {
            let suffix = if result.has_more { "+" } else { "" };
            let rows = format!("{}{suffix}", result.row_count);
            let template = I18N.text_in(locale, tkey!("common.statement.result_rows"));
            rune_i18n::render(template, &[("number", &n), ("rows", &rows)])
        }
        StatementResult::Command {
            statement_index: _,
            tag,
            rows_affected: _,
        } => {
            let template = I18N.text_in(locale, tkey!("common.statement.result_command"));
            rune_i18n::render(template, &[("number", &n), ("tag", tag)])
        }
    }
}

/// Parsed backend read-only violation message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOnlyViolationInfo {
    /// Zero-based statement index as reported by the backend.
    pub statement_index: usize,
    pub reason: String,
}

/// Parse the backend `readOnlyViolation` message:
/// `statement <index> is not allowed in read-only mode: <reason>`.
pub fn parse_read_only_violation(message: &str) -> Option<ReadOnlyViolationInfo> {
    let trimmed = message.trim();
    let rest = trimmed.strip_prefix("statement ")?;
    let colon = rest.find(':')?;
    let (before, after) = rest.split_at(colon);
    let index_text = before
        .strip_suffix(" is not allowed in read-only mode")
        .or_else(|| {
            // Allow optional whitespace between the phrase and the colon.
            before
                .trim_end()
                .strip_suffix(" is not allowed in read-only mode")
        })?;
    let statement_index = index_text.trim().parse::<usize>().ok()?;
    let reason = after.trim_start_matches(':').trim().to_string();
    Some(ReadOnlyViolationInfo {
        statement_index,
        reason,
    })
}

/// 1-based display number for a zero-based statement index.
pub fn statement_number(statement_index: usize) -> usize {
    statement_index + 1
}

/// Message for `timeout` errors, including the configured limit when known.
pub fn timeout_message(timeout_ms: Option<u64>) -> String {
    timeout_message_in(I18N.locale(), timeout_ms)
}

/// [`timeout_message`] in `locale`.
pub fn timeout_message_in(locale: usize, timeout_ms: Option<u64>) -> String {
    match timeout_ms.filter(|&ms| ms > 0) {
        Some(ms) => {
            let template = I18N.text_in(locale, tkey!("common.statement.timeout_after"));
            let ms = format_integer_in(locale, ms as i64);
            rune_i18n::render(template, &[("ms", &ms)])
        }
        None => I18N
            .text_in(locale, tkey!("common.statement.timeout"))
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::{ResultColumn, ResultSet};

    fn rows_result(row_count: u64, has_more: bool) -> StatementResult {
        StatementResult::Rows {
            statement_index: 0,
            result: ResultSet {
                columns: vec![ResultColumn {
                    name: "id".into(),
                    type_name: None,
                }],
                rows: Vec::new(),
                truncated_cells: Vec::new(),
                row_count,
                has_more,
            },
        }
    }

    #[test]
    fn identifier_quoting() {
        assert_eq!(quote_ident("users"), "\"users\"");
        assert_eq!(quote_ident("we\"ird"), "\"we\"\"ird\"");
        assert_eq!(quote_ident("a\"\"b"), "\"a\"\"\"\"b\"");
        assert_eq!(
            quote_qualified("my\"schema", "order items"),
            "\"my\"\"schema\".\"order items\""
        );
        assert_eq!(
            select_all_sql(&db_core::TableRef {
                schema: "public".into(),
                name: "orders".into(),
            }),
            "SELECT * FROM \"public\".\"orders\""
        );
        assert_eq!(sql_string_literal("plain"), "'plain'");
        assert_eq!(sql_string_literal("O'Brien"), "'O''Brien'");
        assert_eq!(sql_string_literal("''"), "''''''");
    }

    #[test]
    fn mysql_dialect_uses_backticks_for_generated_sql() {
        let dialect = db_core::DbKind::MySql.dialect();
        assert_eq!(
            select_all_sql_with(
                &db_core::TableRef {
                    schema: "app".into(),
                    name: "orders".into(),
                },
                dialect
            )
            .unwrap(),
            "SELECT * FROM `app`.`orders`"
        );
    }

    #[test]
    fn boolean_update_sql() {
        assert_eq!(
            build_boolean_update_sql(
                "public",
                "orders",
                "is_active",
                true,
                &[BooleanUpdateKey {
                    column: "id".into(),
                    value: "42".into(),
                }]
            )
            .unwrap(),
            "UPDATE \"public\".\"orders\" SET \"is_active\" = TRUE WHERE \"id\" = '42'"
        );
        assert_eq!(
            build_boolean_update_sql(
                "public",
                "orders",
                "is_active",
                false,
                &[BooleanUpdateKey {
                    column: "id".into(),
                    value: "42".into(),
                }]
            )
            .unwrap(),
            "UPDATE \"public\".\"orders\" SET \"is_active\" = FALSE WHERE \"id\" = '42'"
        );
        assert_eq!(
            build_boolean_update_sql(
                "my\"schema",
                "order items",
                "is\"active",
                true,
                &[
                    BooleanUpdateKey {
                        column: "tenant_id".into(),
                        value: "O'Brien".into(),
                    },
                    BooleanUpdateKey {
                        column: "id".into(),
                        value: "7".into(),
                    },
                ]
            )
            .unwrap(),
            "UPDATE \"my\"\"schema\".\"order items\" SET \"is\"\"active\" = TRUE WHERE \"tenant_id\" = 'O''Brien' AND \"id\" = '7'"
        );
        assert!(build_boolean_update_sql("public", "orders", "is_active", true, &[]).is_err());
    }

    #[test]
    fn line_col_at_offset_reports_one_based_line_and_column() {
        let sql = "SELECT 1;\nSELECT *\nFROM t";
        assert_eq!(
            line_col_at_offset(sql, 0),
            LineCol {
                line: 1,
                col: 1,
                offset: 0
            }
        );
        assert_eq!(
            line_col_at_offset(sql, 7),
            LineCol {
                line: 1,
                col: 8,
                offset: 7
            }
        );
        assert_eq!(
            line_col_at_offset(sql, 10),
            LineCol {
                line: 2,
                col: 1,
                offset: 10
            }
        );
        let len = sql.chars().count();
        assert_eq!(
            line_col_at_offset(sql, len),
            LineCol {
                line: 3,
                col: 7,
                offset: len
            }
        );
        assert_eq!(
            line_col_at_offset("abc", 0),
            LineCol {
                line: 1,
                col: 1,
                offset: 0
            }
        );
        assert_eq!(
            line_col_at_offset("abc", 99),
            LineCol {
                line: 1,
                col: 4,
                offset: 3
            }
        );
    }

    #[test]
    fn resolve_executed_position_maps_document_and_selection() {
        let full_sql = "SELECT 1;\nSELECT * FROM missing_table;";
        assert_eq!(
            resolve_executed_position(full_sql, full_sql, 0, 7),
            Some(LineCol {
                line: 1,
                col: 7,
                offset: 6
            })
        );
        assert_eq!(
            resolve_executed_position(full_sql, full_sql, 0, 16),
            Some(LineCol {
                line: 2,
                col: 6,
                offset: 15
            })
        );
        let base_offset = full_sql.find("SELECT *").unwrap();
        let selected = "SELECT * FROM missing_table";
        let position = (selected.find("missing_table").unwrap() + 1) as i64;
        assert_eq!(
            resolve_executed_position(full_sql, selected, base_offset, position),
            Some(LineCol {
                line: 2,
                col: 15,
                offset: full_sql.find("missing_table").unwrap()
            })
        );
        assert_eq!(resolve_executed_position(full_sql, full_sql, 0, 0), None);
    }

    #[test]
    fn resolve_executed_position_bytes_finds_the_editor_caret() {
        let full_sql = "SELECT 1;\nSELECT * FROM missing_table;";
        let base = full_sql.find("SELECT *").unwrap();
        let selected = "SELECT * FROM missing_table";
        let position = (selected.find("missing_table").unwrap() + 1) as i64;
        let (line_col, byte) =
            resolve_executed_position_bytes(full_sql, selected, base, position).unwrap();
        assert_eq!(line_col.line, 2);
        assert_eq!(line_col.col, 15);
        assert_eq!(byte, full_sql.find("missing_table").unwrap());
    }

    #[test]
    fn result_labels() {
        assert_eq!(
            statement_result_label(&rows_result(500, true), 0),
            "Result 1 (rows 500+)"
        );
        assert_eq!(
            statement_result_label(
                &StatementResult::Command {
                    statement_index: 1,
                    tag: "UPDATE 3".into(),
                    rows_affected: Some(3),
                },
                1
            ),
            "Result 2 (UPDATE 3)"
        );
        assert_eq!(danger_kind_label(DangerKind::Drop), "DROP");
        assert_eq!(danger_kind_label(DangerKind::Truncate), "TRUNCATE");
        assert_eq!(
            danger_kind_label(DangerKind::DeleteWithoutWhere),
            "DELETE without WHERE"
        );
        assert_eq!(
            danger_kind_label(DangerKind::UpdateWithoutWhere),
            "UPDATE without WHERE"
        );
    }

    #[test]
    fn german_labels() {
        use crate::i18n::DE;
        assert_eq!(
            statement_result_label_in(DE, &rows_result(500, true), 0),
            "Ergebnis 1 (Zeilen 500+)"
        );
        assert_eq!(danger_kind_label_in(DE, DangerKind::Drop), "DROP");
        assert_eq!(
            danger_kind_label_in(DE, DangerKind::DeleteWithoutWhere),
            "DELETE ohne WHERE"
        );
        assert_eq!(
            danger_kind_label_in(DE, DangerKind::UpdateWithoutWhere),
            "UPDATE ohne WHERE"
        );
        assert_eq!(
            timeout_message_in(DE, Some(30_000)),
            "Zeitlimit der Anweisung überschritten (30.000 ms)"
        );
        assert_eq!(
            timeout_message_in(DE, None),
            "Zeitlimit der Anweisung überschritten"
        );
    }

    #[test]
    fn read_only_violations_parse_backend_messages() {
        let parsed = parse_read_only_violation(
            "statement 2 is not allowed in read-only mode: write statement `DELETE` is not allowed in read-only mode",
        )
        .unwrap();
        assert_eq!(parsed.statement_index, 2);
        assert_eq!(
            parsed.reason,
            "write statement `DELETE` is not allowed in read-only mode"
        );
        assert_eq!(
            parse_read_only_violation("relation \"x\" does not exist"),
            None
        );
        assert_eq!(parse_read_only_violation(""), None);
        assert_eq!(statement_number(0), 1);
        assert_eq!(statement_number(4), 5);
    }

    #[test]
    fn timeout_message_includes_configured_limit() {
        assert_eq!(
            timeout_message(Some(30_000)),
            "Statement timeout exceeded (30,000 ms)"
        );
        assert_eq!(
            timeout_message(Some(1500)),
            "Statement timeout exceeded (1,500 ms)"
        );
        assert_eq!(timeout_message(None), "Statement timeout exceeded");
        assert_eq!(timeout_message(Some(0)), "Statement timeout exceeded");
    }
}
