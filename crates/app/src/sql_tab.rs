//! SQL tab state and actions (port of `src/components/tabs/SqlTab.tsx`,
//! `SqlEditor.tsx`, `DangerDialog.tsx` and `sqlRuntimeStore.ts`).
//!
//! The editor buffer lives in a `rune::TextEdit` per tab; running queries go
//! through [`crate::bridge`] `Latest` slots and their result rows are prepared
//! into the shared [`crate::data::PreparedPage`] cache off the UI thread so the
//! SQL result grid reuses the phase-4 grid view.

use crate::i18n::localize_error;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use app_core::dto::ExportResult;
use app_core::error::CommandError;
use app_core::service;
use db_core::{
    AccessMode, ColumnSource, Danger, DbError, DbKind, ExportFormat, QueryOutcome, QueryRequest,
    RowsPage, SortTermInfo, SqlDialect, StatementResult, TableRef, TableSchema,
};
use rune::{Key, KeyEvent, Latest, TextEdit, Tx, WakeKey, Waker};
use rune_kit::{MenuState, SelectState};
use uuid::Uuid;

use crate::bridge;
use crate::data::{
    DataExportNotice, ExportTone, PreparedPage, column_index_from_id, demo_table_schema,
};
use crate::grid::{GridColumnKeyMeta, build_column_key_lookup};
use crate::manager::DisplayError;
use crate::prefs::{SQL_SPLIT_DEFAULT, clamp_sql_split};
use crate::result_grid::ResultGridState;
use crate::sql::{
    LineCol, char_to_byte_offset, parse_read_only_violation, resolve_executed_position_bytes,
    statement_number, timeout_message,
};
use crate::state::{AppState, DialogId};
use crate::tabs::TabStats;

static NEXT_SQL_WAKE: AtomicU64 = AtomicU64::new(1);

fn next_wake() -> WakeKey {
    WakeKey::new(NEXT_SQL_WAKE.fetch_add(1, Ordering::Relaxed))
}

/// Row-cap choices offered by the toolbar (`Default` uses the configured limit).
pub const MAX_ROW_CHOICES: [usize; 5] = [100, 500, 1000, 5000, 10_000];

#[derive(Clone, Debug)]
pub struct PendingDanger {
    pub sql: String,
    pub base_offset: usize,
    pub full_sql: String,
    pub max_rows: Option<usize>,
    pub dangers: Vec<Danger>,
}

/// One statement of an executed script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatementSource {
    /// The statement as it was run.
    pub sql: String,
    /// Byte offset of the statement in the editor.
    pub offset: usize,
    /// Whether it was a complete editor statement, not only part of one that
    /// was selected.
    pub whole: bool,
}

/// Key metadata of one rows result, aligned with its columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultKeys {
    /// Key flags and data type; `None` is a column without a known source.
    pub columns: Vec<Option<(GridColumnKeyMeta, String)>>,
    /// Source table column of each result column, aligned with `columns`.
    pub sources: Vec<Option<ColumnSource>>,
    /// Columns forming the full primary key of the only source table, else empty.
    pub unique_key: Vec<usize>,
}

/// Key metadata delivered by the bridge for the outcome with the same `token`.
pub struct SqlKeysFetch {
    pub token: u64,
    /// `(result index, keys)`.
    pub keys: Vec<(usize, ResultKeys)>,
}

/// Off-thread prepared outcome (Send) before UI-side `GridPage` conversion.
pub struct PreparedOutcome {
    pub elapsed_ms: f64,
    pub results: Vec<PreparedStatementResult>,
}

pub enum PreparedStatementResult {
    Rows {
        statement_index: usize,
        page: PreparedPage,
        source: Option<StatementSource>,
        sort: Option<Vec<SortTermInfo>>,
    },
    Command {
        statement_index: usize,
        tag: String,
        rows_affected: Option<u64>,
    },
}

pub struct SqlOutcomeState {
    /// Run token of the fetch that produced these results.
    pub token: u64,
    pub elapsed_ms: f64,
    /// Whether the executed script allows key lookups (read statements only).
    pub keys_allowed: bool,
    pub results: Vec<SqlResultState>,
}

pub enum SqlResultState {
    Rows {
        statement_index: usize,
        grid: Box<ResultGridState>,
        source: Option<StatementSource>,
    },
    Command {
        statement_index: usize,
        tag: String,
        rows_affected: Option<u64>,
    },
}

impl SqlResultState {
    pub fn grid(&self) -> Option<&ResultGridState> {
        match self {
            SqlResultState::Rows { grid, .. } => Some(grid),
            SqlResultState::Command { .. } => None,
        }
    }

    pub fn grid_mut(&mut self) -> Option<&mut ResultGridState> {
        match self {
            SqlResultState::Rows { grid, .. } => Some(grid),
            SqlResultState::Command { .. } => None,
        }
    }

    pub fn is_rows(&self) -> bool {
        matches!(self, SqlResultState::Rows { .. })
    }

    /// Sub-tab label: `Result 2 (UPDATE 3)` / `Result 1 (rows 500+)`.
    pub fn label(&self, index: usize) -> String {
        let n = index + 1;
        match self {
            SqlResultState::Rows { grid, .. } => {
                let (row_count, has_more) = match grid.page.as_ref() {
                    Some(page) => (page.row_count, page.has_more),
                    None => (0, false),
                };
                let rows = format!("{row_count}{}", if has_more { "+" } else { "" });
                tf!("common.statement.result_rows", number = n, rows = rows)
            }
            SqlResultState::Command { tag, .. } => {
                tf!("common.statement.result_command", number = n, tag = tag)
            }
        }
    }
}

/// Result of one executed SQL script delivered by the bridge.
pub struct SqlFetch {
    pub tab_id: String,
    pub run_token: u64,
    pub result: Result<PreparedOutcome, CommandError>,
    pub executed_sql: String,
    pub full_sql: String,
    pub base_offset: usize,
    pub max_rows: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub executed: bool,
    /// Set when this fetch re-runs one result's statement after a header sort.
    pub sort_result: Option<usize>,
}

pub struct SqlExportFetch {
    pub tab_id: String,
    pub result: Result<ExportResult, CommandError>,
}

/// Editor completion popup state (keyword/table/column completion).
#[derive(Default)]
pub struct CompletionState {
    pub open: bool,
    pub items: Vec<String>,
    pub active: usize,
    pub prefix_start: usize,
    pub prefix_end: usize,
}

pub struct SqlTabState {
    pub tab_id: String,
    pub session_id: Uuid,
    pub edit: TextEdit,
    pub running: bool,
    /// The result being re-run by a header sort; `running` is set as well.
    pub sorting: Option<usize>,
    /// Why the last header sort failed; shown above the grid.
    pub sort_error: Option<DisplayError>,
    pub run_token: u64,
    pub started_at: Option<f64>,
    pub live_ms: f64,
    pub live_due: Option<f64>,
    pub live_wake: WakeKey,
    pub last_elapsed_ms: Option<f64>,
    pub outcome: Option<SqlOutcomeState>,
    pub active_result: usize,
    pub run_error: Option<DisplayError>,
    pub error_position: Option<LineCol>,
    pub error_offset: Option<usize>,
    pub neutral_message: Option<String>,
    pub pending_danger: Option<PendingDanger>,
    pub max_rows: Option<usize>,
    pub max_rows_select: SelectState,
    pub export_menu: MenuState,
    pub exporting: bool,
    pub export_notice: Option<DataExportNotice>,
    pub export_error: Option<DisplayError>,
    /// Failure of the last attempt to save this tab's query.
    pub save_error: Option<DisplayError>,
    pub split_fraction: f32,
    pub split_drag_start: Option<f32>,
    pub split_height: f32,
    pub completion: CompletionState,
    pub demo: bool,
    pub demo_cancel: Arc<AtomicBool>,
    pub focus_pending: bool,
    pub task: Latest<SqlFetch>,
    pub cancel_task: Latest<Result<(), CommandError>>,
    pub export_task: Latest<SqlExportFetch>,
    pub keys_task: Latest<SqlKeysFetch>,
}

impl SqlTabState {
    pub fn new(
        tab_id: String,
        session_id: Uuid,
        sql: String,
        split_fraction: f32,
        demo: bool,
        waker: Option<&Waker>,
    ) -> Self {
        let edit = TextEdit::new(sql).with_return_inserts_newline(true);
        let mut state = Self {
            tab_id,
            session_id,
            edit,
            running: false,
            sorting: None,
            sort_error: None,
            run_token: 0,
            started_at: None,
            live_ms: 0.0,
            live_due: None,
            live_wake: next_wake(),
            last_elapsed_ms: None,
            outcome: None,
            active_result: 0,
            run_error: None,
            error_position: None,
            error_offset: None,
            neutral_message: None,
            pending_danger: None,
            max_rows: None,
            max_rows_select: SelectState::default(),
            export_menu: MenuState::new(),
            exporting: false,
            export_notice: None,
            export_error: None,
            save_error: None,
            split_fraction: clamp_sql_split(split_fraction),
            split_drag_start: None,
            split_height: 420.0,
            completion: CompletionState::default(),
            demo,
            demo_cancel: Arc::new(AtomicBool::new(false)),
            focus_pending: false,
            task: Latest::default(),
            cancel_task: Latest::default(),
            export_task: Latest::default(),
            keys_task: Latest::default(),
        };
        if let Some(waker) = waker {
            state.attach_waker(waker);
        }
        state
    }

