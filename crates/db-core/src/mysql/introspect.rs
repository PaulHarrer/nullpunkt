//! MySQL/MariaDB catalog (`information_schema`) introspection.
//!
//! In MySQL a "schema" and a "database" are the same thing: the schema name in
//! Nullpunkt's DTOs is the database name. All user-supplied names (schema,
//! table) are passed as bound parameters (`?`); catalog names are referenced
//! with an explicit `information_schema.` prefix.

use std::collections::BTreeMap;

use mysql_async::Error as MyError;
use mysql_async::Value;

use super::query_rows;
use crate::dialect::SqlDialect;
use crate::model::{
    ColumnInfo, ForeignKeyInfo, IndexInfo, SchemaInfo, TableInfo, TableKind, TableSchema,
};

/// System databases/schemas hidden unless `include_system` is requested.
const SYSTEM_SCHEMAS: [&str; 4] = ["information_schema", "mysql", "performance_schema", "sys"];

const MYSQL: SqlDialect = SqlDialect::MySql;

/// Whether `name` is one of MySQL's/MariaDB's built-in system schemas.
pub(crate) fn is_system_schema(name: &str) -> bool {
    SYSTEM_SCHEMAS
        .iter()
        .any(|system| name.eq_ignore_ascii_case(system))
}

fn string_param(value: &str) -> Value {
    Value::Bytes(value.as_bytes().to_vec())
}

fn cell(row: &[Option<String>], index: usize) -> Option<String> {
    row.get(index).cloned().flatten()
}

fn cell_parse<T: std::str::FromStr>(row: &[Option<String>], index: usize) -> Option<T> {
    cell(row, index).and_then(|value| value.parse().ok())
}

fn cell_i64(row: &[Option<String>], index: usize) -> Option<i64> {
    let value = cell(row, index)?;
    value
        .parse::<i64>()
        .ok()
        .or_else(|| value.parse::<f64>().ok().map(|value| value as i64))
}

/// List schemas (databases). System schemas are only returned when
/// `include_system` is true.
pub(crate) async fn list_schemas(
    conn: &mut mysql_async::Conn,
    include_system: bool,
) -> Result<Vec<SchemaInfo>, MyError> {
    let rows = query_rows(
        conn,
        "SELECT SCHEMA_NAME AS name \
         FROM information_schema.SCHEMATA \
         ORDER BY SCHEMA_NAME",
        Vec::new(),
    )
    .await?;
    let mut schemas = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(name) = cell(row, 0) else {
            continue;
        };
        let is_system = is_system_schema(&name);
        if is_system && !include_system {
            continue;
        }
        schemas.push(SchemaInfo {
            name,
            owner: None,
            is_system,
        });
    }
    schemas.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(schemas)
}

fn table_kind(table_type: &str) -> TableKind {
    match table_type.trim().to_ascii_uppercase().as_str() {
        "VIEW" | "SYSTEM VIEW" => TableKind::View,
        _ => TableKind::Table,
    }
}

fn table_comment(comment: Option<String>, kind: TableKind) -> Option<String> {
    let comment = comment.filter(|value| !value.is_empty())?;
    if kind == TableKind::View && comment.eq_ignore_ascii_case("VIEW") {
        return None;
    }
    Some(comment)
}

fn table_from_row(schema: &str, row: &[Option<String>]) -> Option<TableInfo> {
    let name = cell(row, 0)?;
    let kind = table_kind(&cell(row, 1).unwrap_or_default());
    let estimated_rows = cell_i64(row, 2);
    let size_bytes = cell_i64(row, 3);
    let comment = table_comment(cell(row, 4), kind);
    Some(TableInfo {
        schema: schema.to_string(),
        name,
        kind,
        estimated_rows,
        size_bytes,
        comment,
    })
}

const TABLE_COLUMNS: &str = "SELECT TABLE_NAME AS name, \
         TABLE_TYPE AS table_type, \
         CASE WHEN TABLE_TYPE = 'BASE TABLE' THEN TABLE_ROWS ELSE NULL END AS estimated_rows, \
         CASE WHEN TABLE_TYPE = 'BASE TABLE' \
              THEN COALESCE(DATA_LENGTH, 0) + COALESCE(INDEX_LENGTH, 0) \
              ELSE NULL END AS size_bytes, \
         TABLE_COMMENT AS comment \
     FROM information_schema.TABLES";

/// List relations in `schema`, ordered by name.
pub(crate) async fn list_tables(
    conn: &mut mysql_async::Conn,
    schema: &str,
) -> Result<Vec<TableInfo>, MyError> {
    let sql = format!("{TABLE_COLUMNS} WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME");
    let rows = query_rows(conn, &sql, vec![string_param(schema)]).await?;
    let mut tables: Vec<TableInfo> = rows
        .iter()
        .filter_map(|row| table_from_row(schema, row))
        .collect();
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(tables)
}

