//! Driver-agnostic data transfer objects (DTOs).
//!
//! Every serializable DTO uses `camelCase` field names on the wire. All cell
//! values are transported as text; `None` represents SQL `NULL`.

use serde::{Deserialize, Serialize};

use crate::config::AccessMode;
use crate::kind::DbKind;

/// Basic information about the connected server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub kind: DbKind,
    /// Server version string (PostgreSQL: `server_version`, e.g. `"18.1"`).
    pub version: String,
    pub database: String,
    pub user: String,
    pub access_mode: AccessMode,
}

/// A schema / namespace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaInfo {
    pub name: String,
    pub owner: Option<String>,
    pub is_system: bool,
}

/// The kind of a relation listed by `list_tables`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TableKind {
    Table,
    PartitionedTable,
    View,
    MaterializedView,
    ForeignTable,
}

/// A relation (table, view, ...) inside a schema.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableInfo {
    pub schema: String,
    pub name: String,
    pub kind: TableKind,
    /// Planner row estimate; `None` when unknown (`reltuples < 0`).
    pub estimated_rows: Option<i64>,
    /// Total on-disk size in bytes (table + indexes + TOAST); `None` for views /
    /// foreign tables or when unknown.
    #[serde(default)]
    pub size_bytes: Option<i64>,
    pub comment: Option<String>,
}

/// Fully qualified reference to a relation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableRef {
    pub schema: String,
    pub name: String,
}

/// The table column a result column is read from unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnSource {
    pub table: TableRef,
    pub column: String,
}

/// A column description from the catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInfo {
    pub ordinal: i32,
    pub name: String,
    /// Formatted SQL type as reported by the database (`format_type()`).
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub is_primary_key: bool,
    /// `"ALWAYS"` / `"BY DEFAULT"` for identity columns.
    pub identity: Option<String>,
    /// `"STORED"` / `"VIRTUAL"` for generated columns.
    pub generated: Option<String>,
    pub comment: Option<String>,
}

/// An index on a table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexInfo {
    pub name: String,
    /// Key columns (or expressions, as rendered by the server).
    pub columns: Vec<String>,
    pub is_unique: bool,
    pub is_primary: bool,
    pub method: String,
    pub definition: String,
}

/// A foreign-key constraint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKeyInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub referenced_schema: String,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
    /// `"NO ACTION"`, `"RESTRICT"`, `"CASCADE"`, `"SET NULL"`, `"SET DEFAULT"`.
    pub on_update: String,
    /// `"NO ACTION"`, `"RESTRICT"`, `"CASCADE"`, `"SET NULL"`, `"SET DEFAULT"`.
    pub on_delete: String,
}

/// Complete structural description of a relation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableSchema {
    pub table: TableInfo,
    pub columns: Vec<ColumnInfo>,
    /// Primary-key column names in key order (empty if no primary key).
    pub primary_key: Vec<String>,
    pub indexes: Vec<IndexInfo>,
    pub foreign_keys: Vec<ForeignKeyInfo>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    Asc,
    Desc,
}

/// One sort column of a [`RowsRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SortSpec {
    pub column: String,
    pub direction: SortDirection,
}

/// Request for one page of rows of a relation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsRequest {
    pub table: TableRef,
    #[serde(default)]
    pub offset: u64,
    pub limit: u32,
    /// Sort columns by priority: later entries order rows that tie on all
    /// earlier ones. Empty means the default order (primary key).
    #[serde(default)]
    pub sort: Vec<SortSpec>,
    /// Case-insensitive substring filter applied to the text form of the row.
    #[serde(default)]
    pub quick_filter: Option<String>,
}

/// A result column (name plus optional type name when known).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultColumn {
    pub name: String,
    pub type_name: Option<String>,
}

/// Tabular result of one row-returning statement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultSet {
    pub columns: Vec<ResultColumn>,
    /// Cell values as text; `None` = SQL NULL.
    pub rows: Vec<Vec<Option<String>>>,
    /// `[row, column]` indices of cells that were cut to the cell limit.
    pub truncated_cells: Vec<[u32; 2]>,
    /// Number of rows actually returned (after limiting).
    pub row_count: u64,
    /// `true` when the statement produced more rows than were returned.
    pub has_more: bool,
}