    pub fn attach_waker(&mut self, waker: &Waker) {
        self.task.set_waker(waker.clone());
        self.cancel_task.set_waker(waker.clone());
        self.export_task.set_waker(waker.clone());
        self.keys_task.set_waker(waker.clone());
    }

    pub fn editor_key(&self) -> String {
        format!("sql-editor-{}", self.tab_id)
    }

    pub fn completion_open(&self) -> bool {
        self.completion.open
    }

    pub fn result_grid(&self, index: usize) -> Option<&ResultGridState> {
        self.outcome.as_ref()?.results.get(index)?.grid()
    }

    pub fn result_grid_mut(&mut self, index: usize) -> Option<&mut ResultGridState> {
        self.outcome.as_mut()?.results.get_mut(index)?.grid_mut()
    }

    pub fn active_result(&self) -> Option<&SqlResultState> {
        self.outcome.as_ref()?.results.get(self.active_result)
    }

    /// Selection when non-empty (non-whitespace), otherwise the whole doc.
    pub fn run_range(&self) -> (String, usize, String) {
        let full = self.edit.text.clone();
        let (from, to) = self.edit.range();
        if to > from {
            let selected = self.edit.text[from..to].to_string();
            if !selected.trim().is_empty() {
                return (selected, from, full);
            }
        }
        (full.clone(), 0, full)
    }

    pub fn elapsed_display(&self, running: bool) -> String {
        if running {
            format!("{} ms", self.live_ms.round() as i64)
        } else {
            match self.last_elapsed_ms {
                Some(ms) => crate::tokens::format_ms(Some(ms)),
                None => "— ms".to_string(),
            }
        }
    }

