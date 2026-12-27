//! SQL clauses of a table view (quick filter, sort, paging), shared by the
//! drivers' row fetches and the SQL handed to the editor.

use std::fmt::Write as _;

use crate::dialect::SqlDialect;
use crate::error::DbError;
use crate::ident::escape_like;
use crate::model::{RowsRequest, SortDirection, SortSpec};

/// Escaped `%..%` pattern, None for a missing/empty filter.
pub(crate) fn filter_pattern(req: &RowsRequest) -> Option<String> {
    req.quick_filter
        .as_deref()
        .filter(|filter| !filter.is_empty())
        .map(|filter| format!("%{}%", escape_like(filter)))
}

/// Predicate without `WHERE`; `pattern_sql` is a placeholder or a literal.
pub(crate) fn filter_predicate(
    dialect: SqlDialect,
    columns: &[String],
    pattern_sql: &str,
) -> Result<String, DbError> {
    match dialect {
        // `\` is the LIKE escape character (standard_conforming_strings is on).
        SqlDialect::Postgres => Ok(format!("t::text ILIKE {pattern_sql} ESCAPE '\\'")),
        SqlDialect::MySql => {
            let concat_args = columns
                .iter()
                .map(|column| Ok(format!("t.{}", dialect.quote_ident(column)?)))
                .collect::<Result<Vec<_>, DbError>>()?
                .join(", ");
            Ok(format!(
                "LOWER(CONCAT_WS(' ', {concat_args})) LIKE LOWER({pattern_sql}) ESCAPE '\\\\'"
            ))
        }
    }
}

/// `ORDER BY` terms in priority order: the explicit sort columns, or the
/// primary key ascending when there are none. Terms come without `ORDER BY`.
///
/// NULLs sort last for explicit sorts; MySQL has no `NULLS LAST`, so it orders
/// by `(<col> IS NULL)` first.
pub(crate) fn order_by_parts(
    dialect: SqlDialect,
    sort: &[SortSpec],
    primary_key: &[String],
) -> Result<Vec<String>, DbError> {
    if sort.is_empty() {
        return primary_key
            .iter()
            .map(|column| {
                let quoted = dialect.quote_ident(column)?;
                Ok(match dialect {
                    SqlDialect::Postgres => format!("t.{quoted} ASC NULLS LAST"),
                    SqlDialect::MySql => format!("t.{quoted} ASC"),
                })
            })
            .collect();
    }
    sort.iter()
        .map(|spec| {
            let quoted = dialect.quote_ident(&spec.column)?;
            let direction = match spec.direction {
                SortDirection::Asc => "ASC",
                SortDirection::Desc => "DESC",
            };
            Ok(match dialect {
                SqlDialect::Postgres => format!("t.{quoted} {direction} NULLS LAST"),
                SqlDialect::MySql => format!("(t.{quoted} IS NULL), t.{quoted} {direction}"),
            })
        })
        .collect()
}

