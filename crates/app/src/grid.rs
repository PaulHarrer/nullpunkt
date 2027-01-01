//! Pure helpers for the data grid (port of `src/lib/grid.ts`, `sql.ts` helpers,
//! `gridPrefs.ts`, `limits.ts` and `format.ts` byte formatting). No Rune types
//! live here so everything is unit-testable without a window.

use crate::i18n::localize_error;
use std::collections::{HashMap, HashSet};

use db_core::{
    AccessMode, ColumnInfo, ForeignKeyInfo, SqlDialect, TableKind, TableRef, TableSchema,
};

pub const GRID_ROW_HEIGHT: f32 = 28.0;
pub const GRID_HEADER_HEIGHT: f32 = 40.0;
pub const GRID_GUTTER_WIDTH: f32 = 44.0;
pub const GRID_MIN_COLUMN_WIDTH: f32 = 56.0;
pub const GRID_MAX_COLUMN_WIDTH: f32 = 720.0;
/// Client-side display cap per cell (the full value stays in memory).
pub const GRID_CELL_DISPLAY_CHARS: usize = 200;
/// Vertical overscan for row virtualization.
pub const GRID_OVERSCAN: usize = 8;
/// More columns than this enable horizontal (column) virtualization.
pub const GRID_COLUMN_VIRTUALIZE_THRESHOLD: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridForeignKey {
    pub schema: String,
    pub table: String,
    pub column: Option<String>,
    /// Every `(local column, referenced column)` pair of the constraint in
    /// constraint order. Empty when the constraint's column lists differ in
    /// length, which makes it unusable for a row query.
    pub pairs: Vec<(String, String)>,
}

/// One cell value of a foreign-key row query, with the type name of its
/// column (needed for MySQL binary and bit literals).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferencedRowValue {
    pub value: Option<String>,
    pub type_name: Option<String>,
}

/// `SELECT * FROM "schema"."table" WHERE "ref" = 'value' AND ...;` selecting
/// the row a foreign key points at. Values are string literals except for
/// MySQL binary columns (`\x<hex>` -> `X'<hex>'`) and bit columns (`b'...'` or
/// digits -> `b'...'`), chosen by column type.
pub fn build_referenced_row_sql(
    foreign_key: &GridForeignKey,
    values: &[ReferencedRowValue],
    dialect: SqlDialect,
) -> Result<String, String> {
    if foreign_key.pairs.is_empty() || values.len() != foreign_key.pairs.len() {
        return Err("foreign key columns are incomplete".into());
    }
    let mut conditions = Vec::with_capacity(foreign_key.pairs.len());
    for ((_, referenced), entry) in foreign_key.pairs.iter().zip(values) {
        let value = entry
            .value
            .as_deref()
            .ok_or_else(|| "referenced key value is NULL".to_string())?;
        conditions.push(format!(
            "{} = {}",
            quote_ident_with(referenced, dialect)?,
            referenced_row_literal(value, entry.type_name.as_deref(), dialect)?
        ));
    }
    Ok(format!(
        "SELECT * FROM {} WHERE {};",
        quote_qualified_with(&foreign_key.schema, &foreign_key.table, dialect)?,
        conditions.join(" AND ")
    ))
}

/// Base MySQL type name without length or modifiers (`binary(16)` ->
/// `binary`), lowercased.
fn mysql_type_base(type_name: Option<&str>) -> Option<String> {
    let type_name = type_name?.trim().to_ascii_lowercase();
    if type_name.is_empty() {
        return None;
    }
    let base = type_name
        .split(|c: char| c == '(' || c.is_whitespace())
        .next()
        .unwrap_or("")
        .trim();
    (!base.is_empty()).then(|| base.to_string())
}

fn referenced_row_literal(
    value: &str,
    type_name: Option<&str>,
    dialect: SqlDialect,
) -> Result<String, String> {
    if dialect == SqlDialect::MySql
        && let Some(base) = mysql_type_base(type_name)
    {
        if matches!(
            base.as_str(),
            "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob"
        ) {
            let Some(hex) = value.strip_prefix("\\x") else {
                return Err("binary value is not hex-prefixed".into());
            };
            if !hex.len().is_multiple_of(2) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("binary value is not valid hex".into());
            }
            return Ok(format!("X'{hex}'"));
        }
        if base == "bit" {
            let bits = value
                .strip_prefix("b'")
                .and_then(|inner| inner.strip_suffix('\''))
                .unwrap_or(value);
            if bits.is_empty() || !bits.bytes().all(|byte| matches!(byte, b'0' | b'1')) {
                return Err("bit value is not binary digits".into());
            }
            return Ok(format!("b'{bits}'"));
        }
    }
    Ok(sql_string_literal_with(value, dialect))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GridColumn {
    pub name: String,
    pub type_name: Option<String>,
    pub is_primary_key: bool,
    pub foreign_key: Option<GridForeignKey>,
}