    pub fn stats(&self) -> Option<TabStats> {
        let outcome = self.outcome.as_ref()?;
        match outcome.results.get(self.active_result) {
            Some(SqlResultState::Rows { grid, .. }) => {
                let page = grid.page.as_ref()?;
                Some(TabStats {
                    rows: Some(page.row_count),
                    has_more: page.has_more,
                    elapsed_ms: Some(outcome.elapsed_ms),
                })
            }
            Some(SqlResultState::Command { rows_affected, .. }) => Some(TabStats {
                rows: *rows_affected,
                has_more: false,
                elapsed_ms: Some(outcome.elapsed_ms),
            }),
            None => Some(TabStats {
                rows: None,
                has_more: false,
                elapsed_ms: Some(outcome.elapsed_ms),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Outcome preparation + demo fixtures
// ---------------------------------------------------------------------------

/// Convert a backend outcome into the off-thread prepared form.
pub fn prepare_outcome(outcome: QueryOutcome) -> PreparedOutcome {
    let results = outcome
        .results
        .into_iter()
        .map(|result| match result {
            StatementResult::Rows {
                statement_index,
                result,
            } => {
                let rows_page = RowsPage {
                    result,
                    offset: 0,
                    limit: 0,
                    elapsed_ms: 0.0,
                };
                PreparedStatementResult::Rows {
                    statement_index,
                    page: PreparedPage::from_rows_page(rows_page),
                    source: None,
                    sort: None,
                }
            }
            StatementResult::Command {
                statement_index,
                tag,
                rows_affected,
            } => PreparedStatementResult::Command {
                statement_index,
                tag,
                rows_affected,
            },
        })
        .collect();
    PreparedOutcome {
        elapsed_ms: outcome.elapsed_ms,
        results,
    }
}

/// Record for each rows result which statement of `executed_sql` produced it
/// and how that statement is sorted. `base_offset` is the position of
/// `executed_sql` in the editor text `full_sql`.
fn attach_sources(
    outcome: &mut PreparedOutcome,
    executed_sql: &str,
    base_offset: usize,
    full_sql: &str,
    dialect: SqlDialect,
) {
    let spans = db_core::split_statements_with(executed_sql, dialect);
    let editor_spans = db_core::split_statements_with(full_sql, dialect);
    for result in &mut outcome.results {
        if let PreparedStatementResult::Rows {
            statement_index,
            page,
            source,
            sort,
        } = result
        {
            *source = spans.get(*statement_index).map(|span| {
                let offset = base_offset + span.start;
                let end = base_offset + span.end;
                StatementSource {
                    sql: span.as_str(executed_sql).to_string(),
                    offset,
                    whole: editor_spans
                        .iter()
                        .any(|editor| editor.start == offset && editor.end == end),
                }
            });
            let names: Vec<String> = page.columns.iter().map(|c| c.name.clone()).collect();
            *sort = source
                .as_ref()
                .and_then(|source| db_core::statement_sort(&source.sql, &names, dialect));
        }
    }
}

// ---------------------------------------------------------------------------
// Header sorting
// ---------------------------------------------------------------------------

/// Where the statement of `source` is in the editor `text`: at its stored
/// offset, else at the only equal statement.
fn locate_statement(text: &str, source: &StatementSource, dialect: SqlDialect) -> Option<usize> {
    let spans = db_core::split_statements_with(text, dialect);
    let end = source.offset + source.sql.len();
    // Part of a statement, run as a selection, is compared as plain text. A
    // complete statement must not have been extended since.
    let at_offset = text.get(source.offset..end) == Some(source.sql.as_str())
        && (!source.whole
            || spans
                .iter()
                .any(|span| span.start == source.offset && span.end == end));
    if at_offset {
        return Some(source.offset);
    }
    let mut equal = spans.iter().filter(|span| span.as_str(text) == source.sql);
    let found = equal.next()?;
    equal.next().is_none().then_some(found.start)
}

/// Replace `range` by `text` as one undo step, keeping the caret and selection
/// on the same text.
fn apply_editor_edit(edit: &mut TextEdit, range: Range<usize>, text: &str) {
    let (anchor, focus) = (edit.anchor, edit.focus);
    let selection_end = (anchor != focus).then(|| anchor.max(focus));
    let shift = |position: usize| {
        // A selection ending where text is appended grows to include it.
        let grows = range.is_empty() && selection_end == Some(position);
        if position < range.start || (position == range.start && !grows) {
            position
        } else if position >= range.end {
            position - range.len() + text.len()
        } else {
            position.min(range.start + text.len())
        }
    };
    let (anchor, focus) = (shift(anchor), shift(focus));
    edit.undo_group(|edit| {
        edit.set_selection(range.start, range.end);
        edit.insert(text);
        edit.set_selection(anchor, focus);
    });
}

// ---------------------------------------------------------------------------
// Result key metadata
// ---------------------------------------------------------------------------

/// A rows result whose columns are to be resolved.
struct KeysRequest {
    result_index: usize,
    sql: String,
    columns: Vec<String>,
}

/// A source table's structure and its column key flags.
struct TableKeys {
    schema: TableSchema,
    lookup: HashMap<String, GridColumnKeyMeta>,
}

impl TableKeys {
    fn new(schema: TableSchema) -> Self {
        let lookup = build_column_key_lookup(&schema.columns, &schema.foreign_keys);
        Self { schema, lookup }
    }
}

fn result_keys(
    sources: &[Option<ColumnSource>],
    tables: &HashMap<TableRef, TableKeys>,
) -> ResultKeys {
    let columns = sources
        .iter()
        .map(|source| {
            let source = source.as_ref()?;
            let table = tables.get(&source.table)?;
            let info = table
                .schema
                .columns
                .iter()
                .find(|column| column.name == source.column)?;
            let meta = table.lookup.get(&source.column)?;
            Some((meta.clone(), info.data_type.clone()))
        })
        .collect();

    let mut sourced = sources.iter().flatten().map(|source| &source.table);
    let unique_key = sourced
        .next()
        .filter(|first| sourced.all(|table| table == *first))
        .and_then(|table| tables.get(table))
        .and_then(|table| {
            table
                .schema
                .primary_key
                .iter()
                .map(|name| {
                    sources.iter().position(|source| {
                        source.as_ref().is_some_and(|source| source.column == *name)
                    })
                })
                .collect::<Option<Vec<_>>>()
        })
        .unwrap_or_default();

    ResultKeys {
        columns,
        sources: sources.to_vec(),
        unique_key,
    }
}

/// Resolve the source columns of each result. A result that cannot be resolved
/// is left out and stays plain.
async fn fetch_result_keys(
    core: Arc<app_core::state::AppState>,
    session_id: Uuid,
    requests: Vec<KeysRequest>,
) -> Vec<(usize, ResultKeys)> {
    let log = |err: CommandError| {
        tracing::debug!(kind = err.kind_str(), "result key lookup failed");
    };
    let mut tables: HashMap<TableRef, TableKeys> = HashMap::new();
    let mut keys = Vec::new();
    for request in requests {
        let sources = match service::query_column_sources(&core, session_id, &request.sql).await {
            Ok(sources) => sources,
            Err(err) => {
                log(err);
                continue;
            }
        };
        if sources.len() != request.columns.len() {
            continue;
        }
        for source in sources.iter().flatten() {
            if tables.contains_key(&source.table) {
                continue;
            }
            match service::table_schema(&core, session_id, &source.table).await {
                Ok(schema) => {
                    tables.insert(source.table.clone(), TableKeys::new(schema));
                }
                Err(err) => log(err),
            }
        }
        keys.push((request.result_index, result_keys(&sources, &tables)));
    }
    keys
}

/// Demo counterpart of [`fetch_result_keys`]: column names of statements that
/// mention `orders` resolve against the demo orders table.
fn demo_result_keys(requests: Vec<KeysRequest>) -> Vec<(usize, ResultKeys)> {
    let table = TableRef {
        schema: "public".into(),
        name: "orders".into(),
    };
    let tables = HashMap::from([(table.clone(), TableKeys::new(demo_table_schema(&table)))]);
    requests
        .into_iter()
        .filter(|request| request.sql.to_lowercase().contains("orders"))
        .map(|request| {
            let sources: Vec<Option<ColumnSource>> = request
                .columns
                .into_iter()
                .map(|column| {
                    Some(ColumnSource {
                        table: table.clone(),
                        column,
                    })
                })
                .collect();
            (request.result_index, result_keys(&sources, &tables))
        })
        .collect()
}

fn demo_cell(row: usize, col: usize) -> Option<String> {
    let span = row * 37 + col * 11;
    match col {
        0 => Some((row + 1).to_string()),
        1 => Some(
            [
                "Ada Lovelace",
                "Grace Hopper",
                "Alan Turing",
                "Katherine Johnson",
                "Linus Torvalds",
                "Margaret Hamilton",
            ][(row + col) % 6]
                .to_string(),
        ),
        2 => Some(
            ["paid", "pending", "shipped", "refunded", "cancelled"][(row * 3 + col) % 5]
                .to_string(),
        ),
        3 => Some(format!("{}.{:02}", 20 + (span % 400), span % 100)),
        4 => Some(
            if !(row + span).is_multiple_of(3) {
                "true"
            } else {
                "false"
            }
            .to_string(),
        ),
        5 => Some(format!(
            "2026-12-{:02} {:02}:{:02}:00+00",
            (row % 19) + 1,
            (row * 5) % 24,
            (row * 13) % 60
        )),
        _ => Some(format!("value {}", span % 1000)),
    }
}

fn demo_rows(columns: &[(&str, &str)], count: usize) -> Vec<Vec<Option<String>>> {
    (0..count)
        .map(|row| {
            columns
                .iter()
                .enumerate()
                .map(|(col, (name, _))| match *name {
                    "customer_id" => Some((100 + row % 6).to_string()),
                    _ => demo_cell(row, col),
                })
                .collect()
        })
        .collect()
}

fn demo_columns_for(sql: &str) -> Vec<(&'static str, &'static str)> {
    let lower = sql.to_lowercase();
    let mut columns =
        if lower.contains("orders") || lower.contains("user") || lower.contains("customer") {
            vec![
                ("id", "bigint"),
                ("customer", "text"),
                ("status", "text"),
                ("total", "numeric(12,2)"),
                ("is_paid", "boolean"),
                ("created_at", "timestamp with time zone"),
            ]
        } else {
            vec![("id", "bigint"), ("value", "text")]
        };
    if lower.contains("customer_id") {
        columns.push(("customer_id", "bigint"));
    }
    columns
}

fn demo_command_result(statement: &str) -> (String, Option<u64>) {
    let word = statement
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    match word.as_str() {
        "UPDATE" => ("UPDATE 3".to_string(), Some(3)),
        "DELETE" => ("DELETE 2".to_string(), Some(2)),
        "INSERT" => ("INSERT 0 1".to_string(), Some(1)),
        "CREATE" => ("CREATE TABLE".to_string(), None),
        "DROP" => ("DROP TABLE".to_string(), None),
        "TRUNCATE" => ("TRUNCATE TABLE".to_string(), None),
        "ALTER" => ("ALTER TABLE".to_string(), None),
        "BEGIN" => ("BEGIN".to_string(), None),
        "COMMIT" => ("COMMIT".to_string(), None),
        "ROLLBACK" => ("ROLLBACK".to_string(), None),
        other => (other.to_string(), None),
    }
}

/// Deterministic fake query execution used by demo scenes and headless tests
/// (no network or keyring access). Mirrors the real guards where practical.
pub fn demo_sql_outcome(
    sql: &str,
    confirmed_dangerous: bool,
    read_only: bool,
    max_rows: Option<usize>,
) -> Result<QueryOutcome, CommandError> {
    demo_sql_outcome_with(
        sql,
        confirmed_dangerous,
        read_only,
        max_rows,
        SqlDialect::Postgres,
    )
}

/// Dialect-aware variant of [`demo_sql_outcome`].
pub fn demo_sql_outcome_with(
    sql: &str,
    confirmed_dangerous: bool,
    read_only: bool,
    max_rows: Option<usize>,
    dialect: SqlDialect,
) -> Result<QueryOutcome, CommandError> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Ok(QueryOutcome {
            results: Vec::new(),
            elapsed_ms: 0.4,
        });
    }
    if let Some(index) = trimmed.find("__error__") {
        let position = trimmed[..index].chars().count() as u32 + 1;
        return Err(DbError::Database {
            message: "syntax error at or near \"__error__\"".to_string(),
            code: Some("42601".to_string()),
            detail: None,
            hint: None,
            position: Some(position),
        }
        .into());
    }
    if read_only {
        db_core::check_read_only_with(trimmed, dialect)?;
    }
    let dangers = db_core::detect_dangers_with(trimmed, dialect);
    if !dangers.is_empty() && !confirmed_dangerous {
        return Err(DbError::ConfirmationRequired { dangers }.into());
    }

    let spans = db_core::split_statements_with(trimmed, dialect);
    let limit = max_rows.unwrap_or(crate::limits::DEFAULT_LIMITS.max_rows);
    let mut results = Vec::new();
    for (index, span) in spans.iter().enumerate() {
        let statement = span.as_str(trimmed).trim();
        let word = statement
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        let is_rows = matches!(
            word.as_str(),
            "SELECT" | "WITH" | "VALUES" | "TABLE" | "SHOW" | "EXPLAIN"
        );
        if is_rows {
            let columns = demo_columns_for(statement);
            let total_rows = if statement.to_lowercase().contains("orders") {
                24
            } else if columns.len() > 2 {
                12
            } else {
                5
            };
            let returned = total_rows.min(limit);
            let has_more = total_rows > limit;
            let result_columns = columns
                .iter()
                .map(|(name, type_name)| db_core::ResultColumn {
                    name: (*name).to_string(),
                    type_name: Some((*type_name).to_string()),
                })
                .collect();
            let rows = demo_rows(&columns, returned);
            results.push(StatementResult::Rows {
                statement_index: index,
                result: db_core::ResultSet {
                    columns: result_columns,
                    rows,
                    truncated_cells: Vec::new(),
                    row_count: returned as u64,
                    has_more,
                },
            });
        } else {
            let (tag, rows_affected) = demo_command_result(statement);
            results.push(StatementResult::Command {
                statement_index: index,
                tag,
                rows_affected,
            });
        }
    }
    let elapsed = 1.6 + results.len() as f64 * 0.8;
    Ok(QueryOutcome {
        results,
        elapsed_ms: elapsed,
    })
}

/// Demo export result: reports the rows the query would return.
pub fn demo_sql_export(sql: &str, max_rows: Option<usize>) -> ExportResult {
    let rows = demo_sql_outcome(sql, true, true, max_rows)
        .ok()
        .and_then(|outcome| match outcome.results.first() {
            Some(StatementResult::Rows { result, .. }) => Some(result.row_count),
            Some(StatementResult::Command { rows_affected, .. }) => *rows_affected,
            None => Some(0),
        })
        .unwrap_or(0);
    ExportResult {
        path: String::new(),
        rows,
    }
}

async fn demo_execute(
    sql: String,
    confirmed_dangerous: bool,
    read_only: bool,
    max_rows: Option<usize>,
    dialect: SqlDialect,
    cancel: Arc<AtomicBool>,
) -> Result<QueryOutcome, CommandError> {
    let lower = sql.to_lowercase();
    if lower.contains("wait") || lower.contains("sleep(") {
        let started = std::time::Instant::now();
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(DbError::Cancelled.into());
            }
            if started.elapsed() > std::time::Duration::from_secs(30) {
                return Err(DbError::Timeout.into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(4)).await;
        }
    }
    demo_sql_outcome_with(&sql, confirmed_dangerous, read_only, max_rows, dialect)
}

// ---------------------------------------------------------------------------
// Completion candidates
// ---------------------------------------------------------------------------

const SQL_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "CREATE",
    "TABLE",
    "VIEW",
    "INDEX",
    "DROP",
    "ALTER",
    "TRUNCATE",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "FULL",
    "CROSS",
    "ON",
    "GROUP",
    "ORDER",
    "BY",
    "LIMIT",
    "OFFSET",
    "HAVING",
    "DISTINCT",
    "AS",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "RETURNING",
    "ASC",
    "DESC",
    "UNION",
    "ALL",
    "EXISTS",
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COALESCE",
    "NOW",
    "TRUE",
    "FALSE",
    "PRIMARY",
    "KEY",
    "FOREIGN",
    "REFERENCES",
    "DEFAULT",
    "UNIQUE",
    "WITH",
    "RECURSIVE",
    "EXPLAIN",
    "ANALYZE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "GRANT",
    "REVOKE",
    "CAST",
    "INTERVAL",
    "DATE",
    "TIMESTAMP",
    "BOOLEAN",
    "INTEGER",
    "BIGINT",
    "TEXT",
    "NUMERIC",
    "JSONB",
    "UUID",
    "OVER",
    "PARTITION",
    "WINDOW",
];

/// PostgreSQL-only keywords dropped from MySQL completion.
const SQL_KEYWORDS_POSTGRES_ONLY: &[&str] = &["ILIKE", "RETURNING", "JSONB"];

/// MySQL/MariaDB-specific keywords added to completion.
const SQL_KEYWORDS_MYSQL_ONLY: &[&str] = &[
    "REPLACE",
    "SHOW",
    "DESCRIBE",
    "USE",
    "DATABASES",
    "DATABASE",
    "TABLES",
    "COLUMNS",
    "ENGINE",
    "AUTO_INCREMENT",
    "UNSIGNED",
    "CHANGE",
    "MODIFY",
    "RENAME",
    "LOCK",
    "UNLOCK",
];

/// SQL keywords offered for completion for a database kind.
fn completion_keywords(kind: DbKind) -> Vec<&'static str> {
    match kind {
        DbKind::MySql => {
            let mut keywords: Vec<&'static str> = SQL_KEYWORDS
                .iter()
                .copied()
                .filter(|keyword| !SQL_KEYWORDS_POSTGRES_ONLY.contains(keyword))
                .collect();
            keywords.extend_from_slice(SQL_KEYWORDS_MYSQL_ONLY);
            keywords
        }
        _ => SQL_KEYWORDS.to_vec(),
    }
}