/// Resolve a relation by schema and name; `None` when it does not exist.
pub(crate) async fn find_table(
    conn: &mut mysql_async::Conn,
    schema: &str,
    name: &str,
) -> Result<Option<TableInfo>, MyError> {
    let sql = format!("{TABLE_COLUMNS} WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?");
    let rows = query_rows(conn, &sql, vec![string_param(schema), string_param(name)]).await?;
    Ok(rows.first().and_then(|row| table_from_row(schema, row)))
}

/// Primary-key column names in key order.
pub(crate) async fn fetch_primary_key(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
) -> Result<Vec<String>, MyError> {
    let rows = query_rows(
        conn,
        "SELECT COLUMN_NAME AS name \
         FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND INDEX_NAME = 'PRIMARY' \
         ORDER BY SEQ_IN_INDEX",
        vec![string_param(schema), string_param(table)],
    )
    .await?;
    Ok(rows.iter().filter_map(|row| cell(row, 0)).collect())
}

fn identity_label(extra: &str) -> Option<String> {
    if extra.to_ascii_lowercase().contains("auto_increment") {
        Some("AUTO_INCREMENT".to_string())
    } else {
        None
    }
}

fn generated_label(extra: &str) -> Option<String> {
    let lower = extra.to_ascii_lowercase();
    if lower.contains("virtual") {
        Some("VIRTUAL".to_string())
    } else if lower.contains("stored") || lower.contains("persistent") {
        Some("STORED".to_string())
    } else {
        None
    }
}

/// Columns of a relation in ordinal order. `is_primary_key` is left `false`;
/// callers fill it in from [`fetch_primary_key`].
pub(crate) async fn fetch_columns(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
) -> Result<Vec<ColumnInfo>, MyError> {
    let rows = query_rows(
        conn,
        "SELECT ORDINAL_POSITION AS ordinal, \
                COLUMN_NAME AS name, \
                COLUMN_TYPE AS data_type, \
                IS_NULLABLE AS is_nullable, \
                COLUMN_DEFAULT AS column_default, \
                EXTRA AS extra, \
                COLUMN_COMMENT AS comment \
         FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
         ORDER BY ORDINAL_POSITION",
        vec![string_param(schema), string_param(table)],
    )
    .await?;
    let mut columns = Vec::with_capacity(rows.len());
    for row in &rows {
        let extra = cell(row, 5).unwrap_or_default();
        let comment = cell(row, 6).filter(|value| !value.is_empty());
        columns.push(ColumnInfo {
            ordinal: cell_parse::<i32>(row, 0).unwrap_or(0),
            name: cell(row, 1).unwrap_or_default(),
            data_type: cell(row, 2).unwrap_or_default(),
            nullable: cell(row, 3).is_some_and(|value| value.eq_ignore_ascii_case("YES")),
            default: cell(row, 4),
            is_primary_key: false,
            identity: identity_label(&extra),
            generated: generated_label(&extra),
            comment,
        });
    }
    Ok(columns)
}

fn quote(name: &str) -> String {
    MYSQL
        .quote_ident(name)
        .unwrap_or_else(|_| format!("`{}`", name.replace('`', "``")))
}

struct IndexBuild {
    columns: Vec<String>,
    is_unique: bool,
    method: String,
}

/// Indexes on a relation (primary key first, then by index name).
pub(crate) async fn fetch_indexes(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
) -> Result<Vec<IndexInfo>, MyError> {
    let rows = query_rows(
        conn,
        "SELECT INDEX_NAME AS index_name, \
                NON_UNIQUE AS non_unique, \
                COLUMN_NAME AS column_name, \
                INDEX_TYPE AS index_type \
         FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
         ORDER BY INDEX_NAME, SEQ_IN_INDEX",
        vec![string_param(schema), string_param(table)],
    )
    .await?;
    let mut grouped: BTreeMap<String, IndexBuild> = BTreeMap::new();
    for row in &rows {
        let Some(name) = cell(row, 0) else {
            continue;
        };
        let non_unique = cell_i64(row, 1).unwrap_or(1);
        let column = cell(row, 2).unwrap_or_else(|| "NULL".to_string());
        let method = cell(row, 3).unwrap_or_else(|| "BTREE".to_string());
        let entry = grouped.entry(name).or_insert_with(|| IndexBuild {
            columns: Vec::new(),
            is_unique: false,
            method: String::new(),
        });
        entry.columns.push(column);
        entry.is_unique = non_unique == 0;
        entry.method = method.to_ascii_lowercase();
    }
    let mut indexes: Vec<IndexInfo> = grouped
        .into_iter()
        .map(|(name, build)| {
            let is_primary = name == "PRIMARY";
            let quoted_columns = build
                .columns
                .iter()
                .map(|column| quote(column))
                .collect::<Vec<_>>()
                .join(", ");
            let definition = if is_primary {
                format!("PRIMARY KEY ({quoted_columns})")
            } else {
                let unique = if build.is_unique { "UNIQUE " } else { "" };
                format!(
                    "CREATE {unique}INDEX {} ON {}.{} ({quoted_columns})",
                    quote(&name),
                    quote(schema),
                    quote(table)
                )
            };
            IndexInfo {
                name,
                columns: build.columns,
                is_unique: build.is_unique || is_primary,
                is_primary,
                method: build.method,
                definition,
            }
        })
        .collect();
    indexes.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(indexes)
}