/// Readable, runnable equivalent of the row fetch.
///
/// Unlike the fetch it selects `*` without cell truncation or the extra probe
/// row, and inlines the quick filter, limit and offset instead of binding them.
pub fn editor_rows_sql(
    dialect: SqlDialect,
    req: &RowsRequest,
    columns: &[String],
    primary_key: &[String],
) -> Result<String, DbError> {
    if let Some(spec) = req.sort.iter().find(|spec| !columns.contains(&spec.column)) {
        return Err(DbError::InvalidInput(format!(
            "unknown sort column `{}` for {}.{}",
            spec.column, req.table.schema, req.table.name
        )));
    }

    let mut sql = format!(
        "SELECT *\nFROM {} AS t",
        dialect.quote_qualified(&req.table.schema, &req.table.name)?
    );
    if let Some(pattern) = filter_pattern(req) {
        let literal = dialect.string_literal(&pattern);
        let predicate = filter_predicate(dialect, columns, &literal)?;
        let _ = write!(sql, "\nWHERE {predicate}");
    }
    let order_parts = order_by_parts(dialect, &req.sort, primary_key)?;
    if !order_parts.is_empty() {
        let _ = write!(sql, "\nORDER BY {}", order_parts.join(", "));
    }
    // The fetch never asks for fewer than one row.
    let _ = write!(sql, "\nLIMIT {}", req.limit.max(1));
    if req.offset > 0 {
        let _ = write!(sql, " OFFSET {}", req.offset);
    }
    sql.push(';');
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TableRef;
    use crate::sql_guard::{check_read_only_with, split_statements_with};

    const DIALECTS: [SqlDialect; 2] = [SqlDialect::Postgres, SqlDialect::MySql];

    fn spec(column: &str, direction: SortDirection) -> SortSpec {
        SortSpec {
            column: column.into(),
            direction,
        }
    }

    fn names(columns: &[&str]) -> Vec<String> {
        columns.iter().map(|column| column.to_string()).collect()
    }

    fn request() -> RowsRequest {
        RowsRequest {
            table: TableRef {
                schema: "public".into(),
                name: "orders".into(),
            },
            offset: 0,
            limit: 500,
            sort: Vec::new(),
            quick_filter: None,
        }
    }

    fn build(dialect: SqlDialect, req: &RowsRequest, pk: &[&str]) -> String {
        editor_rows_sql(dialect, req, &names(&["id", "status"]), &names(pk)).expect("sql")
    }

    #[test]
    fn order_by_keeps_sort_priority_and_defaults_to_primary_key() {
        let pk = names(&["id"]);
        let sort = [
            spec("b", SortDirection::Desc),
            spec("a", SortDirection::Asc),
        ];
        let dialect = SqlDialect::Postgres;
        assert_eq!(
            order_by_parts(dialect, &sort, &pk).unwrap(),
            vec!["t.\"b\" DESC NULLS LAST", "t.\"a\" ASC NULLS LAST"]
        );
        assert_eq!(
            order_by_parts(dialect, &[], &pk).unwrap(),
            vec!["t.\"id\" ASC NULLS LAST"]
        );
        assert!(order_by_parts(dialect, &[], &[]).unwrap().is_empty());
    }

    #[test]
    fn editor_sql_full_output() {
        let mut req = request();
        req.offset = 500;
        req.sort = vec![spec("status", SortDirection::Desc)];
        req.quick_filter = Some("a_b".into());
        assert_eq!(
            build(SqlDialect::Postgres, &req, &["id"]),
            r#"SELECT *
FROM "public"."orders" AS t
WHERE t::text ILIKE '%a\_b%' ESCAPE '\'
ORDER BY t."status" DESC NULLS LAST
LIMIT 500 OFFSET 500;"#
        );
        assert_eq!(
            build(SqlDialect::MySql, &req, &["id"]),
            r"SELECT *
FROM `public`.`orders` AS t
WHERE LOWER(CONCAT_WS(' ', t.`id`, t.`status`)) LIKE LOWER('%a\\_b%') ESCAPE '\\'
ORDER BY (t.`status` IS NULL), t.`status` DESC
LIMIT 500 OFFSET 500;"
        );
    }

    #[test]
    fn editor_sql_keeps_multi_sort_order() {
        let mut req = request();
        req.sort = vec![
            spec("status", SortDirection::Desc),
            spec("id", SortDirection::Asc),
        ];
        assert_eq!(
            build(SqlDialect::Postgres, &req, &["id"]),
            "SELECT *\nFROM \"public\".\"orders\" AS t\n\
             ORDER BY t.\"status\" DESC NULLS LAST, t.\"id\" ASC NULLS LAST\nLIMIT 500;"
        );
        assert_eq!(
            build(SqlDialect::MySql, &req, &["id"]),
            "SELECT *\nFROM `public`.`orders` AS t\n\
             ORDER BY (t.`status` IS NULL), t.`status` DESC, (t.`id` IS NULL), t.`id` ASC\n\
             LIMIT 500;"
        );
    }

    #[test]
    fn editor_sql_primary_key_fallback_and_none() {
        let mut req = request();
        // An empty filter and offset 0 leave no clause behind.
        req.quick_filter = Some(String::new());
        assert_eq!(
            build(SqlDialect::Postgres, &req, &["id", "status"]),
            "SELECT *\nFROM \"public\".\"orders\" AS t\n\
             ORDER BY t.\"id\" ASC NULLS LAST, t.\"status\" ASC NULLS LAST\nLIMIT 500;"
        );
        assert_eq!(
            build(SqlDialect::MySql, &req, &["id", "status"]),
            "SELECT *\nFROM `public`.`orders` AS t\nORDER BY t.`id` ASC, t.`status` ASC\n\
             LIMIT 500;"
        );
        assert_eq!(
            build(SqlDialect::Postgres, &req, &[]),
            "SELECT *\nFROM \"public\".\"orders\" AS t\nLIMIT 500;"
        );
        assert_eq!(
            build(SqlDialect::MySql, &req, &[]),
            "SELECT *\nFROM `public`.`orders` AS t\nLIMIT 500;"
        );
    }

    #[test]
    fn editor_sql_hostile_filters_stay_one_read_only_statement() {
        for filter in ["O'Brien", "a_b%", r"c:\temp", r"\'; DROP TABLE x; --"] {
            for dialect in DIALECTS {
                let mut req = request();
                req.quick_filter = Some(filter.into());
                let sql = build(dialect, &req, &["id"]);
                assert_eq!(split_statements_with(&sql, dialect).len(), 1, "{sql}");
                check_read_only_with(&sql, dialect).expect(&sql);
            }
        }
    }

    #[test]
    fn editor_sql_quotes_hostile_identifiers() {
        let mut req = request();
        req.table = TableRef {
            schema: "my\"s`chema".into(),
            name: "a\"; DROP TABLE x; --`".into(),
        };
        req.sort = vec![spec("we\"ir`d", SortDirection::Asc)];
        req.quick_filter = Some("x".into());
        let columns = names(&["we\"ir`d"]);
        for (dialect, table, column) in [
            (
                SqlDialect::Postgres,
                "\"my\"\"s`chema\".\"a\"\"; DROP TABLE x; --`\"",
                "t.\"we\"\"ir`d\"",
            ),
            (
                SqlDialect::MySql,
                "`my\"s``chema`.`a\"; DROP TABLE x; --```",
                "t.`we\"ir``d`",
            ),
        ] {
            let sql = editor_rows_sql(dialect, &req, &columns, &[]).expect("sql");
            assert!(sql.contains(&format!("FROM {table} AS t\n")), "{sql}");
            assert!(sql.contains(column), "{sql}");
            assert_eq!(split_statements_with(&sql, dialect).len(), 1, "{sql}");
            check_read_only_with(&sql, dialect).expect(&sql);
        }
    }

    #[test]
    fn editor_sql_rejects_unknown_sort_column() {
        let mut req = request();
        req.sort = vec![spec("missing", SortDirection::Asc)];
        for dialect in DIALECTS {
            assert!(matches!(
                editor_rows_sql(dialect, &req, &names(&["id"]), &[]),
                Err(DbError::InvalidInput(_))
            ));
        }
    }
}