fn completion_candidates(s: &AppState, prefix: &str, kind: DbKind) -> Vec<String> {
    let needle = prefix.to_lowercase();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut push = |candidate: String| {
        if needle.is_empty() || candidate.to_lowercase().starts_with(&needle) {
            let key = candidate.to_lowercase();
            if seen.insert(key) {
                out.push(candidate);
            }
        }
    };
    if s.explorer.selected_schema.is_some() {
        for table in &s.explorer.tables {
            push(table.name.clone());
        }
    }
    if let Some(session) = s.conn.active_session {
        for data in s.data_tabs.values() {
            if data.session_id != session {
                continue;
            }
            if let Some(schema) = &data.schema_info {
                for column in &schema.columns {
                    push(column.name.clone());
                }
            }
        }
    }
    for keyword in completion_keywords(kind) {
        push(keyword.to_string());
    }
    out.truncate(100);
    out
}

// ---------------------------------------------------------------------------
// AppState integration
// ---------------------------------------------------------------------------

impl AppState {
    pub fn sql_tab(&self, tab_id: &str) -> Option<&SqlTabState> {
        self.sql_tabs.get(tab_id)
    }

    pub fn sql_tab_mut(&mut self, tab_id: &str) -> Option<&mut SqlTabState> {
        self.sql_tabs.get_mut(tab_id)
    }

    fn sql_statement_timeout(&self, session_id: Uuid) -> Option<u64> {
        if let Some(ms) = self.conn.session_timeouts.get(&session_id) {
            return Some(*ms);
        }
        let profile_id = self.conn.session(session_id)?.profile_id;
        self.conn
            .profile(profile_id)
            .map(|profile| profile.statement_timeout_ms)
    }

    fn sql_session_read_only(&self, session_id: Uuid) -> bool {
        self.conn
            .session(session_id)
            .map(|session| session.access_mode == AccessMode::ReadOnly)
            .unwrap_or(true)
    }

    pub(crate) fn sql_dialect(&self, session_id: Uuid) -> SqlDialect {
        self.conn
            .session(session_id)
            .map(|session| session.kind.dialect())
            .unwrap_or(SqlDialect::Postgres)
    }

    fn update_sql_stats(&mut self, tab_id: &str) {
        let Some(state) = self.sql_tabs.get(tab_id) else {
            return;
        };
        let session_id = state.session_id;
        let stats = state.stats();
        self.tabs.set_stats(session_id, tab_id, stats);
    }

    #[allow(clippy::too_many_arguments)]
    fn start_sql_run(
        &mut self,
        tab_id: &str,
        sql: String,
        full_sql: String,
        base_offset: usize,
        confirmed_dangerous: bool,
        max_rows: Option<usize>,
        tx: &mut Tx,
    ) -> bool {
        let Some(session_id) = self.sql_tabs.get(tab_id).map(|state| state.session_id) else {
            return false;
        };
        if self.sql_tabs.get(tab_id).is_some_and(|state| state.running) {
            return false;
        }
        let timeout_ms = self.sql_statement_timeout(session_id);
        let read_only = self.sql_session_read_only(session_id);
        let dialect = self.sql_dialect(session_id);
        let demo = self.sql_tabs.get(tab_id).is_some_and(|state| state.demo);
        let core = Arc::clone(&self.core);

        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return false;
        };
        state.run_token = state.run_token.wrapping_add(1);
        let run_token = state.run_token;
        state.running = true;
        state.started_at = Some(tx.clock());
        state.live_ms = 0.0;
        state.live_due = Some(tx.clock() + 0.1);
        tx.wake_after_key(state.live_wake, std::time::Duration::from_millis(100));
        state.sorting = None;
        state.sort_error = None;
        state.neutral_message = None;
        state.run_error = None;
        state.error_position = None;
        state.error_offset = None;
        state.pending_danger = None;
        state.export_notice = None;
        state.export_error = None;
        state.outcome = None;
        state.active_result = 0;
        state.last_elapsed_ms = None;
        state.completion = CompletionState::default();
        state.demo_cancel.store(false, Ordering::SeqCst);
        let cancel_flag = Arc::clone(&state.demo_cancel);
        self.tabs.set_stats(session_id, tab_id, None);