/// Foreign-key constraints of a relation, ordered by constraint name.
pub(crate) async fn fetch_foreign_keys(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
) -> Result<Vec<ForeignKeyInfo>, MyError> {
    let rows = query_rows(
        conn,
        "SELECT k.CONSTRAINT_NAME AS name, \
                k.COLUMN_NAME AS column_name, \
                k.REFERENCED_TABLE_SCHEMA AS ref_schema, \
                k.REFERENCED_TABLE_NAME AS ref_table, \
                k.REFERENCED_COLUMN_NAME AS ref_column, \
                r.UPDATE_RULE AS on_update, \
                r.DELETE_RULE AS on_delete \
         FROM information_schema.KEY_COLUMN_USAGE k \
         JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
           ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
          AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
          AND r.TABLE_NAME = k.TABLE_NAME \
         WHERE k.TABLE_SCHEMA = ? AND k.TABLE_NAME = ? \
           AND k.REFERENCED_TABLE_NAME IS NOT NULL \
         ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
        vec![string_param(schema), string_param(table)],
    )
    .await?;
    let mut grouped: BTreeMap<String, ForeignKeyInfo> = BTreeMap::new();
    for row in &rows {
        let Some(name) = cell(row, 0) else {
            continue;
        };
        let entry = grouped
            .entry(name.clone())
            .or_insert_with(|| ForeignKeyInfo {
                name,
                columns: Vec::new(),
                referenced_schema: cell(row, 2).unwrap_or_default(),
                referenced_table: cell(row, 3).unwrap_or_default(),
                referenced_columns: Vec::new(),
                on_update: cell(row, 5).unwrap_or_else(|| "NO ACTION".to_string()),
                on_delete: cell(row, 6).unwrap_or_else(|| "NO ACTION".to_string()),
            });
        if let Some(column) = cell(row, 1) {
            entry.columns.push(column);
        }
        if let Some(referenced) = cell(row, 4) {
            entry.referenced_columns.push(referenced);
        }
        if let Some(ref_schema) = cell(row, 2) {
            entry.referenced_schema = ref_schema;
        }
        if let Some(ref_table) = cell(row, 3) {
            entry.referenced_table = ref_table;
        }
        if let Some(on_update) = cell(row, 5) {
            entry.on_update = on_update;
        }
        if let Some(on_delete) = cell(row, 6) {
            entry.on_delete = on_delete;
        }
    }
    Ok(grouped.into_values().collect())
}

/// Complete schema of a relation, or `None` when it does not exist.
pub(crate) async fn get_table_schema(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
) -> Result<Option<TableSchema>, MyError> {
    let Some(info) = find_table(conn, schema, table).await? else {
        return Ok(None);
    };
    let primary_key = fetch_primary_key(conn, schema, table).await?;
    let mut columns = fetch_columns(conn, schema, table).await?;
    for column in &mut columns {
        column.is_primary_key = primary_key.contains(&column.name);
    }
    let indexes = fetch_indexes(conn, schema, table).await?;
    let foreign_keys = fetch_foreign_keys(conn, schema, table).await?;
    Ok(Some(TableSchema {
        table: info,
        columns,
        primary_key,
        indexes,
        foreign_keys,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_schema_detection_is_case_insensitive() {
        assert!(is_system_schema("information_schema"));
        assert!(is_system_schema("INFORMATION_SCHEMA"));
        assert!(is_system_schema("mysql"));
        assert!(is_system_schema("performance_schema"));
        assert!(is_system_schema("sys"));
        assert!(!is_system_schema("app"));
        assert!(!is_system_schema("mysql_extra"));
        assert!(!is_system_schema(""));
    }

    #[test]
    fn table_kinds_and_comments() {
        assert_eq!(table_kind("BASE TABLE"), TableKind::Table);
        assert_eq!(table_kind("view"), TableKind::View);
        assert_eq!(table_kind("SYSTEM VIEW"), TableKind::View);
        assert_eq!(
            table_comment(Some("parent table".into()), TableKind::Table),
            Some("parent table".into())
        );
        assert_eq!(table_comment(Some(String::new()), TableKind::Table), None);
        assert_eq!(table_comment(Some("VIEW".into()), TableKind::View), None);
        assert_eq!(
            table_comment(Some("VIEW".into()), TableKind::Table),
            Some("VIEW".into())
        );
    }

    #[test]
    fn extra_labels() {
        assert_eq!(
            identity_label("auto_increment"),
            Some("AUTO_INCREMENT".into())
        );
        assert_eq!(identity_label("DEFAULT_GENERATED"), None);
        assert_eq!(generated_label("STORED GENERATED"), Some("STORED".into()));
        assert_eq!(generated_label("VIRTUAL GENERATED"), Some("VIRTUAL".into()));
        assert_eq!(
            generated_label("PERSISTENT GENERATED"),
            Some("STORED".into())
        );
        assert_eq!(generated_label("DEFAULT_GENERATED"), None);
        assert_eq!(generated_label("on update current_timestamp()"), None);
    }
}