impl GridColumn {
    pub fn new(name: impl Into<String>, type_name: Option<String>) -> Self {
        Self {
            name: name.into(),
            type_name,
            is_primary_key: false,
            foreign_key: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Numeric detection
// ---------------------------------------------------------------------------

const NUMERIC_WORDS: &[&str] = &[
    "smallint",
    "integer",
    "bigint",
    "int2",
    "int4",
    "int8",
    "int",
    "serial",
    "serial2",
    "serial4",
    "serial8",
    "smallserial",
    "bigserial",
    "decimal",
    "numeric",
    "real",
    "float",
    "float4",
    "float8",
    "double",
];

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// True when a database type name is a numeric type.
pub fn is_numeric_type_name(type_name: Option<&str>) -> bool {
    let Some(type_name) = type_name else {
        return false;
    };
    let trimmed = type_name.trim();
    if trimmed.is_empty() || trimmed.contains('[') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    // `^\s*(money|oid)\b`
    let start = lower.trim_start();
    for prefix in ["money", "oid"] {
        if let Some(rest) = start.strip_prefix(prefix)
            && rest.chars().next().is_none_or(|c| !is_word_char(c))
        {
            return true;
        }
    }
    lower
        .split(|c: char| !is_word_char(c))
        .any(|word| NUMERIC_WORDS.contains(&word))
}

/// True when the text parses as a finite number (empty text does not).
pub fn parses_as_number(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.parse::<f64>().is_ok_and(f64::is_finite)
}

pub type RowValues = Vec<Option<String>>;

/// Per-column numeric alignment flags. Columns with a declared type use the
/// type name; typeless columns are numeric when every sampled non-null value
/// parses as a number and at least one exists.
pub fn detect_numeric_columns(
    columns: &[GridColumn],
    rows: &[RowValues],
    sample_limit: usize,
) -> Vec<bool> {
    columns
        .iter()
        .enumerate()
        .map(|(column_index, column)| {
            if let Some(type_name) = column.type_name.as_deref()
                && !type_name.trim().is_empty()
            {
                return is_numeric_type_name(Some(type_name));
            }
            let limit = rows.len().min(sample_limit);
            let mut seen = 0usize;
            for row in rows.iter().take(limit) {
                let Some(Some(value)) = row.get(column_index) else {
                    continue;
                };
                if !parses_as_number(value) {
                    return false;
                }
                seen += 1;
            }
            seen > 0
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Boolean detection
// ---------------------------------------------------------------------------

/// True when a database type name is a boolean type (arrays excluded).
pub fn is_boolean_type(column: &GridColumn) -> bool {
    is_boolean_type_name(column.type_name.as_deref())
}

pub fn is_boolean_type_name(type_name: Option<&str>) -> bool {
    let Some(type_name) = type_name else {
        return false;
    };
    let trimmed = type_name.trim();
    if trimmed.is_empty() || trimmed.contains('[') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "boolean" || lower == "bool"
}

/// Parse a boolean cell's text form. Accepts Postgres text output ("true" /
/// "false") and simple-protocol output ("t" / "f"); anything else is null.
pub fn boolean_cell_value(value: &str) -> Option<bool> {
    match value {
        "t" | "true" => Some(true),
        "f" | "false" => Some(false),
        _ => None,
    }
}

/// Per-column boolean flags. Columns with a declared type use the type name;
/// typeless columns are boolean when every sampled non-null value is a boolean
/// literal and at least one exists.
pub fn detect_boolean_columns(
    columns: &[GridColumn],
    rows: &[RowValues],
    sample_limit: usize,
) -> Vec<bool> {
    columns
        .iter()
        .enumerate()
        .map(|(column_index, column)| {
            if let Some(type_name) = column.type_name.as_deref()
                && !type_name.trim().is_empty()
            {
                return is_boolean_type_name(Some(type_name));
            }
            let limit = rows.len().min(sample_limit);
            let mut seen = 0usize;
            for row in rows.iter().take(limit) {
                let Some(Some(value)) = row.get(column_index) else {
                    continue;
                };
                if boolean_cell_value(value).is_none() {
                    return false;
                }
                seen += 1;
            }
            seen > 0
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Inline cell editing
// ---------------------------------------------------------------------------

/// True for plain and partitioned tables (views and foreign tables are not
/// editable inline).
pub fn is_editable_table_kind(kind: Option<TableKind>) -> bool {
    matches!(kind, Some(TableKind::Table | TableKind::PartitionedTable))
}

/// True when a column type is text-like for inline editing: committing an
/// empty editor value writes `''` (empty string) instead of `NULL`. Any type
/// name containing `char` or `text` counts (text, varchar, character varying,
/// citext, ...); everything else (jsonb, uuid, numeric, ...) treats an empty
/// value as `NULL`.
pub fn is_text_like_type_name(type_name: Option<&str>) -> bool {
    let Some(type_name) = type_name else {
        return false;
    };
    let lower = type_name.trim().to_ascii_lowercase();
    lower.contains("char") || lower.contains("text")
}

/// True when a column type is a SQL `date` (arrays excluded).
pub fn is_date_type_name(type_name: Option<&str>) -> bool {
    let Some(type_name) = type_name else {
        return false;
    };
    let trimmed = type_name.trim();
    if trimmed.is_empty() || trimmed.contains('[') {
        return false;
    }
    trimmed.eq_ignore_ascii_case("date")
}

/// True when a column type is a timestamp (with or without time zone, with an
/// optional precision), arrays excluded.
pub fn is_timestamp_type_name(type_name: Option<&str>) -> bool {
    let Some(type_name) = type_name else {
        return false;
    };
    let trimmed = type_name.trim();
    if trimmed.is_empty() || trimmed.contains('[') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "timestamptz" || lower.starts_with("timestamp")
}

/// Column types excluded from inline text editing: `bytea` and arrays.
pub fn is_inline_text_excluded_type_name(type_name: &str) -> bool {
    let trimmed = type_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('[') {
        return true;
    }
    trimmed.eq_ignore_ascii_case("bytea") || trimmed.eq_ignore_ascii_case("bytea[]")
}

/// Set of `row:col` numeric cell keys for cells truncated by the backend.
pub fn cell_key(row: usize, col: usize) -> u64 {
    ((row as u64) << 32) | col as u64
}

pub fn truncated_cell_keys(truncated_cells: &[[u32; 2]]) -> HashSet<u64> {
    truncated_cells
        .iter()
        .map(|&[row, col]| cell_key(row as usize, col as usize))
        .collect()
}

pub struct BooleanCellEditContext<'a> {
    pub access_mode: Option<AccessMode>,
    pub schema: Option<&'a TableSchema>,
    pub result_columns: &'a [GridColumn],
    pub rows: &'a [RowValues],
    pub truncated_keys: &'a HashSet<u64>,
}

/// Whether a boolean cell can be toggled inline: read-write session, editable
/// relation kind, complete non-generated boolean target column, every primary
/// key column present in the result with non-null and non-truncated values,
/// and the target cell itself not truncated.
pub fn can_edit_boolean_cell(
    context: &BooleanCellEditContext<'_>,
    row_index: usize,
    col_index: usize,
) -> bool {
    if context.access_mode != Some(AccessMode::ReadWrite) {
        return false;
    }
    let Some(schema) = context.schema else {
        return false;
    };
    if !is_editable_table_kind(Some(schema.table.kind)) {
        return false;
    }
    if schema.primary_key.is_empty() {
        return false;
    }
    let Some(target_column) = context.result_columns.get(col_index) else {
        return false;
    };
    let Some(row) = context.rows.get(row_index) else {
        return false;
    };
    let Some(schema_column) = schema
        .columns
        .iter()
        .find(|column| column.name == target_column.name)
    else {
        return false;
    };
    if schema_column.generated.is_some() {
        return false;
    }
    if !is_boolean_type_name(Some(&schema_column.data_type)) {
        return false;
    }
    if context
        .truncated_keys
        .contains(&cell_key(row_index, col_index))
    {
        return false;
    }
    for primary_key_name in &schema.primary_key {
        let Some(key_index) = context
            .result_columns
            .iter()
            .position(|column| &column.name == primary_key_name)
        else {
            return false;
        };
        let key_value = row.get(key_index).and_then(|value| value.as_ref());
        if key_value.is_none() {
            return false;
        }
        if context
            .truncated_keys
            .contains(&cell_key(row_index, key_index))
        {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Cell display
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TruncatedText {
    pub text: String,
    pub clipped: bool,
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Cut text to at most `max_chars` UTF-16 units without splitting surrogates.
pub fn truncate_text(value: &str, max_chars: usize) -> TruncatedText {
    if max_chars == 0 {
        return TruncatedText {
            text: String::new(),
            clipped: !value.is_empty(),
        };
    }
    if utf16_len(value) <= max_chars {
        return TruncatedText {
            text: value.to_string(),
            clipped: false,
        };
    }
    let mut out = String::new();
    let mut units = 0usize;
    for ch in value.chars() {
        let width = ch.len_utf16();
        if units + width > max_chars {
            break;
        }
        out.push(ch);
        units += width;
    }
    TruncatedText {
        text: out,
        clipped: true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayCell {
    pub text: String,
    /// True when the client-side display cap clipped the text.
    pub clipped: bool,
}

/// Single-line display form of a cell: newlines and tabs become visible
/// symbols, then the text is capped with a trailing ellipsis.
pub fn display_cell(value: &str, max_chars: usize) -> DisplayCell {
    let mut single_line = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                single_line.push('\u{21B5}');
            }
            '\n' => single_line.push('\u{21B5}'),
            '\t' => single_line.push('\u{2192}'),
            other => single_line.push(other),
        }
    }
    let truncated = truncate_text(&single_line, max_chars);
    DisplayCell {
        text: if truncated.clipped {
            format!("{}\u{2026}", truncated.text)
        } else {
            truncated.text
        },
        clipped: truncated.clipped,
    }
}

/// Pretty-printed JSON for object/array values, or `None` when the text is not
/// a JSON object/array. Object key order from the input is preserved, matching
/// `JSON.stringify(JSON.parse(text), null, 2)`.
pub fn pretty_json(value: Option<&str>) -> Option<String> {
    let value = value?;
    let trimmed = value.trim();
    if trimmed.is_empty() || !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    if !parsed.is_object() && !parsed.is_array() {
        return None;
    }
    let mut printer = JsonPrinter {
        src: trimmed.as_bytes(),
        at: 0,
    };
    let mut out = String::new();
    printer.value(&mut out, 0)?;
    Some(out)
}

struct JsonPrinter<'a> {
    src: &'a [u8],
    at: usize,
}

impl JsonPrinter<'_> {
    fn skip_ws(&mut self) {
        while self
            .src
            .get(self.at)
            .is_some_and(|b| b.is_ascii_whitespace())
        {
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.at).copied()
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        self.skip_ws();
        if self.peek()? == byte {
            self.at += 1;
            Some(())
        } else {
            None
        }
    }

    fn scan_string(&mut self) -> Option<&str> {
        self.skip_ws();
        if self.peek()? != b'"' {
            return None;
        }
        let start = self.at;
        self.at += 1;
        let mut escaped = false;
        while let Some(&b) = self.src.get(self.at) {
            self.at += 1;
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                return std::str::from_utf8(&self.src[start..self.at]).ok();
            }
        }
        None
    }

    fn scan_scalar(&mut self) -> Option<&str> {
        self.skip_ws();
        let start = self.at;
        while let Some(&b) = self.src.get(self.at) {
            if b.is_ascii_whitespace() || matches!(b, b',' | b']' | b'}') {
                break;
            }
            self.at += 1;
        }
        if self.at == start {
            return None;
        }
        std::str::from_utf8(&self.src[start..self.at]).ok()
    }

    fn indent(out: &mut String, depth: usize) {
        for _ in 0..depth {
            out.push_str("  ");
        }
    }

    fn value(&mut self, out: &mut String, depth: usize) -> Option<()> {
        self.skip_ws();
        match self.peek()? {
            b'{' => {
                self.at += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.at += 1;
                    out.push_str("{}");
                    return Some(());
                }
                out.push_str("{\n");
                loop {
                    let key = self.scan_string()?.to_string();
                    self.expect(b':')?;
                    Self::indent(out, depth + 1);
                    out.push_str(&key);
                    out.push_str(": ");
                    self.value(out, depth + 1)?;
                    self.skip_ws();
                    match self.peek()? {
                        b',' => {
                            self.at += 1;
                            out.push_str(",\n");
                        }
                        b'}' => {
                            self.at += 1;
                            out.push('\n');
                            Self::indent(out, depth);
                            out.push('}');
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.at += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.at += 1;
                    out.push_str("[]");
                    return Some(());
                }
                out.push_str("[\n");
                loop {
                    Self::indent(out, depth + 1);
                    self.value(out, depth + 1)?;
                    self.skip_ws();
                    match self.peek()? {
                        b',' => {
                            self.at += 1;
                            out.push_str(",\n");
                        }
                        b']' => {
                            self.at += 1;
                            out.push('\n');
                            Self::indent(out, depth);
                            out.push(']');
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'"' => {
                let s = self.scan_string()?.to_string();
                out.push_str(&s);
                Some(())
            }
            _ => {
                let s = self.scan_scalar()?;
                out.push_str(s);
                Some(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Column widths
// ---------------------------------------------------------------------------

fn clamp(value: f32, min: f32, max: f32) -> f32 {
    if !value.is_finite() {
        return min;
    }
    value.min(max).max(min)
}

/// Horizontal room taken by the key icons rendered before the header name
/// (12 px icon + 4 px gap per icon; a foreign-key column shows a key icon and a
/// link icon, and a primary-key-only column shows one key icon).
pub fn grid_column_key_icon_width(column: &GridColumn) -> f32 {
    let icons = if column.foreign_key.is_some() {
        2
    } else {
        usize::from(column.is_primary_key)
    };
    icons as f32 * 16.0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridColumnKeyMeta {
    pub is_primary_key: bool,
    pub foreign_key: Option<GridForeignKey>,
}

/// Map column name -> key flags from table structure metadata.
pub fn build_column_key_lookup(
    columns: &[ColumnInfo],
    foreign_keys: &[ForeignKeyInfo],
) -> HashMap<String, GridColumnKeyMeta> {
    let mut lookup = HashMap::new();
    for column in columns {
        lookup.insert(
            column.name.clone(),
            GridColumnKeyMeta {
                is_primary_key: column.is_primary_key,
                foreign_key: None,
            },
        );
    }
    for fk in foreign_keys {
        let pairs = if fk.columns.len() == fk.referenced_columns.len() {
            fk.columns
                .iter()
                .cloned()
                .zip(fk.referenced_columns.iter().cloned())
                .collect()
        } else {
            Vec::new()
        };
        for (index, column_name) in fk.columns.iter().enumerate() {
            let Some(existing) = lookup.get_mut(column_name) else {
                continue;
            };
            if existing.foreign_key.is_some() {
                continue;
            }
            existing.foreign_key = Some(GridForeignKey {
                schema: fk.referenced_schema.clone(),
                table: fk.referenced_table.clone(),
                column: fk.referenced_columns.get(index).cloned(),
                pairs: pairs.clone(),
            });
        }
    }
    lookup
}

/// Initial width estimate from the header name and optional type name.
pub fn compute_initial_column_width(column: &GridColumn) -> f32 {
    let name_width = column.name.chars().count() as f32 * 8.2 + 40.0;
    let type_name = column.type_name.as_deref().unwrap_or("");
    let type_width = if type_name.is_empty() {
        0.0
    } else {
        type_name.chars().count() as f32 * 6.4 + 40.0
    };
    let max = if is_numeric_type_name(column.type_name.as_deref()) {
        180.0
    } else {
        320.0
    };
    clamp(
        name_width.max(type_width).max(96.0),
        GRID_MIN_COLUMN_WIDTH,
        max,
    )
    .round()
        + grid_column_key_icon_width(column)
}

fn auto_fit_column_width_with<'a>(
    column: &GridColumn,
    sample_limit: usize,
    mut value_at: impl FnMut(usize) -> Option<&'a str>,
) -> f32 {
    let header_chars = column.name.chars().count() as f32;
    let type_chars = column.type_name.as_deref().unwrap_or("").chars().count() as f32;
    let mut max_chars = header_chars.max(type_chars * 0.85).max(6.0);
    for row_index in 0..sample_limit {
        let Some(value) = value_at(row_index) else {
            continue;
        };
        let cell = display_cell(value, 64);
        let length = utf16_len(&cell.text).min(64) as f32;
        if length > max_chars {
            max_chars = length;
        }
    }
    let width = max_chars * 7.6 + 34.0;
    clamp(width, GRID_MIN_COLUMN_WIDTH, 480.0).round() + grid_column_key_icon_width(column)
}

/// Double-click auto-fit: width of the widest sampled display value (capped at
/// 64 characters) or the header, whichever is larger.
pub fn auto_fit_column_width(
    column: &GridColumn,
    column_index: usize,
    rows: &[RowValues],
    sample_limit: usize,
) -> f32 {
    let limit = rows.len().min(sample_limit);
    let header_chars = column.name.chars().count() as f32;
    let type_chars = column.type_name.as_deref().unwrap_or("").chars().count() as f32;
    let mut max_chars = header_chars.max(type_chars * 0.85).max(6.0);
    for row in rows.iter().take(limit) {
        let Some(Some(value)) = row.get(column_index) else {
            continue;
        };
        let cell = display_cell(value, 64);
        let length = utf16_len(&cell.text).min(64) as f32;
        if length > max_chars {
            max_chars = length;
        }
    }
    let width = max_chars * 7.6 + 34.0;
    clamp(width, GRID_MIN_COLUMN_WIDTH, 480.0).round() + grid_column_key_icon_width(column)
}

/// Auto-fit for columnar page data without building row-major copies.
pub fn auto_fit_column_width_from<'a>(
    column: &GridColumn,
    row_count: usize,
    sample_limit: usize,
    value_at: impl FnMut(usize) -> Option<&'a str>,
) -> f32 {
    auto_fit_column_width_with(column, row_count.min(sample_limit), value_at)
}

// ---------------------------------------------------------------------------
// Selection movement
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct GridCoordinate {
    pub row: usize,
    pub col: usize,
}

impl GridCoordinate {
    pub const fn new(row: usize, col: usize) -> Self {
        Self { row, col }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridNavKey {
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    PageUp,
    PageDown,
    Home,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridNavOptions {
    pub row_count: usize,
    pub col_count: usize,
    /// Visible data rows for PageUp/PageDown (at least 1 is used).
    pub page_rows: usize,
    /// Ctrl/Cmd held: Home/End jump to first/last cell of the grid.
    pub ctrl_or_meta: bool,
}

/// Next active cell for a navigation key, clamped to the grid. Returns `None`
/// when the grid has no cells. With no current selection the first cell is
/// chosen.
pub fn move_grid_selection(
    current: Option<GridCoordinate>,
    key: GridNavKey,
    options: GridNavOptions,
) -> Option<GridCoordinate> {
    if options.row_count == 0 || options.col_count == 0 {
        return None;
    }
    let max_row = options.row_count - 1;
    let max_col = options.col_count - 1;
    let Some(current) = current else {
        return Some(GridCoordinate::new(0, 0));
    };
    let clamp_index = |value: isize, max: usize| value.clamp(0, max as isize) as usize;
    let base = GridCoordinate::new(current.row.min(max_row), current.col.min(max_col));
    let page = options.page_rows.max(1) as isize;
    let (mut row, mut col) = (base.row as isize, base.col as isize);
    match key {
        GridNavKey::ArrowUp => row -= 1,
        GridNavKey::ArrowDown => row += 1,
        GridNavKey::ArrowLeft => col -= 1,
        GridNavKey::ArrowRight => col += 1,
        GridNavKey::PageUp => row -= page,
        GridNavKey::PageDown => row += page,
        GridNavKey::Home => {
            if options.ctrl_or_meta {
                row = 0;
                col = 0;
            } else {
                col = 0;
            }
        }
        GridNavKey::End => {
            if options.ctrl_or_meta {
                row = max_row as isize;
                col = max_col as isize;
            } else {
                col = max_col as isize;
            }
        }
    }
    Some(GridCoordinate::new(
        clamp_index(row, max_row),
        clamp_index(col, max_col),
    ))
}

// ---------------------------------------------------------------------------
// SQL helpers (port of `src/lib/sql.ts`)
// ---------------------------------------------------------------------------

/// Quote a PostgreSQL identifier: `"` doubled, wrapped in double quotes.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Dialect-aware identifier quoting (`"..."` for PostgreSQL, backticks for
/// MySQL). Errors when the identifier contains a NUL byte.
pub fn quote_ident_with(name: &str, dialect: SqlDialect) -> Result<String, String> {
    dialect
        .quote_ident(name)
        .map_err(|err| localize_error(&err.to_string()).into_owned())
}

/// Quote a `schema.table` reference for use in generated SQL (PostgreSQL).
pub fn quote_qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// Dialect-aware variant of [`quote_qualified`].
pub fn quote_qualified_with(
    schema: &str,
    name: &str,
    dialect: SqlDialect,
) -> Result<String, String> {
    dialect
        .quote_qualified(schema, name)
        .map_err(|err| localize_error(&err.to_string()).into_owned())
}

/// `SELECT * FROM "schema"."table"` used by table exports (PostgreSQL).
pub fn select_all_sql(table: &TableRef) -> String {
    format!(
        "SELECT * FROM {}",
        quote_qualified(&table.schema, &table.name)
    )
}

/// Dialect-aware variant of [`select_all_sql`].
pub fn select_all_sql_with(table: &TableRef, dialect: SqlDialect) -> Result<String, String> {
    Ok(format!(
        "SELECT * FROM {}",
        quote_qualified_with(&table.schema, &table.name, dialect)?
    ))
}

/// Single-quoted SQL string literal with embedded quotes doubled
/// (PostgreSQL).
pub fn sql_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Dialect-aware variant of [`sql_string_literal`]. MySQL also escapes
/// backslashes and NUL bytes.
pub fn sql_string_literal_with(value: &str, dialect: SqlDialect) -> String {
    dialect.string_literal(value)
}

/// Primary key column/value pair used to locate a row in an inline UPDATE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellUpdateKey {
    pub column: String,
    pub value: String,
}

/// Alias kept for the boolean toggle path and existing callers/tests.
pub type BooleanUpdateKey = CellUpdateKey;

/// Value written by an inline cell UPDATE.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CellUpdateValue {
    Null,
    Bool(bool),
    Text(String),
}

/// `UPDATE "schema"."table" SET "col" = <value> WHERE "pk1" = 'v1' AND ...`
/// used by inline cell edits (PostgreSQL). Text values are single-quoted with
/// embedded quotes doubled; `Null` writes `NULL`.
pub fn build_cell_update_sql(
    schema: &str,
    table: &str,
    column: &str,
    value: CellUpdateValue,
    primary_key: &[CellUpdateKey],
) -> Result<String, String> {
    build_cell_update_sql_with(
        schema,
        table,
        column,
        value,
        primary_key,
        SqlDialect::Postgres,
    )
}

/// Dialect-aware variant of [`build_cell_update_sql`].
pub fn build_cell_update_sql_with(
    schema: &str,
    table: &str,
    column: &str,
    value: CellUpdateValue,
    primary_key: &[CellUpdateKey],
    dialect: SqlDialect,
) -> Result<String, String> {
    if primary_key.is_empty() {
        return Err(t!("errors.cell_update.primary_key_required").into());
    }
    let condition = primary_key
        .iter()
        .map(|entry| {
            Ok(format!(
                "{} = {}",
                quote_ident_with(&entry.column, dialect)?,
                sql_string_literal_with(&entry.value, dialect)
            ))
        })
        .collect::<Result<Vec<_>, String>>()?
        .join(" AND ");
    let assigned = match value {
        CellUpdateValue::Null => "NULL".to_string(),
        CellUpdateValue::Bool(flag) => dialect.bool_literal(flag).to_string(),
        CellUpdateValue::Text(text) => sql_string_literal_with(&text, dialect),
    };
    Ok(format!(
        "UPDATE {} SET {} = {assigned} WHERE {condition}",
        quote_qualified_with(schema, table, dialect)?,
        quote_ident_with(column, dialect)?
    ))
}

/// `UPDATE "schema"."table" SET "col" = TRUE|FALSE WHERE "pk1" = 'v1' AND ...`
/// used by inline boolean toggles (PostgreSQL).
pub fn build_boolean_update_sql(
    schema: &str,
    table: &str,
    column: &str,
    value: bool,
    primary_key: &[BooleanUpdateKey],
) -> Result<String, String> {
    build_boolean_update_sql_with(
        schema,
        table,
        column,
        value,
        primary_key,
        SqlDialect::Postgres,
    )
}

/// Dialect-aware variant of [`build_boolean_update_sql`].
pub fn build_boolean_update_sql_with(
    schema: &str,
    table: &str,
    column: &str,
    value: bool,
    primary_key: &[BooleanUpdateKey],
    dialect: SqlDialect,
) -> Result<String, String> {
    build_cell_update_sql_with(
        schema,
        table,
        column,
        CellUpdateValue::Bool(value),
        primary_key,
        dialect,
    )
}

/// Decide the UPDATE value for a plain text editor commit. Returns `None` when
/// nothing changed (including a NULL cell whose editor is still empty).
/// Text-like types turn an empty editor into `''`; all other types into `NULL`.
pub fn text_cell_update(
    type_name: &str,
    text: &str,
    original: Option<&str>,
) -> Option<CellUpdateValue> {
    let text_like = is_text_like_type_name(Some(type_name));
    if text.is_empty() {
        let original = original?;
        if text_like {
            if original.is_empty() {
                return None;
            }
            return Some(CellUpdateValue::Text(String::new()));
        }
        return Some(CellUpdateValue::Null);
    }
    if original == Some(text) {
        return None;
    }
    Some(CellUpdateValue::Text(text.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::{TableInfo, TableKind};

    fn col(name: &str, data_type: &str) -> ColumnInfo {
        ColumnInfo {
            ordinal: 1,
            name: name.into(),
            data_type: data_type.into(),
            nullable: false,
            default: None,
            is_primary_key: false,
            identity: None,
            generated: None,
            comment: None,
        }
    }

    fn schema(columns: Vec<ColumnInfo>, primary_key: Vec<&str>, kind: TableKind) -> TableSchema {
        TableSchema {
            table: TableInfo {
                schema: "public".into(),
                name: "orders".into(),
                kind,
                estimated_rows: None,
                size_bytes: None,
                comment: None,
            },
            columns,
            primary_key: primary_key.into_iter().map(str::to_string).collect(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
        }
    }

    #[test]
    fn numeric_type_detection() {
        for type_name in [
            "integer",
            "bigint",
            "smallint",
            "int4",
            "numeric(12,2)",
            "decimal",
            "real",
            "double precision",
            "float8",
            "serial",
            "bigserial",
            "money",
            "oid",
        ] {
            assert!(is_numeric_type_name(Some(type_name)), "{type_name}");
        }
        for type_name in [
            "text",
            "character varying(32)",
            "timestamp with time zone",
            "boolean",
            "jsonb",
            "bytea",
            "interval",
            "integer[]",
            "",
        ] {
            assert!(!is_numeric_type_name(Some(type_name)), "{type_name}");
        }
        assert!(!is_numeric_type_name(None));
    }

    #[test]
    fn parses_only_finite_numeric_text() {
        assert!(parses_as_number("42"));
        assert!(parses_as_number(" -3.5 "));
        assert!(parses_as_number("1e6"));
        assert!(!parses_as_number(""));
        assert!(!parses_as_number("  "));
        assert!(!parses_as_number("12abc"));
        assert!(!parses_as_number("NaN"));
        assert!(!parses_as_number("inf"));
    }

    #[test]
    fn detect_numeric_columns_uses_types_then_samples() {
        let columns = vec![
            GridColumn::new("id", Some("bigint".into())),
            GridColumn::new("name", Some("text".into())),
            GridColumn::new("code", Some("text".into())),
            GridColumn::new("untitled", None),
        ];
        let rows = vec![
            vec![
                Some("1".into()),
                Some("alice".into()),
                Some("123".into()),
                Some("10".into()),
            ],
            vec![
                Some("2".into()),
                Some("bob".into()),
                Some("456".into()),
                Some("20".into()),
            ],
        ];
        assert_eq!(
            detect_numeric_columns(&columns, &rows, 50),
            vec![true, false, false, true]
        );

        let columns = vec![GridColumn::new("a", None), GridColumn::new("b", None)];
        let rows = vec![
            vec![None, Some("1".into())],
            vec![Some("2.5".into()), None],
            vec![Some("-3".into()), Some("x".into())],
        ];
        assert_eq!(
            detect_numeric_columns(&columns, &rows, 50),
            vec![true, false]
        );
        assert_eq!(
            detect_numeric_columns(&[GridColumn::new("a", None)], &[vec![None], vec![None]], 50),
            vec![false]
        );
        let rows = vec![
            vec![Some("1".into())],
            vec![Some("2".into())],
            vec![Some("oops".into())],
        ];
        assert_eq!(
            detect_numeric_columns(&[GridColumn::new("a", None)], &rows, 2),
            vec![true]
        );
        assert_eq!(
            detect_numeric_columns(&[GridColumn::new("a", None)], &rows, 3),
            vec![false]
        );
    }

    #[test]
    fn boolean_detection_and_values() {
        for type_name in ["boolean", "bool", " BOOLEAN ", "Bool"] {
            assert!(is_boolean_type_name(Some(type_name)), "{type_name}");
        }
        for type_name in ["boolean[]", "bool[]", "text", "integer", "bit", "", "  "] {
            assert!(!is_boolean_type_name(Some(type_name)), "{type_name}");
        }
        assert!(!is_boolean_type_name(None));
        assert_eq!(boolean_cell_value("t"), Some(true));
        assert_eq!(boolean_cell_value("true"), Some(true));
        assert_eq!(boolean_cell_value("f"), Some(false));
        assert_eq!(boolean_cell_value("false"), Some(false));
        for value in ["TRUE", "False", "1", "0", "yes", ""] {
            assert_eq!(boolean_cell_value(value), None, "{value}");
        }
        let columns = vec![
            GridColumn::new("active", Some("boolean".into())),
            GridColumn::new("flag", Some("bool".into())),
            GridColumn::new("tags", Some("boolean[]".into())),
            GridColumn::new("name", Some("text".into())),
            GridColumn::new("untitled", None),
        ];
        let rows = vec![
            vec![
                Some("true".into()),
                Some("false".into()),
                Some("{t,f}".into()),
                Some("alice".into()),
                Some("t".into()),
            ],
            vec![
                Some("false".into()),
                Some("true".into()),
                Some("{}".into()),
                Some("bob".into()),
                Some("f".into()),
            ],
        ];
        assert_eq!(
            detect_boolean_columns(&columns, &rows, 50),
            vec![true, true, false, false, true]
        );
        let columns = vec![
            GridColumn::new("tf", None),
            GridColumn::new("words", None),
            GridColumn::new("mixed", None),
            GridColumn::new("allnull", None),
        ];
        let rows = vec![
            vec![None, Some("true".into()), Some("t".into()), None],
            vec![Some("t".into()), None, Some("x".into()), None],
            vec![
                Some("f".into()),
                Some("false".into()),
                Some("false".into()),
                None,
            ],
        ];
        assert_eq!(
            detect_boolean_columns(&columns, &rows, 50),
            vec![true, true, false, false]
        );
        let rows = vec![vec![Some("t".into())], vec![Some("maybe".into())]];
        assert_eq!(
            detect_boolean_columns(&[GridColumn::new("a", None)], &rows, 50),
            vec![false]
        );
        let rows = vec![
            vec![Some("t".into())],
            vec![Some("f".into())],
            vec![Some("oops".into())],
        ];
        assert_eq!(
            detect_boolean_columns(&[GridColumn::new("a", None)], &rows, 2),
            vec![true]
        );
        assert_eq!(
            detect_boolean_columns(&[GridColumn::new("a", None)], &rows, 3),
            vec![false]
        );
    }

    #[test]
    fn inline_boolean_edit_rules() {
        assert!(is_editable_table_kind(Some(TableKind::Table)));
        assert!(is_editable_table_kind(Some(TableKind::PartitionedTable)));
        assert!(!is_editable_table_kind(Some(TableKind::View)));
        assert!(!is_editable_table_kind(Some(TableKind::MaterializedView)));
        assert!(!is_editable_table_kind(Some(TableKind::ForeignTable)));
        assert!(!is_editable_table_kind(None));

        let default_schema = schema(
            vec![col("id", "bigint"), col("is_active", "boolean")],
            vec!["id"],
            TableKind::Table,
        );
        let result_columns = vec![
            GridColumn::new("id", Some("bigint".into())),
            GridColumn::new("is_active", Some("boolean".into())),
        ];
        let rows = vec![vec![Some("1".into()), Some("t".into())]];
        let empty = HashSet::new();
        let context = BooleanCellEditContext {
            access_mode: Some(AccessMode::ReadWrite),
            schema: Some(&default_schema),
            result_columns: &result_columns,
            rows: &rows,
            truncated_keys: &empty,
        };
        assert!(can_edit_boolean_cell(&context, 0, 1));

        let composite = schema(
            vec![
                col("tenant_id", "bigint"),
                col("id", "bigint"),
                col("is_active", "boolean"),
            ],
            vec!["tenant_id", "id"],
            TableKind::PartitionedTable,
        );
        let composite_columns = vec![
            GridColumn::new("tenant_id", Some("bigint".into())),
            GridColumn::new("id", Some("bigint".into())),
            GridColumn::new("is_active", Some("boolean".into())),
        ];
        let composite_rows = vec![vec![
            Some("t1".into()),
            Some("7".into()),
            Some("true".into()),
        ]];
        assert!(can_edit_boolean_cell(
            &BooleanCellEditContext {
                access_mode: Some(AccessMode::ReadWrite),
                schema: Some(&composite),
                result_columns: &composite_columns,
                rows: &composite_rows,
                truncated_keys: &empty,
            },
            0,
            2
        ));

        let read_only = BooleanCellEditContext {
            access_mode: Some(AccessMode::ReadOnly),
            ..context
        };
        assert!(!can_edit_boolean_cell(&read_only, 0, 1));
        let no_session = BooleanCellEditContext {
            access_mode: None,
            ..context
        };
        assert!(!can_edit_boolean_cell(&no_session, 0, 1));
        for kind in [
            TableKind::View,
            TableKind::MaterializedView,
            TableKind::ForeignTable,
        ] {
            let view_schema = schema(
                vec![col("id", "bigint"), col("is_active", "boolean")],
                vec!["id"],
                kind,
            );
            let ctx = BooleanCellEditContext {
                schema: Some(&view_schema),
                ..context
            };
            assert!(!can_edit_boolean_cell(&ctx, 0, 1), "{kind:?}");
        }

        let no_pk = schema(
            vec![col("id", "bigint"), col("is_active", "boolean")],
            vec![],
            TableKind::Table,
        );
        assert!(!can_edit_boolean_cell(
            &BooleanCellEditContext {
                schema: Some(&no_pk),
                ..context
            },
            0,
            1
        ));
        let missing_pk = schema(
            vec![col("id", "bigint"), col("is_active", "boolean")],
            vec!["other_id"],
            TableKind::Table,
        );
        assert!(!can_edit_boolean_cell(
            &BooleanCellEditContext {
                schema: Some(&missing_pk),
                ..context
            },
            0,
            1
        ));
        let null_rows = vec![vec![None, Some("t".into())]];
        assert!(!can_edit_boolean_cell(
            &BooleanCellEditContext {
                rows: &null_rows,
                ..context
            },
            0,
            1
        ));

        let truncated: HashSet<u64> = [cell_key(0, 0)].into_iter().collect();
        assert!(!can_edit_boolean_cell(
            &BooleanCellEditContext {
                truncated_keys: &truncated,
                ..context
            },
            0,
            1
        ));
        let truncated_target: HashSet<u64> = [cell_key(0, 1)].into_iter().collect();
        assert!(!can_edit_boolean_cell(
            &BooleanCellEditContext {
                truncated_keys: &truncated_target,
                ..context
            },
            0,
            1
        ));

        let mut generated_col = col("is_active", "boolean");
        generated_col.generated = Some("STORED".into());
        let generated_schema = schema(
            vec![col("id", "bigint"), generated_col],
            vec!["id"],
            TableKind::Table,
        );
        assert!(!can_edit_boolean_cell(
            &BooleanCellEditContext {
                schema: Some(&generated_schema),
                ..context
            },
            0,
            1
        ));
        let name_columns = vec![
            GridColumn::new("id", Some("bigint".into())),
            GridColumn::new("name", Some("text".into())),
        ];
        let name_rows = vec![vec![Some("1".into()), Some("Ada".into())]];
        let name_schema = schema(
            vec![col("id", "bigint"), col("name", "text")],
            vec!["id"],
            TableKind::Table,
        );
        assert!(!can_edit_boolean_cell(
            &BooleanCellEditContext {
                schema: Some(&name_schema),
                result_columns: &name_columns,
                rows: &name_rows,
                ..context
            },
            0,
            0
        ));
        assert!(!can_edit_boolean_cell(&context, 5, 1));
        assert!(!can_edit_boolean_cell(&context, 0, 9));
    }

    #[test]
    fn truncate_and_display_cells() {
        assert_eq!(
            truncate_text("hello", 10),
            TruncatedText {
                text: "hello".into(),
                clipped: false
            }
        );
        assert_eq!(
            display_cell("plain", GRID_CELL_DISPLAY_CHARS),
            DisplayCell {
                text: "plain".into(),
                clipped: false
            }
        );
        let long = "x".repeat(250);
        let result = display_cell(&long, GRID_CELL_DISPLAY_CHARS);
        assert!(result.clipped);
        assert_eq!(result.text.chars().count(), 201);
        assert!(result.text.ends_with('\u{2026}'));
        let emoji = "\u{1F600}";
        let value = "a".repeat(9) + emoji;
        let result = truncate_text(&value, 10);
        assert_eq!(
            result,
            TruncatedText {
                text: "a".repeat(9),
                clipped: true
            }
        );
        assert_eq!(
            display_cell("a\nb\r\nc\td", GRID_CELL_DISPLAY_CHARS).text,
            "a\u{21B5}b\u{21B5}c\u{2192}d"
        );
    }

    #[test]
    fn truncated_cell_keys_build_row_col_keys() {
        let keys = truncated_cell_keys(&[[0, 2], [4, 1]]);
        assert!(keys.contains(&cell_key(0, 2)));
        assert!(keys.contains(&cell_key(4, 1)));
        assert!(!keys.contains(&cell_key(0, 1)));
    }

    #[test]
    fn pretty_json_objects_and_arrays() {
        assert_eq!(
            pretty_json(Some(r#"{"a":1,"b":[2,3]}"#)).as_deref(),
            Some("{\n  \"a\": 1,\n  \"b\": [\n    2,\n    3\n  ]\n}")
        );
        assert_eq!(
            pretty_json(Some("[1,2]")).as_deref(),
            Some("[\n  1,\n  2\n]")
        );
        assert_eq!(pretty_json(Some("42")), None);
        assert_eq!(pretty_json(Some("\"text\"")), None);
        assert_eq!(pretty_json(Some("not json")), None);
        assert_eq!(pretty_json(Some("{broken")), None);
        assert_eq!(pretty_json(None), None);
        assert_eq!(pretty_json(Some("")), None);
    }

    #[test]
    fn column_widths_estimate_and_autofit() {
        let narrow = compute_initial_column_width(&GridColumn::new("id", Some("bigint".into())));
        let wide = compute_initial_column_width(&GridColumn::new("metadata", Some("jsonb".into())));
        assert!(narrow >= 56.0);
        assert!(wide > narrow);
        assert!(wide <= 320.0);

        let base = GridColumn::new("id", Some("bigint".into()));
        let base_width = compute_initial_column_width(&base);
        let fk = GridForeignKey {
            schema: "public".into(),
            table: "customers".into(),
            column: Some("id".into()),
            pairs: vec![("customer_id".into(), "id".into())],
        };
        assert_eq!(grid_column_key_icon_width(&base), 0.0);
        let pk_col = GridColumn {
            is_primary_key: true,
            ..base.clone()
        };
        assert_eq!(grid_column_key_icon_width(&pk_col), 16.0);
        let fk_col = GridColumn {
            foreign_key: Some(fk.clone()),
            ..base.clone()
        };
        assert_eq!(grid_column_key_icon_width(&fk_col), 32.0);
        let both = GridColumn {
            is_primary_key: true,
            foreign_key: Some(fk.clone()),
            ..base.clone()
        };
        assert_eq!(grid_column_key_icon_width(&both), 32.0);
        assert_eq!(compute_initial_column_width(&pk_col), base_width + 16.0);
        assert_eq!(compute_initial_column_width(&fk_col), base_width + 32.0);
        assert_eq!(compute_initial_column_width(&both), base_width + 32.0);

        let notes = GridColumn::new("notes", Some("text".into()));
        let plain_fit = auto_fit_column_width(&notes, 0, &[vec![Some("hello".into())]], 100);
        assert_eq!(
            auto_fit_column_width(&both, 0, &[vec![Some("hello".into())]], 100),
            plain_fit + 32.0
        );
        let short = auto_fit_column_width(
            &notes,
            0,
            &[vec![Some("hi".into())], vec![Some("there".into())]],
            100,
        );
        let long = auto_fit_column_width(
            &notes,
            0,
            &[vec![Some("z".repeat(200))], vec![Some("ok".into())]],
            100,
        );
        assert!(long > short);
        assert_eq!(long, 480.0);
        assert_eq!(
            auto_fit_column_width(&notes, 0, &[], 100),
            (f32::max("notes".len() as f32, 6.0) * 7.6 + 34.0).round()
        );
    }

    #[test]
    fn column_key_lookup_flags_primary_and_foreign_keys() {
        let columns = vec![
            ColumnInfo {
                is_primary_key: true,
                ..col("id", "bigint")
            },
            col("customer_id", "bigint"),
            col("note", "text"),
        ];
        let fks = vec![ForeignKeyInfo {
            name: "orders_customer_fk".into(),
            columns: vec!["customer_id".into()],
            referenced_schema: "public".into(),
            referenced_table: "customers".into(),
            referenced_columns: vec!["id".into()],
            on_update: "NO ACTION".into(),
            on_delete: "NO ACTION".into(),
        }];
        let lookup = build_column_key_lookup(&columns, &fks);
        assert_eq!(
            lookup.get("id"),
            Some(&GridColumnKeyMeta {
                is_primary_key: true,
                foreign_key: None
            })
        );
        assert_eq!(
            lookup.get("customer_id"),
            Some(&GridColumnKeyMeta {
                is_primary_key: false,
                foreign_key: Some(GridForeignKey {
                    schema: "public".into(),
                    table: "customers".into(),
                    column: Some("id".into()),
                    pairs: vec![("customer_id".into(), "id".into())]
                })
            })
        );
        assert_eq!(
            lookup.get("note"),
            Some(&GridColumnKeyMeta {
                is_primary_key: false,
                foreign_key: None
            })
        );
        assert!(!lookup.contains_key("missing"));

        let columns = vec![
            ColumnInfo {
                is_primary_key: true,
                ..col("a", "bigint")
            },
            ColumnInfo {
                is_primary_key: true,
                ..col("b", "bigint")
            },
            col("c", "bigint"),
        ];
        let fks = vec![ForeignKeyInfo {
            name: "fk".into(),
            columns: vec!["b".into(), "c".into()],
            referenced_schema: "s".into(),
            referenced_table: "t".into(),
            referenced_columns: vec!["b_ref".into()],
            on_update: "NO ACTION".into(),
            on_delete: "NO ACTION".into(),
        }];
        let lookup = build_column_key_lookup(&columns, &fks);
        assert_eq!(
            lookup.get("b").unwrap().foreign_key,
            Some(GridForeignKey {
                schema: "s".into(),
                table: "t".into(),
                column: Some("b_ref".into()),
                pairs: Vec::new()
            })
        );
        assert_eq!(
            lookup.get("c").unwrap().foreign_key,
            Some(GridForeignKey {
                schema: "s".into(),
                table: "t".into(),
                column: None,
                pairs: Vec::new()
            })
        );
        assert!(lookup.get("a").unwrap().is_primary_key);
        assert_eq!(build_column_key_lookup(&columns[..1], &[]).len(), 1);
    }

    #[test]
    fn column_key_lookup_carries_composite_key_pairs() {
        let columns = vec![
            col("tenant_id", "bigint"),
            col("customer_id", "bigint"),
            col("note", "text"),
        ];
        let fks = vec![ForeignKeyInfo {
            name: "fk".into(),
            columns: vec!["tenant_id".into(), "customer_id".into()],
            referenced_schema: "public".into(),
            referenced_table: "customers".into(),
            referenced_columns: vec!["tenant_id".into(), "id".into()],
            on_update: "NO ACTION".into(),
            on_delete: "NO ACTION".into(),
        }];
        let lookup = build_column_key_lookup(&columns, &fks);
        let tenant = lookup
            .get("tenant_id")
            .unwrap()
            .foreign_key
            .as_ref()
            .unwrap();
        assert_eq!(tenant.column.as_deref(), Some("tenant_id"));
        assert_eq!(
            tenant.pairs,
            vec![
                ("tenant_id".to_string(), "tenant_id".to_string()),
                ("customer_id".to_string(), "id".to_string()),
            ]
        );
        let customer = lookup
            .get("customer_id")
            .unwrap()
            .foreign_key
            .as_ref()
            .unwrap();
        assert_eq!(customer.column.as_deref(), Some("id"));
        assert_eq!(customer.pairs, tenant.pairs);
    }

    fn single_fk(schema: &str, table: &str, local: &str, referenced: &str) -> GridForeignKey {
        GridForeignKey {
            schema: schema.into(),
            table: table.into(),
            column: Some(referenced.into()),
            pairs: vec![(local.into(), referenced.into())],
        }
    }

    fn value(value: &str, type_name: Option<&str>) -> ReferencedRowValue {
        ReferencedRowValue {
            value: Some(value.into()),
            type_name: type_name.map(str::to_string),
        }
    }

    #[test]
    fn referenced_row_sql_selects_single_and_composite_rows() {
        let fk = single_fk("public", "customers", "customer_id", "id");
        assert_eq!(
            build_referenced_row_sql(&fk, &[value("42", Some("bigint"))], SqlDialect::Postgres),
            Ok("SELECT * FROM \"public\".\"customers\" WHERE \"id\" = '42';".into())
        );

        let composite = GridForeignKey {
            schema: "public".into(),
            table: "customer_accounts".into(),
            column: Some("tenant_id".into()),
            pairs: vec![
                ("tenant_id".into(), "tenant_id".into()),
                ("customer_id".into(), "id".into()),
            ],
        };
        assert_eq!(
            build_referenced_row_sql(
                &composite,
                &[value("7", Some("bigint")), value("42", Some("bigint"))],
                SqlDialect::Postgres,
            ),
            Ok(
                "SELECT * FROM \"public\".\"customer_accounts\" WHERE \"tenant_id\" = '7' AND \"id\" = '42';"
                    .into()
            )
        );

        let mut missing = composite.clone();
        missing.pairs = Vec::new();
        assert!(build_referenced_row_sql(&missing, &[], SqlDialect::Postgres).is_err());
        assert!(
            build_referenced_row_sql(&composite, &[value("7", None)], SqlDialect::Postgres)
                .is_err()
        );
        let null = ReferencedRowValue {
            value: None,
            type_name: None,
        };
        assert!(
            build_referenced_row_sql(&fk, std::slice::from_ref(&null), SqlDialect::Postgres)
                .is_err()
        );
    }

    #[test]
    fn referenced_row_sql_quotes_identifiers_and_values_per_dialect() {
        let fk = single_fk("we\"ird", "cust\"omers", "customer_id", "i\"d");
        assert_eq!(
            build_referenced_row_sql(&fk, &[value("O'Brien", Some("text"))], SqlDialect::Postgres),
            Ok(
                "SELECT * FROM \"we\"\"ird\".\"cust\"\"omers\" WHERE \"i\"\"d\" = 'O''Brien';"
                    .into()
            )
        );

        let mysql_fk = single_fk("we`ird", "cust`omers", "customer_id", "i`d");
        assert_eq!(
            build_referenced_row_sql(
                &mysql_fk,
                &[value("a'b\\c", Some("varchar(32)"))],
                SqlDialect::MySql
            ),
            Ok("SELECT * FROM `we``ird`.`cust``omers` WHERE `i``d` = 'a''b\\\\c';".into())
        );
    }

    #[test]
    fn referenced_row_sql_uses_mysql_binary_and_bit_literals_by_type() {
        for type_name in [
            "binary",
            "binary(16)",
            "varbinary(255)",
            "tinyblob",
            "blob",
            "mediumblob",
            "longblob",
        ] {
            let fk = single_fk("public", "blobs", "blob_id", "id");
            assert_eq!(
                build_referenced_row_sql(
                    &fk,
                    &[value("\\x00ff", Some(type_name))],
                    SqlDialect::MySql
                ),
                Ok("SELECT * FROM `public`.`blobs` WHERE `id` = X'00ff';".into()),
                "{type_name}"
            );
        }

        let fk = single_fk("public", "flags", "flag_id", "id");
        assert_eq!(
            build_referenced_row_sql(&fk, &[value("b'1010'", Some("bit"))], SqlDialect::MySql),
            Ok("SELECT * FROM `public`.`flags` WHERE `id` = b'1010';".into())
        );
        assert_eq!(
            build_referenced_row_sql(&fk, &[value("1", Some("bit(1)"))], SqlDialect::MySql),
            Ok("SELECT * FROM `public`.`flags` WHERE `id` = b'1';".into())
        );

        // Type drives the literal: a text value shaped like hex or bits stays
        // a string literal, and a bytea value remains a plain PostgreSQL string.
        assert_eq!(
            build_referenced_row_sql(&fk, &[value("\\x00ff", Some("text"))], SqlDialect::MySql),
            Ok("SELECT * FROM `public`.`flags` WHERE `id` = '\\\\x00ff';".into())
        );
        assert_eq!(
            build_referenced_row_sql(&fk, &[value("b'1010'", Some("varchar"))], SqlDialect::MySql),
            Ok("SELECT * FROM `public`.`flags` WHERE `id` = 'b''1010''';".into())
        );
        assert_eq!(
            build_referenced_row_sql(
                &fk,
                &[value("\\x00ff", Some("bytea"))],
                SqlDialect::Postgres
            ),
            Ok("SELECT * FROM \"public\".\"flags\" WHERE \"id\" = '\\x00ff';".into())
        );

        assert!(
            build_referenced_row_sql(&fk, &[value("\\x0", Some("binary(8)"))], SqlDialect::MySql)
                .is_err()
        );
        assert!(
            build_referenced_row_sql(&fk, &[value("\\xzz", Some("blob"))], SqlDialect::MySql)
                .is_err()
        );
        assert!(
            build_referenced_row_sql(&fk, &[value("hello", Some("binary"))], SqlDialect::MySql)
                .is_err()
        );
        assert!(
            build_referenced_row_sql(&fk, &[value("b'102'", Some("bit"))], SqlDialect::MySql)
                .is_err()
        );
    }

    #[test]
    fn grid_selection_movement_matches_the_web_helper() {
        let opts = GridNavOptions {
            row_count: 5,
            col_count: 3,
            page_rows: 2,
            ctrl_or_meta: false,
        };
        let empty = GridNavOptions {
            row_count: 0,
            ..opts
        };
        assert_eq!(
            move_grid_selection(None, GridNavKey::ArrowDown, empty),
            None
        );
        assert_eq!(
            move_grid_selection(None, GridNavKey::ArrowDown, opts),
            Some(GridCoordinate::new(0, 0))
        );
        let at = |row, col| Some(GridCoordinate::new(row, col));
        assert_eq!(
            move_grid_selection(at(0, 0), GridNavKey::ArrowUp, opts),
            at(0, 0)
        );
        assert_eq!(
            move_grid_selection(at(1, 1), GridNavKey::ArrowRight, opts),
            at(1, 2)
        );
        assert_eq!(
            move_grid_selection(at(1, 2), GridNavKey::ArrowRight, opts),
            at(1, 2)
        );
        assert_eq!(
            move_grid_selection(at(4, 2), GridNavKey::ArrowDown, opts),
            at(4, 2)
        );
        assert_eq!(
            move_grid_selection(at(0, 1), GridNavKey::PageDown, opts),
            at(2, 1)
        );
        assert_eq!(
            move_grid_selection(at(4, 1), GridNavKey::PageUp, opts),
            at(2, 1)
        );
        assert_eq!(
            move_grid_selection(at(0, 1), GridNavKey::PageUp, opts),
            at(0, 1)
        );
        assert_eq!(
            move_grid_selection(at(2, 2), GridNavKey::Home, opts),
            at(2, 0)
        );
        assert_eq!(
            move_grid_selection(at(2, 0), GridNavKey::End, opts),
            at(2, 2)
        );
        let with_ctrl = GridNavOptions {
            ctrl_or_meta: true,
            ..opts
        };
        assert_eq!(
            move_grid_selection(at(2, 2), GridNavKey::Home, with_ctrl),
            at(0, 0)
        );
        assert_eq!(
            move_grid_selection(at(2, 2), GridNavKey::End, with_ctrl),
            at(4, 2)
        );
    }

    #[test]
    fn sql_helpers_quote_and_build_updates() {
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_qualified("public", "orders"), "\"public\".\"orders\"");
        assert_eq!(
            select_all_sql(&TableRef {
                schema: "public".into(),
                name: "orders".into()
            }),
            "SELECT * FROM \"public\".\"orders\""
        );
        assert_eq!(sql_string_literal("O'Brien"), "'O''Brien'");
        let sql = build_boolean_update_sql(
            "public",
            "orders",
            "is_active",
            true,
            &[BooleanUpdateKey {
                column: "id".into(),
                value: "42".into(),
            }],
        )
        .unwrap();
        assert_eq!(
            sql,
            "UPDATE \"public\".\"orders\" SET \"is_active\" = TRUE WHERE \"id\" = '42'"
        );
        assert!(build_boolean_update_sql("public", "orders", "is_active", false, &[]).is_err());
    }

    #[test]
    fn inline_type_helpers_classify_columns() {
        for type_name in [
            "text",
            "character varying(32)",
            "varchar(10)",
            "char(4)",
            "citext",
            "TEXT",
        ] {
            assert!(
                is_text_like_type_name(Some(type_name)),
                "text-like {type_name}"
            );
        }
        for type_name in [
            "jsonb",
            "uuid",
            "numeric(12,2)",
            "bigint",
            "bytea",
            "timestamp with time zone",
        ] {
            assert!(
                !is_text_like_type_name(Some(type_name)),
                "not text-like {type_name}"
            );
        }
        assert!(!is_text_like_type_name(None));

        assert!(is_date_type_name(Some("date")));
        assert!(is_date_type_name(Some(" DATE ")));
        assert!(!is_date_type_name(Some("date[]")));
        assert!(!is_date_type_name(Some("timestamp")));
        assert!(!is_date_type_name(Some("date_trunc")));

        for type_name in [
            "timestamp",
            "timestamp without time zone",
            "timestamp with time zone",
            "timestamp(3)",
            "timestamp(3) with time zone",
            "timestamptz",
            "TIMESTAMPTZ",
        ] {
            assert!(is_timestamp_type_name(Some(type_name)), "{type_name}");
        }
        for type_name in ["timestamp[]", "date", "timestamptz[]", "time", "text", ""] {
            assert!(!is_timestamp_type_name(Some(type_name)), "{type_name}");
        }
        assert!(!is_timestamp_type_name(None));

        for type_name in ["bytea", "BYTEA", "integer[]", "text[]", "timestamp[]"] {
            assert!(is_inline_text_excluded_type_name(type_name), "{type_name}");
        }
        for type_name in ["text", "jsonb", "uuid", "numeric", ""] {
            assert!(!is_inline_text_excluded_type_name(type_name), "{type_name}");
        }
    }

    #[test]
    fn text_cell_update_value_rules() {
        assert_eq!(
            text_cell_update("text", "hello", Some("hello")),
            None,
            "unchanged text"
        );
        assert_eq!(
            text_cell_update("text", "", None),
            None,
            "NULL left empty stays unchanged"
        );
        assert_eq!(
            text_cell_update("integer", "", None),
            None,
            "non-text NULL left empty stays unchanged"
        );
        assert_eq!(
            text_cell_update("text", "", Some("old")),
            Some(CellUpdateValue::Text(String::new())),
            "text-like empty clears to empty string"
        );
        assert_eq!(
            text_cell_update("text", "", Some("")),
            None,
            "empty text unchanged"
        );
        assert_eq!(
            text_cell_update("integer", "", Some("7")),
            Some(CellUpdateValue::Null),
            "non-text empty clears to NULL"
        );
        assert_eq!(
            text_cell_update("jsonb", "", Some("{}")),
            Some(CellUpdateValue::Null)
        );
        assert_eq!(
            text_cell_update("integer", "42", Some("7")),
            Some(CellUpdateValue::Text("42".into()))
        );
        assert_eq!(
            text_cell_update("text", "new", None),
            Some(CellUpdateValue::Text("new".into()))
        );
    }

    #[test]
    fn cell_update_sql_handles_text_null_quotes_and_composite_keys() {
        let pk = [CellUpdateKey {
            column: "id".into(),
            value: "42".into(),
        }];
        let text_sql = build_cell_update_sql(
            "public",
            "orders",
            "customer",
            CellUpdateValue::Text("Ada Lovelace".into()),
            &pk,
        )
        .unwrap();
        assert_eq!(
            text_sql,
            "UPDATE \"public\".\"orders\" SET \"customer\" = 'Ada Lovelace' WHERE \"id\" = '42'"
        );
        let quoted = build_cell_update_sql(
            "public",
            "orders",
            "notes",
            CellUpdateValue::Text("O'Brien said \"hi\"".into()),
            &pk,
        )
        .unwrap();
        assert_eq!(
            quoted,
            "UPDATE \"public\".\"orders\" SET \"notes\" = 'O''Brien said \"hi\"' WHERE \"id\" = '42'"
        );
        let null_sql =
            build_cell_update_sql("public", "orders", "notes", CellUpdateValue::Null, &pk).unwrap();
        assert_eq!(
            null_sql,
            "UPDATE \"public\".\"orders\" SET \"notes\" = NULL WHERE \"id\" = '42'"
        );
        let composite = build_cell_update_sql(
            "public",
            "order_items",
            "status",
            CellUpdateValue::Text("shipped".into()),
            &[
                CellUpdateKey {
                    column: "tenant_id".into(),
                    value: "t1".into(),
                },
                CellUpdateKey {
                    column: "id".into(),
                    value: "7".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(
            composite,
            "UPDATE \"public\".\"order_items\" SET \"status\" = 'shipped' WHERE \"tenant_id\" = 't1' AND \"id\" = '7'"
        );
        assert!(
            build_cell_update_sql(
                "public",
                "orders",
                "notes",
                CellUpdateValue::Text("x".into()),
                &[]
            )
            .is_err()
        );
    }

    #[test]
    fn mysql_sql_helpers_use_backticks_and_escape_backslashes() {
        assert_eq!(
            quote_ident_with("we`ird", SqlDialect::MySql).unwrap(),
            "`we``ird`"
        );
        assert_eq!(
            quote_qualified_with("my`schema", "order items", SqlDialect::MySql).unwrap(),
            "`my``schema`.`order items`"
        );
        assert_eq!(
            select_all_sql_with(
                &TableRef {
                    schema: "my`schema".into(),
                    name: "orders".into(),
                },
                SqlDialect::MySql
            )
            .unwrap(),
            "SELECT * FROM `my``schema`.`orders`"
        );
        assert_eq!(
            sql_string_literal_with(r"C:\temp\O'Brien", SqlDialect::MySql),
            r"'C:\\temp\\O''Brien'"
        );
        // MySQL escaping closes the classic backslash-quote bypass.
        assert_eq!(
            sql_string_literal_with(r"a\'; DROP TABLE x; --", SqlDialect::MySql),
            r"'a\\''; DROP TABLE x; --'"
        );
        assert!(quote_ident_with("bad\0name", SqlDialect::MySql).is_err());
    }

    #[test]
    fn mysql_cell_update_sql_uses_backticks_and_backslash_escaping() {
        let pk = [CellUpdateKey {
            column: "id`col".into(),
            value: r"a\b".into(),
        }];
        let text_sql = build_cell_update_sql_with(
            "my`schema",
            "order items",
            "notes`x",
            CellUpdateValue::Text(r"O'Brien \ path".into()),
            &pk,
            SqlDialect::MySql,
        )
        .unwrap();
        assert_eq!(
            text_sql,
            r"UPDATE `my``schema`.`order items` SET `notes``x` = 'O''Brien \\ path' WHERE `id``col` = 'a\\b'"
        );

        let bool_sql = build_boolean_update_sql_with(
            "public",
            "orders",
            "is_active",
            true,
            &[BooleanUpdateKey {
                column: "id".into(),
                value: "42".into(),
            }],
            SqlDialect::MySql,
        )
        .unwrap();
        assert_eq!(
            bool_sql,
            "UPDATE `public`.`orders` SET `is_active` = TRUE WHERE `id` = '42'"
        );

        let null_sql = build_cell_update_sql_with(
            "public",
            "orders",
            "notes",
            CellUpdateValue::Null,
            &pk,
            SqlDialect::MySql,
        )
        .unwrap();
        assert_eq!(
            null_sql,
            "UPDATE `public`.`orders` SET `notes` = NULL WHERE `id``col` = 'a\\\\b'"
        );
    }
}