        let tab_id_owned = tab_id.to_string();
        if demo {
            let sql_worker = sql.clone();
            let full_worker = full_sql.clone();
            bridge::run_latest(
                &state.task,
                (
                    tab_id_owned,
                    run_token,
                    sql_worker,
                    full_worker,
                    base_offset,
                    max_rows,
                    timeout_ms,
                ),
                move |(tab, token, sql_worker, full_worker, base_offset, max_rows, timeout_ms)| async move {
                    let result = demo_execute(
                        sql_worker.clone(),
                        confirmed_dangerous,
                        read_only,
                        max_rows,
                        dialect,
                        cancel_flag,
                    )
                    .await
                    .map(|outcome| {
                        let mut prepared = prepare_outcome(outcome);
                        attach_sources(
                            &mut prepared,
                            &sql_worker,
                            base_offset,
                            &full_worker,
                            dialect,
                        );
                        prepared
                    });
                    SqlFetch {
                        tab_id: tab,
                        run_token: token,
                        result,
                        executed_sql: sql_worker,
                        full_sql: full_worker,
                        base_offset,
                        max_rows,
                        timeout_ms,
                        executed: true,
                        sort_result: None,
                    }
                },
            );
        } else {
            let request = QueryRequest {
                sql: sql.clone(),
                confirmed_dangerous,
                max_rows,
            };
            let sql_worker = sql.clone();
            let full_worker = full_sql.clone();
            bridge::run_latest(
                &state.task,
                (
                    tab_id_owned,
                    run_token,
                    core,
                    session_id,
                    request,
                    sql_worker,
                    full_worker,
                    base_offset,
                    max_rows,
                    timeout_ms,
                ),
                move |(
                    tab,
                    token,
                    core,
                    session_id,
                    request,
                    sql_worker,
                    full_worker,
                    base_offset,
                    max_rows,
                    timeout_ms,
                )| async move {
                    let result = service::query_execute(&core, session_id, &request)
                        .await
                        .map(|outcome| {
                            let mut prepared = prepare_outcome(outcome);
                            attach_sources(
                                &mut prepared,
                                &sql_worker,
                                base_offset,
                                &full_worker,
                                dialect,
                            );
                            prepared
                        });
                    SqlFetch {
                        tab_id: tab,
                        run_token: token,
                        result,
                        executed_sql: sql_worker,
                        full_sql: full_worker,
                        base_offset,
                        max_rows,
                        timeout_ms,
                        executed: true,
                        sort_result: None,
                    }
                },
            );
        }
        true
    }

    /// Run the selection (when non-empty) or the whole editor.
    pub fn sql_run(&mut self, tab_id: &str, tx: &mut Tx) -> bool {
        let Some(state) = self.sql_tabs.get(tab_id) else {
            return false;
        };
        if state.running {
            return false;
        }
        let (sql, base_offset, full_sql) = state.run_range();
        let max_rows = state.max_rows;
        if sql.trim().is_empty() {
            let session_id = state.session_id;
            let Some(state) = self.sql_tabs.get_mut(tab_id) else {
                return false;
            };
            state.outcome = None;
            state.sorting = None;
            state.sort_error = None;
            state.run_error = None;
            state.error_position = None;
            state.error_offset = None;
            state.last_elapsed_ms = None;
            state.neutral_message = Some(t!("sql.run.nothing").to_string());
            state.pending_danger = None;
            self.tabs.set_stats(
                session_id,
                tab_id,
                Some(TabStats {
                    rows: None,
                    has_more: false,
                    elapsed_ms: None,
                }),
            );
            return true;
        }
        // Clear a stale error highlight before the next run.
        if let Some(state) = self.sql_tabs.get_mut(tab_id) {
            state.error_position = None;
            state.error_offset = None;
        }
        self.start_sql_run(tab_id, sql, full_sql, base_offset, false, max_rows, tx)
    }

    /// Cycle the sort of one result column: rewrite the statement's `ORDER BY`
    /// in the editor and re-run only that statement, read-only.
    pub fn sql_sort_click(
        &mut self,
        tab_id: &str,
        result_index: usize,
        column_id: &str,
        tx: &mut Tx,
    ) {
        let Some(session_id) = self.sql_tabs.get(tab_id).map(|state| state.session_id) else {
            return;
        };
        let timeout_ms = self.sql_statement_timeout(session_id);
        let dialect = self.sql_dialect(session_id);
        let core = Arc::clone(&self.core);
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return;
        };
        let running = state.running;
        let Some(SqlResultState::Rows { grid, source, .. }) = state
            .outcome
            .as_mut()
            .and_then(|outcome| outcome.results.get_mut(result_index))
        else {
            return;
        };
        // The table widget tracks a single sort column only; ours live in the
        // SQL and are drawn by the header cells.
        grid.grid.clear_sort();
        if running || grid.sort.is_none() {
            return;
        }
        let (Some(column), Some(source)) = (column_index_from_id(column_id), source.clone()) else {
            return;
        };
        let names: Vec<String> = grid.columns.iter().map(|c| c.name.clone()).collect();
        let unique_key = grid.unique_key.clone();
        tx.instant();
        let Some(start) = locate_statement(&state.edit.text, &source, dialect) else {
            state.sort_error = Some(DisplayError::from_message(t!("sql.sort.stale")));
            return;
        };
        let Some(edit) =
            db_core::toggle_statement_sort(&source.sql, &names, column, &unique_key, dialect)
        else {
            state.sort_error = Some(DisplayError::from_message(t!("sql.sort.unavailable")));
            return;
        };
        let mut sql = source.sql.clone();
        sql.replace_range(edit.range.clone(), &edit.text);

        apply_editor_edit(
            &mut state.edit,
            start + edit.range.start..start + edit.range.end,
            &edit.text,
        );
        state.completion = CompletionState::default();
        state.error_position = None;
        state.error_offset = None;
        let full_sql = state.edit.text.clone();
        self.tabs.set_sql(session_id, tab_id, &full_sql);

        if let Some(outcome) = state.outcome.as_mut() {
            for (index, result) in outcome.results.iter_mut().enumerate() {
                let SqlResultState::Rows {
                    grid,
                    source: other,
                    ..
                } = result
                else {
                    continue;
                };
                if index == result_index {
                    grid.sort = db_core::statement_sort(&sql, &names, dialect);
                    if let Some(other) = other {
                        other.sql = sql.clone();
                        other.offset = start;
                    }
                } else if let Some(other) = other
                    && other.offset > source.offset
                {
                    // Moved by earlier typing and by the length of this edit.
                    other.offset = (other.offset + start + sql.len())
                        .saturating_sub(source.offset + source.sql.len());
                }
            }
        }

        state.run_token = state.run_token.wrapping_add(1);
        state.running = true;
        state.sorting = Some(result_index);
        state.sort_error = None;
        state.neutral_message = None;
        state.run_error = None;
        state.started_at = Some(tx.clock());
        state.live_ms = 0.0;
        state.live_due = Some(tx.clock() + 0.1);
        tx.wake_after_key(state.live_wake, std::time::Duration::from_millis(100));
        state.demo_cancel.store(false, Ordering::SeqCst);
        let cancel_flag = Arc::clone(&state.demo_cancel);

        let demo = state.demo;
        let fetch = SortFetch {
            tab_id: tab_id.to_string(),
            run_token: state.run_token,
            sql,
            full_sql,
            offset: start,
            max_rows: state.max_rows,
            timeout_ms,
            result_index,
        };
        if demo {
            bridge::run_latest(&state.task, fetch, move |fetch| async move {
                let result = demo_execute(
                    fetch.sql.clone(),
                    false,
                    true,
                    fetch.max_rows,
                    dialect,
                    cancel_flag,
                )
                .await;
                fetch.finish(result, dialect)
            });
        } else {
            bridge::run_latest(
                &state.task,
                (core, fetch),
                move |(core, fetch)| async move {
                    let result =
                        service::query_execute_read(&core, session_id, &fetch.sql, fetch.max_rows)
                            .await;
                    fetch.finish(result, dialect)
                },
            );
        }
    }

    pub fn sql_cancel(&mut self, tab_id: &str, _tx: &mut Tx) -> bool {
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return false;
        };
        if !state.running {
            return false;
        }
        if state.demo {
            state.demo_cancel.store(true, Ordering::SeqCst);
            return true;
        }
        let session_id = state.session_id;
        let core = Arc::clone(&self.core);
        bridge::run_latest(
            &state.cancel_task,
            (core, session_id),
            move |(core, session_id)| async move { service::query_cancel(&core, session_id).await },
        );
        true
    }

    pub fn sql_select_result(&mut self, tab_id: &str, index: usize, tx: &mut Tx) {
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return;
        };
        let Some(outcome) = state.outcome.as_ref() else {
            return;
        };
        if index >= outcome.results.len() {
            return;
        }
        state.active_result = index;
        self.update_sql_stats(tab_id);
        tx.instant();
    }

    pub fn sql_set_max_rows(&mut self, tab_id: &str, max_rows: Option<usize>) {
        if let Some(state) = self.sql_tabs.get_mut(tab_id) {
            state.max_rows = max_rows;
        }
    }

    pub fn sql_dismiss_error(&mut self, tab_id: &str) {
        if let Some(state) = self.sql_tabs.get_mut(tab_id) {
            state.run_error = None;
            state.error_position = None;
            state.error_offset = None;
        }
    }

    pub fn sql_clear_error_position(&mut self, tab_id: &str) {
        if let Some(state) = self.sql_tabs.get_mut(tab_id) {
            state.error_position = None;
            state.error_offset = None;
        }
    }

    pub fn sql_danger_cancel(&mut self, tx: &mut Tx) {
        let Some((tab_id, _pending)) = self.sql_pending_danger_owned() else {
            self.dialogs.close(DialogId::SqlDanger);
            return;
        };
        if let Some(state) = self.sql_tabs.get_mut(&tab_id) {
            state.pending_danger = None;
            state.neutral_message = Some(t!("sql.run.cancelled_not_executed").to_string());
        }
        self.dialogs.close(DialogId::SqlDanger);
        tx.instant();
    }

    pub fn sql_danger_confirm(&mut self, tx: &mut Tx) {
        let Some((tab_id, pending)) = self.sql_pending_danger_owned() else {
            self.dialogs.close(DialogId::SqlDanger);
            return;
        };
        if let Some(state) = self.sql_tabs.get_mut(&tab_id) {
            state.pending_danger = None;
        }
        self.dialogs.close(DialogId::SqlDanger);
        self.start_sql_run(
            &tab_id,
            pending.sql,
            pending.full_sql,
            pending.base_offset,
            true,
            pending.max_rows,
            tx,
        );
        tx.instant();
    }

    /// Pending danger from the active tab, or any tab if the dialog is open.
    pub fn sql_pending_danger(&self) -> Option<(&str, &PendingDanger)> {
        if let Some(tab_id) = self.active_tab_id()
            && let Some(state) = self.sql_tabs.get(tab_id)
            && let Some(pending) = state.pending_danger.as_ref()
        {
            return Some((tab_id, pending));
        }
        for (tab_id, state) in &self.sql_tabs {
            if let Some(pending) = state.pending_danger.as_ref() {
                return Some((tab_id.as_str(), pending));
            }
        }
        None
    }

    fn sql_pending_danger_owned(&self) -> Option<(String, PendingDanger)> {
        self.sql_pending_danger()
            .map(|(tab_id, pending)| (tab_id.to_string(), pending.clone()))
    }

    // -- editor edits, completion -------------------------------------------

    pub fn sql_editor_changed(&mut self, tab_id: &str, tx: &mut Tx) {
        let (text, session_id) = match self.sql_tabs.get(tab_id) {
            Some(state) => (state.edit.text.clone(), state.session_id),
            None => return,
        };
        self.tabs.set_sql(session_id, tab_id, &text);
        self.sql_refresh_completion(tab_id, tx);
    }

    pub fn sql_editor_selection_changed(&mut self, tab_id: &str, tx: &mut Tx) {
        self.sql_refresh_completion(tab_id, tx);
    }

    fn word_prefix(edit: &TextEdit) -> (usize, usize, String) {
        let caret = edit.focus.min(edit.text.len());
        let mut start = caret;
        while start > 0 {
            let ch = edit.text[..start].chars().next_back();
            match ch {
                Some(c) if c.is_alphanumeric() || c == '_' => {
                    start -= c.len_utf8();
                }
                _ => break,
            }
        }
        (start, caret, edit.text[start..caret].to_string())
    }

    pub fn sql_refresh_completion(&mut self, tab_id: &str, tx: &mut Tx) {
        enum Prefix {
            Close,
            Keep(usize, usize, String),
        }
        let prefix = {
            let Some(state) = self.sql_tabs.get(tab_id) else {
                return;
            };
            if state.edit.anchor != state.edit.focus {
                Prefix::Close
            } else {
                let (start, end, prefix) = Self::word_prefix(&state.edit);
                if start == end {
                    Prefix::Close
                } else {
                    Prefix::Keep(start, end, prefix)
                }
            }
        };
        let (start, end, prefix, session_id) = match prefix {
            Prefix::Close => {
                self.sql_completion_close(tab_id, tx);
                return;
            }
            Prefix::Keep(start, end, prefix) => {
                let Some(session_id) = self.sql_tabs.get(tab_id).map(|state| state.session_id)
                else {
                    return;
                };
                (start, end, prefix, session_id)
            }
        };
        let kind = self
            .conn
            .session(session_id)
            .map(|session| session.kind)
            .unwrap_or(DbKind::Postgres);
        let items = completion_candidates(self, &prefix, kind);
        if items.is_empty() {
            self.sql_completion_close(tab_id, tx);
            return;
        }
        let changed = {
            let Some(state) = self.sql_tabs.get_mut(tab_id) else {
                return;
            };
            let changed = !state.completion.open
                || state.completion.items != items
                || state.completion.prefix_start != start
                || state.completion.prefix_end != end;
            state.completion.open = true;
            state.completion.items = items;
            state.completion.prefix_start = start;
            state.completion.prefix_end = end;
            if changed || state.completion.active >= state.completion.items.len() {
                state.completion.active = 0;
            }
            changed
        };
        if changed {
            tx.instant();
        }
    }

    pub fn sql_completion_open_explicit(&mut self, tab_id: &str, tx: &mut Tx) -> bool {
        let (start, end, prefix, kind) = {
            let Some(state) = self.sql_tabs.get(tab_id) else {
                return false;
            };
            let (start, end, prefix) = Self::word_prefix(&state.edit);
            let kind = self
                .conn
                .session(state.session_id)
                .map(|session| session.kind)
                .unwrap_or(DbKind::Postgres);
            (start, end, prefix, kind)
        };
        let items = completion_candidates(self, &prefix, kind);
        if items.is_empty() {
            return false;
        }
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return false;
        };
        state.completion.open = true;
        state.completion.items = items;
        state.completion.active = 0;
        state.completion.prefix_start = start;
        state.completion.prefix_end = end;
        tx.instant();
        true
    }

    pub fn sql_completion_close(&mut self, tab_id: &str, tx: &mut Tx) {
        if let Some(state) = self.sql_tabs.get_mut(tab_id)
            && state.completion.open
        {
            state.completion = CompletionState::default();
            tx.instant();
        }
    }

    pub fn sql_completion_move(&mut self, tab_id: &str, delta: i32, tx: &mut Tx) -> bool {
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return false;
        };
        if !state.completion.open || state.completion.items.is_empty() {
            return false;
        }
        let len = state.completion.items.len() as i32;
        let next = (state.completion.active as i32 + delta).rem_euclid(len);
        state.completion.active = next as usize;
        tx.instant();
        true
    }

    /// Accept the active (or named) completion candidate, replacing the word
    /// prefix under the caret.
    pub fn sql_completion_accept(
        &mut self,
        tab_id: &str,
        candidate: Option<&str>,
        tx: &mut Tx,
    ) -> bool {
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return false;
        };
        if !state.completion.open {
            return false;
        }
        let choice = match candidate {
            Some(value) => value.to_string(),
            None => match state.completion.items.get(state.completion.active) {
                Some(item) => item.clone(),
                None => return false,
            },
        };
        let start = state.completion.prefix_start.min(state.edit.text.len());
        let end = state
            .completion
            .prefix_end
            .min(state.edit.text.len())
            .max(start);
        state.edit.set_selection(start, end);
        state.edit.insert(&choice);
        let caret = start + choice.len();
        state.edit.set_caret(caret);
        state.completion = CompletionState::default();
        let text = state.edit.text.clone();
        let session_id = state.session_id;
        self.tabs.set_sql(session_id, tab_id, &text);
        let editor_key = format!("sql-editor-{tab_id}");
        tx.focus(editor_key, false);
        tx.instant();
        true
    }

    /// Key interception for the SQL code editor (Mod+Enter run, Esc cancel,
    /// completion navigation/accept).
    pub fn sql_editor_key(&mut self, tab_id: &str, ev: &KeyEvent, tx: &mut Tx) -> bool {
        if ev.mods.ctrl && ev.key == Key::Tab && !ev.mods.alt {
            self.cycle_tab(if ev.mods.shift { -1 } else { 1 });
            return true;
        }
        if ev.mods.cmd && ev.key == Key::Enter && !ev.mods.alt && !ev.mods.shift {
            self.sql_run(tab_id, tx);
            return true;
        }
        if matches!(&ev.key, Key::Text(text) if text == " ")
            && (ev.mods.ctrl || ev.mods.cmd)
            && !ev.mods.alt
            && !ev.mods.shift
        {
            self.sql_completion_open_explicit(tab_id, tx);
            return true;
        }
        if ev.key == Key::Escape {
            let running = self.sql_tabs.get(tab_id).is_some_and(|state| state.running);
            if running {
                self.sql_cancel(tab_id, tx);
                return true;
            }
            if self
                .sql_tabs
                .get(tab_id)
                .is_some_and(|state| state.completion.open)
            {
                self.sql_completion_close(tab_id, tx);
                return true;
            }
            return false;
        }
        let completion_open = self
            .sql_tabs
            .get(tab_id)
            .is_some_and(|state| state.completion.open);
        if completion_open {
            match ev.key {
                Key::Down if !ev.mods.alt => {
                    return self.sql_completion_move(tab_id, 1, tx);
                }
                Key::Up if !ev.mods.alt => {
                    return self.sql_completion_move(tab_id, -1, tx);
                }
                Key::Enter | Key::Tab
                    if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.shift =>
                {
                    return self.sql_completion_accept(tab_id, None, tx);
                }
                _ => {}
            }
        }
        false
    }

    // -- export --------------------------------------------------------------

    pub fn sql_begin_export(&mut self, tab_id: &str, format: ExportFormat, tx: &mut Tx) {
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return;
        };
        if state.running || state.exporting {
            return;
        }
        state.export_menu.close();
        state.export_error = None;
        state.export_notice = None;
        let (sql, _base, _full) = state.run_range();
        if sql.trim().is_empty() {
            return;
        }
        let (label, ext, filter_label) = match format {
            ExportFormat::Csv => ("CSV", "csv", "CSV"),
            ExportFormat::Json => ("JSON", "json", "JSON"),
        };
        let mut options = rune::FileDialogOptions::new()
            .filter(filter_label, &[ext])
            .confirm_label(t!("sql.export.confirm"));
        options.title = tf!("sql.export.dialog_title", format = label);
        options.file_name = Some(format!("query-result.{ext}"));
        let tab_id_owned = tab_id.to_string();
        tx.save_file(options, move |s: &mut AppState, result, _tx| {
            s.sql_export_chosen(&tab_id_owned, format, result);
        });
    }

    fn sql_export_chosen(
        &mut self,
        tab_id: &str,
        format: ExportFormat,
        result: rune::FileDialogResult,
    ) {
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return;
        };
        let (sql, _base, _full) = state.run_range();
        let demo = state.demo;
        let session_id = state.session_id;
        match result {
            Ok(Some(path)) => {
                state.exporting = true;
                state.export_error = None;
                state.export_notice = None;
                let tab_id_owned = tab_id.to_string();
                if demo {
                    let path_string = path.to_string_lossy().into_owned();
                    bridge::run_latest_sync(
                        &state.export_task,
                        (tab_id_owned, sql, path_string),
                        move |(tab, sql, path)| {
                            let mut export = demo_sql_export(&sql, None);
                            export.path = path;
                            SqlExportFetch {
                                tab_id: tab,
                                result: Ok(export),
                            }
                        },
                    );
                } else {
                    let core = Arc::clone(&self.core);
                    bridge::run_latest(
                        &state.export_task,
                        (tab_id_owned, core, session_id, sql, path),
                        move |(tab, core, session_id, sql, path)| async move {
                            let result = service::query_export_to_path(
                                &core, session_id, &sql, format, &path,
                            )
                            .await;
                            SqlExportFetch {
                                tab_id: tab,
                                result,
                            }
                        },
                    );
                }
            }
            Ok(None) => {
                state.exporting = false;
                state.export_notice = Some(DataExportNotice {
                    tone: ExportTone::Info,
                    text: t!("sql.export.cancelled").into(),
                });
            }
            Err(err) => {
                state.exporting = false;
                state.export_error = Some(DisplayError::from_message(tf!(
                    "sql.export.dialog_failed",
                    error = err
                )));
            }
        }
    }

    // -- split resize --------------------------------------------------------

    pub fn sql_set_split(&mut self, tab_id: &str, value: f32, persist: bool) {
        let clamped = clamp_sql_split(value);
        if let Some(state) = self.sql_tabs.get_mut(tab_id) {
            state.split_fraction = clamped;
        }
        self.prefs.sql_split = clamped;
        if persist {
            self.persist_prefs();
        }
    }

    pub fn sql_split_key(&mut self, tab_id: &str, ev: &KeyEvent, tx: &mut Tx) -> bool {
        let current = self
            .sql_tabs
            .get(tab_id)
            .map(|state| state.split_fraction)
            .unwrap_or(SQL_SPLIT_DEFAULT);
        let next = match ev.key {
            Key::Up => Some(current - 0.03),
            Key::Down => Some(current + 0.03),
            Key::Home => Some(crate::prefs::SQL_SPLIT_MIN),
            Key::End => Some(crate::prefs::SQL_SPLIT_MAX),
            _ => None,
        };
        if let Some(next) = next {
            self.sql_set_split(tab_id, next, true);
            tx.instant();
            true
        } else {
            false
        }
    }

    // -- poll ----------------------------------------------------------------

    pub fn poll_sql_tabs(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;

        // Live elapsed timer while queries run (10 Hz, matching the status UI).
        for state in self.sql_tabs.values_mut() {
            if state.running
                && let Some(started) = state.started_at
            {
                let next_ms = ((now - started).max(0.0) * 1000.0).round();
                if let Some(due) = state.live_due
                    && now >= due
                {
                    if (next_ms - state.live_ms).abs() >= 1.0 {
                        state.live_ms = next_ms;
                        changed = true;
                    }
                    state.live_due = Some(now + 0.1);
                    tx.wake_after_key(state.live_wake, std::time::Duration::from_millis(100));
                }
            }
        }

        let mut changes: Vec<SqlChange> = Vec::new();
        for (tab_id, state) in self.sql_tabs.iter_mut() {
            if let Some(fetch) = state.task.take() {
                changes.push(SqlChange::Run(tab_id.clone(), fetch));
            }
            if let Some(result) = state.cancel_task.take() {
                changes.push(SqlChange::Cancel(tab_id.clone(), result));
            }
            if let Some(fetch) = state.export_task.take() {
                changes.push(SqlChange::Export(fetch));
            }
            if let Some(fetch) = state.keys_task.take() {
                changes.push(SqlChange::Keys(tab_id.clone(), fetch));
            }
        }
        for change in changes {
            changed = true;
            match change {
                SqlChange::Run(tab_id, fetch) => self.apply_sql_fetch(&tab_id, fetch, now, tx),
                SqlChange::Cancel(tab_id, result) => {
                    if let Err(err) = result
                        && let Some(state) = self.sql_tabs.get_mut(&tab_id)
                    {
                        let error = Some(DisplayError::from_command_error(&err));
                        if state.sorting.is_some() {
                            state.sort_error = error;
                        } else {
                            state.run_error = error;
                        }
                    }
                }
                SqlChange::Export(fetch) => self.apply_sql_export(fetch),
                SqlChange::Keys(tab_id, fetch) => self.apply_sql_keys(&tab_id, fetch),
            }
        }

        changed |= self.poll_sql_result_grids(now);

        // Focus the editor once when a SQL tab is created/activated. A dialog
        // keeps the focus until it closes.
        if !self.dialogs.is_open()
            && let Some(tab_id) = self.active_tab_id().map(str::to_string)
            && let Some(state) = self.sql_tabs.get_mut(&tab_id)
            && state.focus_pending
        {
            state.focus_pending = false;
            let editor_key = state.editor_key();
            tx.focus(editor_key, false);
        }

        if changed {
            tx.instant();
        }
        changed
    }

    fn apply_sql_fetch(&mut self, tab_id: &str, fetch: SqlFetch, now: f64, tx: &mut Tx) {
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return;
        };
        if fetch.run_token != state.run_token || !fetch.executed {
            return;
        }
        let started = state.started_at.unwrap_or(now);
        let wall_ms = ((now - started).max(0.0) * 1000.0).max(0.0);
        state.running = false;
        state.started_at = None;
        state.live_due = None;
        tx.cancel_wake(state.live_wake);
        state.last_elapsed_ms = Some(wall_ms);
        if let Some(result_index) = fetch.sort_result {
            state.sorting = None;
            self.apply_sql_sort(tab_id, result_index, fetch, tx);
            return;
        }
        let session_id = state.session_id;
        match fetch.result {
            Ok(prepared) => {
                let outcome = build_outcome_state(tab_id, state.run_token, prepared);
                state.last_elapsed_ms = Some(outcome.elapsed_ms);
                state.outcome = Some(outcome);
                state.active_result = 0;
                state.run_error = None;
                state.error_position = None;
                state.error_offset = None;
                state.neutral_message = None;
                state.pending_danger = None;
            }
            Err(err) => {
                let display = DisplayError::from_command_error(&err);
                let kind = err.kind_str();
                match kind {
                    "confirmationRequired" => {
                        if let CommandError::Db(DbError::ConfirmationRequired { dangers }) = err {
                            state.pending_danger = Some(PendingDanger {
                                sql: fetch.executed_sql.clone(),
                                base_offset: fetch.base_offset,
                                full_sql: fetch.full_sql.clone(),
                                max_rows: fetch.max_rows,
                                dangers,
                            });
                            self.dialogs.open(DialogId::SqlDanger);
                        }
                    }
                    "cancelled" => {
                        state.neutral_message = Some(t!("sql.run.query_cancelled").to_string());
                    }
                    "readOnlyViolation" => {
                        // Parse the English message; `display.message` is translated.
                        let parsed = parse_read_only_violation(&err.to_dto().message);
                        let message = match parsed {
                            Some(info) => tf!(
                                "sql.read_only.statement",
                                number = statement_number(info.statement_index),
                                reason = localize_error(&info.reason),
                            ),
                            None => t!("sql.read_only.session").to_string(),
                        };
                        state.run_error = Some(DisplayError {
                            kind: "readOnlyViolation".into(),
                            message,
                            code: display.code,
                            detail: display.detail,
                            hint: Some(t!("sql.read_only.hint").into()),
                            position: None,
                        });
                    }
                    "timeout" => {
                        state.run_error = Some(DisplayError {
                            kind: "timeout".into(),
                            message: timeout_message(fetch.timeout_ms),
                            code: display.code,
                            detail: display.detail,
                            hint: Some(t!("sql.timeout.hint").into()),
                            position: None,
                        });
                    }
                    _ => {
                        if let Some(position) = display.position
                            && let Some((line_col, byte)) = resolve_executed_position_bytes(
                                &fetch.full_sql,
                                &fetch.executed_sql,
                                fetch.base_offset,
                                position as i64,
                            )
                        {
                            state.error_position = Some(line_col);
                            state.error_offset = Some(byte);
                            state.edit.set_caret(byte);
                            let editor_key = state.editor_key();
                            tx.focus(editor_key, false);
                        }
                        state.run_error = Some(display);
                    }
                }
            }
        }

        // Update status-bar stats for the fetched outcome/error.
        let stats = if let Some(state) = self.sql_tabs.get(tab_id) {
            if state.outcome.is_some() {
                state.stats()
            } else {
                let wall = state.last_elapsed_ms;
                Some(TabStats {
                    rows: None,
                    has_more: false,
                    elapsed_ms: wall,
                })
            }
        } else {
            None
        };
        self.tabs.set_stats(session_id, tab_id, stats);
        // A later `SET search_path`, `USE` or DDL could change what a name in an
        // earlier statement refers to.
        let dialect = self.sql_dialect(session_id);
        let keys_allowed = db_core::check_read_only_with(&fetch.executed_sql, dialect).is_ok();
        if let Some(outcome) = self
            .sql_tabs
            .get_mut(tab_id)
            .and_then(|state| state.outcome.as_mut())
        {
            outcome.keys_allowed = keys_allowed;
        }
        self.start_sql_keys(tab_id);
    }

    /// Put the re-run rows of a header sort into their result. A failure keeps
    /// the old rows.
    fn apply_sql_sort(&mut self, tab_id: &str, result_index: usize, fetch: SqlFetch, tx: &mut Tx) {
        let Some(state) = self.sql_tabs.get_mut(tab_id) else {
            return;
        };
        let prepared = match fetch.result {
            Ok(prepared) => prepared,
            Err(err) => {
                let mut error = DisplayError::from_command_error(&err);
                match err.kind_str() {
                    "cancelled" => error.message = t!("sql.run.query_cancelled").to_string(),
                    "timeout" => error.message = timeout_message(fetch.timeout_ms),
                    _ => {}
                }
                // Positions refer to the statement, not to the editor.
                error.position = None;
                state.sort_error = Some(error);
                return;
            }
        };
        let elapsed_ms = prepared.elapsed_ms;
        let Some(PreparedStatementResult::Rows { page, sort, .. }) =
            prepared.results.into_iter().next()
        else {
            return;
        };
        let run_token = state.run_token;
        let Some(outcome) = state.outcome.as_mut() else {
            return;
        };
        let Some(grid) = outcome
            .results
            .get_mut(result_index)
            .and_then(SqlResultState::grid_mut)
        else {
            return;
        };
        let same_columns = grid
            .columns
            .iter()
            .map(|column| &column.name)
            .eq(page.columns.iter().map(|column| &column.name));
        if same_columns {
            grid.replace_page(page);
        } else {
            let height = grid.grid_height;
            *grid = ResultGridState::from_prepared(
                page,
                format!("sql-grid-{tab_id}-{run_token}-{result_index}"),
            );
            grid.grid_height = height;
            grid.sort = sort;
        }
        let viewport = format!("{}/viewport-scroll-area/viewport", grid.grid_key);
        tx.scroll_to_instant(viewport, 0.0, 0.0);
        outcome.elapsed_ms = elapsed_ms;
        state.last_elapsed_ms = Some(elapsed_ms);
        if self
            .cell_menu
            .as_ref()
            .is_some_and(|menu| menu.owner.tab_id() == tab_id)
        {
            self.cell_menu = None;
        }
        self.update_sql_stats(tab_id);
        if !same_columns {
            self.start_sql_keys(tab_id);
        }
    }

    /// Look up PK/FK metadata for the rows results now shown in `tab_id`.
    fn start_sql_keys(&mut self, tab_id: &str) {
        let Some(state) = self.sql_tabs.get(tab_id) else {
            return;
        };
        let Some(outcome) = state.outcome.as_ref() else {
            return;
        };
        if !outcome.keys_allowed {
            return;
        }
        let requests: Vec<KeysRequest> = outcome
            .results
            .iter()
            .enumerate()
            .filter_map(|(result_index, result)| match result {
                SqlResultState::Rows {
                    grid,
                    source: Some(source),
                    ..
                } => Some(KeysRequest {
                    result_index,
                    sql: source.sql.clone(),
                    columns: grid
                        .columns
                        .iter()
                        .map(|column| column.name.clone())
                        .collect(),
                }),
                _ => None,
            })
            .collect();
        if requests.is_empty() {
            return;
        }
        let token = outcome.token;
        if state.demo {
            bridge::run_latest_sync(&state.keys_task, requests, move |requests| SqlKeysFetch {
                token,
                keys: demo_result_keys(requests),
            });
        } else {
            let core = Arc::clone(&self.core);
            bridge::run_latest(
                &state.keys_task,
                (core, state.session_id, requests),
                move |(core, session_id, requests)| async move {
                    SqlKeysFetch {
                        token,
                        keys: fetch_result_keys(core, session_id, requests).await,
                    }
                },
            );
        }
    }

    fn apply_sql_keys(&mut self, tab_id: &str, fetch: SqlKeysFetch) {
        let Some(outcome) = self
            .sql_tabs
            .get_mut(tab_id)
            .and_then(|state| state.outcome.as_mut())
        else {
            return;
        };
        if outcome.token != fetch.token {
            return;
        }
        for (index, keys) in fetch.keys {
            if let Some(grid) = outcome
                .results
                .get_mut(index)
                .and_then(SqlResultState::grid_mut)
            {
                grid.apply_keys(keys);
            }
        }
    }

    fn apply_sql_export(&mut self, fetch: SqlExportFetch) {
        let Some(state) = self.sql_tabs.get_mut(&fetch.tab_id) else {
            return;
        };
        state.exporting = false;
        match fetch.result {
            Ok(export) => {
                state.export_error = None;
                state.export_notice = Some(DataExportNotice {
                    tone: ExportTone::Ok,
                    text: tn!(
                        "sql.export.rows_to",
                        export.rows,
                        rows = crate::tokens::format_integer(export.rows as i64),
                        path = export.path,
                    ),
                });
            }
            Err(err) => {
                state.export_error = Some(DisplayError::from_command_error(&err));
            }
        }
    }
}