/// One page of rows for the table browser.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsPage {
    pub result: ResultSet,
    pub offset: u64,
    pub limit: u32,
    pub elapsed_ms: f64,
}

/// A SQL script to execute in the SQL editor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryRequest {
    pub sql: String,
    /// User acknowledged the dangerous-statement warning.
    #[serde(default)]
    pub confirmed_dangerous: bool,
    /// Optional per-request row cap (clamped to the hard cap).
    #[serde(default)]
    pub max_rows: Option<usize>,
}

/// Result of one statement inside [`QueryOutcome`].
///
/// Serialized with an internal `type` tag: `{"type": "rows", ...}` or
/// `{"type": "command", ...}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum StatementResult {
    /// A row-returning statement (`SELECT`, `VALUES`, `SHOW`, ...).
    Rows {
        statement_index: usize,
        result: ResultSet,
    },
    /// A statement without a result set (`INSERT`, `UPDATE`, `CREATE`, `BEGIN`, ...).
    Command {
        statement_index: usize,
        /// Command tag (best effort, e.g. `"INSERT 0 5"`, `"CREATE TABLE"`).
        tag: String,
        rows_affected: Option<u64>,
    },
}

/// Complete outcome of executing a SQL script.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryOutcome {
    pub results: Vec<StatementResult>,
    pub elapsed_ms: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_result_uses_type_tag_and_camel_case() {
        let rows = StatementResult::Rows {
            statement_index: 0,
            result: ResultSet {
                columns: vec![ResultColumn {
                    name: "id".into(),
                    type_name: Some("bigint".into()),
                }],
                rows: vec![vec![Some("1".into())], vec![None]],
                truncated_cells: vec![[1, 0]],
                row_count: 2,
                has_more: true,
            },
        };
        let v = serde_json::to_value(&rows).unwrap();
        assert_eq!(v["type"], "rows");
        assert_eq!(v["statementIndex"], 0);
        assert_eq!(v["result"]["rowCount"], 2);
        assert_eq!(v["result"]["hasMore"], true);
        assert_eq!(v["result"]["truncatedCells"][0][0], 1);
        assert_eq!(v["result"]["columns"][0]["typeName"], "bigint");
        let back: StatementResult = serde_json::from_value(v).unwrap();
        assert_eq!(back, rows);

        let cmd = StatementResult::Command {
            statement_index: 1,
            tag: "INSERT 0 2".into(),
            rows_affected: Some(2),
        };
        let v = serde_json::to_value(&cmd).unwrap();
        assert_eq!(v["type"], "command");
        assert_eq!(v["statementIndex"], 1);
        assert_eq!(v["rowsAffected"], 2);
        let back: StatementResult = serde_json::from_value(v).unwrap();
        assert_eq!(back, cmd);
    }

    #[test]
    fn table_kind_and_sort_direction_wire_names() {
        assert_eq!(
            serde_json::to_string(&TableKind::PartitionedTable).unwrap(),
            "\"partitionedTable\""
        );
        assert_eq!(
            serde_json::to_string(&TableKind::MaterializedView).unwrap(),
            "\"materializedView\""
        );
        assert_eq!(
            serde_json::to_string(&SortDirection::Asc).unwrap(),
            "\"asc\""
        );
        assert_eq!(
            serde_json::to_string(&SortDirection::Desc).unwrap(),
            "\"desc\""
        );
    }

    #[test]
    fn rows_request_defaults_optional_fields() {
        let req: RowsRequest =
            serde_json::from_str(r#"{"table":{"schema":"public","name":"t"},"limit":50}"#).unwrap();
        assert_eq!(req.offset, 0);
        assert!(req.sort.is_empty());
        assert!(req.quick_filter.is_none());
    }

    #[test]
    fn query_request_defaults_confirmation() {
        let req: QueryRequest = serde_json::from_str(r#"{"sql":"SELECT 1"}"#).unwrap();
        assert!(!req.confirmed_dangerous);
        assert!(req.max_rows.is_none());
    }
}