/// One statement to re-run for a header sort.
struct SortFetch {
    tab_id: String,
    run_token: u64,
    sql: String,
    full_sql: String,
    offset: usize,
    max_rows: Option<usize>,
    timeout_ms: Option<u64>,
    result_index: usize,
}

impl SortFetch {
    fn finish(self, result: Result<QueryOutcome, CommandError>, dialect: SqlDialect) -> SqlFetch {
        let result = result.map(|outcome| {
            let mut prepared = prepare_outcome(outcome);
            attach_sources(
                &mut prepared,
                &self.sql,
                self.offset,
                &self.full_sql,
                dialect,
            );
            prepared
        });
        SqlFetch {
            tab_id: self.tab_id,
            run_token: self.run_token,
            result,
            executed_sql: self.sql,
            full_sql: self.full_sql,
            base_offset: self.offset,
            max_rows: self.max_rows,
            timeout_ms: self.timeout_ms,
            executed: true,
            sort_result: Some(self.result_index),
        }
    }
}

enum SqlChange {
    Run(String, SqlFetch),
    Cancel(String, Result<(), CommandError>),
    Export(SqlExportFetch),
    Keys(String, SqlKeysFetch),
}

/// Byte offset of a character offset helper re-exported for editor error
/// cursor placement tests.
pub fn editor_char_to_byte(text: &str, char_offset: usize) -> usize {
    char_to_byte_offset(text, char_offset)
}

/// Seed a prepared outcome synchronously (used by demo scenes and tests).
pub fn prepared_demo_outcome(
    sql: &str,
    confirmed_dangerous: bool,
    read_only: bool,
    max_rows: Option<usize>,
) -> Result<PreparedOutcome, CommandError> {
    demo_sql_outcome(sql, confirmed_dangerous, read_only, max_rows).map(prepare_outcome)
}

/// Data needed to construct the demo SQL tab for a scene.
pub fn demo_tab_result(sql: &str) -> SqlOutcomeState {
    let outcome = prepared_demo_outcome(sql, true, true, None).expect("demo outcome");
    build_outcome_state("demo", 0, outcome)
}

pub fn build_outcome_state(
    tab_id: &str,
    run_token: u64,
    outcome: PreparedOutcome,
) -> SqlOutcomeState {
    let results = outcome
        .results
        .into_iter()
        .enumerate()
        .map(|(index, result)| match result {
            PreparedStatementResult::Rows {
                statement_index,
                page,
                source,
                sort,
            } => {
                let mut grid = ResultGridState::from_prepared(
                    page,
                    format!("sql-grid-{tab_id}-{run_token}-{index}"),
                );
                grid.sort = sort;
                SqlResultState::Rows {
                    statement_index,
                    source,
                    grid: Box::new(grid),
                }
            }
            PreparedStatementResult::Command {
                statement_index,
                tag,
                rows_affected,
            } => SqlResultState::Command {
                statement_index,
                tag,
                rows_affected,
            },
        })
        .collect();
    SqlOutcomeState {
        token: run_token,
        elapsed_ms: outcome.elapsed_ms,
        keys_allowed: false,
        results,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(table: &str, column: &str) -> Option<ColumnSource> {
        Some(ColumnSource {
            table: TableRef {
                schema: "public".into(),
                name: table.into(),
            },
            column: column.into(),
        })
    }

    fn orders_keys() -> HashMap<TableRef, TableKeys> {
        let table = source("orders", "id").expect("source").table;
        HashMap::from([(table.clone(), TableKeys::new(demo_table_schema(&table)))])
    }

    #[test]
    fn expression_and_unknown_columns_stay_plain() {
        let keys = result_keys(
            &[
                source("orders", "id"),
                None,
                source("orders", "gone"),
                source("orders", "customer_id"),
            ],
            &orders_keys(),
        );
        let (id, data_type) = keys.columns[0].as_ref().expect("id resolved");
        assert!(id.is_primary_key);
        assert_eq!(data_type, "bigint");
        assert!(keys.columns[1].is_none());
        assert!(keys.columns[2].is_none());
        let (customer, _) = keys.columns[3].as_ref().expect("customer_id resolved");
        assert!(customer.foreign_key.is_some());
        assert_eq!(keys.unique_key, vec![0]);
    }

    #[test]
    fn unique_key_needs_one_table_and_the_full_primary_key() {
        let tables = orders_keys();
        let without_key = result_keys(&[source("orders", "status")], &tables);
        assert!(without_key.unique_key.is_empty());
        let joined = result_keys(
            &[source("orders", "id"), source("customers", "id")],
            &tables,
        );
        assert!(joined.unique_key.is_empty());
    }

    #[test]
    fn sources_point_at_the_statement_in_the_editor() {
        let sql = "SELECT 1;\n  SELECT 2;";
        let mut outcome = prepared_demo_outcome(sql, true, true, None).expect("demo outcome");
        let full = format!("SELECT 0;\n{sql}");
        attach_sources(&mut outcome, sql, 10, &full, SqlDialect::Postgres);
        let sources: Vec<_> = outcome
            .results
            .iter()
            .filter_map(|result| match result {
                PreparedStatementResult::Rows { source, .. } => source.clone(),
                PreparedStatementResult::Command { .. } => None,
            })
            .collect();
        assert_eq!(
            sources,
            vec![
                StatementSource {
                    sql: "SELECT 1".into(),
                    offset: 10,
                    whole: true,
                },
                StatementSource {
                    sql: "SELECT 2".into(),
                    offset: 22,
                    whole: true,
                },
            ]
        );
    }

    #[test]
    fn statements_are_located_at_their_offset_or_by_their_only_copy() {
        let statement = |whole| StatementSource {
            sql: "SELECT 1".into(),
            offset: 0,
            whole,
        };
        let locate =
            |text: &str, whole| locate_statement(text, &statement(whole), SqlDialect::Postgres);
        assert_eq!(locate("SELECT 1;", true), Some(0));
        assert_eq!(locate("SELECT 2;\nSELECT 1;", true), Some(10));
        assert_eq!(locate("SELECT 1 + 1;", true), None);
        assert_eq!(locate("SELECT 2;\nSELECT 1;\nSELECT 1;", true), None);
        // Part of a statement that was run as a selection.
        assert_eq!(locate("SELECT 1 + 1;", false), Some(0));
    }

    #[test]
    fn editor_edits_keep_the_selection_and_undo_in_one_step() {
        let mut edit = TextEdit::new("SELECT 1;".to_string());
        edit.set_selection(0, 8);
        apply_editor_edit(&mut edit, 8..8, " ORDER BY 1");
        assert_eq!(edit.text, "SELECT 1 ORDER BY 1;");
        assert_eq!(edit.range(), (0, 19));
        apply_editor_edit(&mut edit, 8..19, "");
        assert_eq!(edit.text, "SELECT 1;");
        assert_eq!(edit.range(), (0, 8));
        edit.undo();
        assert_eq!(edit.text, "SELECT 1 ORDER BY 1;");

        edit.set_caret(20);
        apply_editor_edit(&mut edit, 8..8, " -- x");
        assert_eq!((edit.anchor, edit.focus), (25, 25));
        edit.set_caret(8);
        apply_editor_edit(&mut edit, 8..8, "!");
        assert_eq!((edit.anchor, edit.focus), (8, 8));
    }

    #[test]
    fn completion_keywords_include_mysql_keywords_and_drop_postgres_only_ones() {
        let mysql = completion_keywords(DbKind::MySql);
        for keyword in [
            "LIMIT",
            "SHOW",
            "DESCRIBE",
            "REPLACE",
            "ENGINE",
            "AUTO_INCREMENT",
            "UNSIGNED",
        ] {
            assert!(mysql.contains(&keyword), "missing MySQL keyword {keyword}");
        }
        assert!(!mysql.contains(&"ILIKE"));
        assert!(!mysql.contains(&"RETURNING"));
        assert!(!mysql.contains(&"JSONB"));

        let postgres = completion_keywords(DbKind::Postgres);
        assert!(postgres.contains(&"ILIKE"));
        assert!(postgres.contains(&"RETURNING"));
        assert!(!postgres.contains(&"AUTO_INCREMENT"));
    }
}
